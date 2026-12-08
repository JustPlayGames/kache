//! Graphs from the compiles that fill the store.
//!
//! A checkout's first edit of a crate compiles it whole unless another
//! checkout left a graph of it ([`worktree_seed`]). Graphs came only from
//! private compiles, an edit of the crate or of one below it, so a crate
//! nobody on the machine had edited against the receiver's libraries had
//! none: a fresh checkout's first edit of a large crate cost two to three
//! times its next one. Here the compile that stores a workspace unit makes
//! the graph as well. On Linux and Windows, with a compiler that takes rustc's
//! cwd remap as it is, such a unit compiles for the store as the kept lane
//! compiles it (relative paths, the cwd remapped, Kache's own remaps left
//! out) with incremental state from empty, and the graph goes to the seed
//! pool ([`seed_pool`]) when the machine edits that crate. A release rustc
//! takes the remap only with `RUSTC_BOOTSTRAP`: where the caller allows it
//! ([`BOOTSTRAP_ENV`]), the unit gets it as the kept lane's compiles do, with
//! every unstable feature refused (`-Zallow-features=`).
//!
//! Which form a unit compiles in follows from its arguments alone: the cwd
//! remap [`args_for`] adds before anything reads them, and
//! [`stored_form`]. It never follows from what the machine did, as the form
//! decides the stored bytes (a crate hash with every item's span in it, the
//! code in more codegen units), and every checkout must key a unit alike to
//! share its entry. The form is in the key: the flag is among the arguments
//! it folds, and `cache_key` folds the form itself. What the machine edits
//! decides only whether the graph is kept.
//!
//! Without Kache's own remaps, code names this machine's paths: std's
//! sources through the toolchain's `rust-src` (its panic locations and debug
//! info) and the like. So the units that take the form are those whose
//! entries stay on the machine or carry no code: checks (metadata alone),
//! and tests and binaries, whose entries never go to the remote
//! ([`stays_local`]). A library's code goes to the remote and a build
//! script's runs on every machine: both keep the plain form.
//!
//! A test or binary is a leaf: no unit's key reads its bytes, and its entry
//! stays here. So it takes the form only while the machine edits its crate:
//! a change of that costs its own unit one compile, nothing above it. The
//! form costs a compile a third more than the plain one (a graph from empty
//! in 256 codegen units), and most tests the store compiles belong to
//! crates nobody edits. A check costs a sixth more and its metadata keys
//! the checks above it, so every check takes it.

use super::*;
use crate::invocation::InvocationEnv;

/// Under the seed pool: a file per crate a checkout of the machine edits,
/// named after it, whose time is the last compile of an edit of it
/// ([`note_edited`]).
const WANTED: &str = "wanted";
/// How long a crate's stored compiles keep their graphs after its last edit.
const WANTED_FOR: Duration = Duration::from_secs(7 * 24 * 3600);
/// Under a profile's policy root: the graphs stored compiles are making.
const MAKING: &str = "stored-graphs";
/// A graph left there longer than this was a compile's that never finished.
const ABANDONED_AFTER: Duration = Duration::from_secs(24 * 3600);

/// Lets a unit take the stored form on a rustc that takes the cwd remap
/// only with bootstrap (a release toolchain): `1` (or `true`, `yes`, `on`).
/// The unit's whole invocation then runs with `RUSTC_BOOTSTRAP=1`, which its
/// key folds, and with `-Zallow-features=`, so a source that names a
/// `#![feature]` fails as it fails without it. Off by default: a source
/// that reads `RUSTC_BOOTSTRAP` itself (`env!`, `option_env!`) would read it
/// set, so the caller vouches that none of its own does. Only a compile for
/// the host (no `--target`): the graphs serve the edit loop, and a cross
/// build's checks would pay the form for none.
pub(crate) const BOOTSTRAP_ENV: &str = "KACHE_STORED_FORM_BOOTSTRAP";

/// Whether the platform takes the stored form: where the kept lane's cwd
/// remap is a path every checkout shares and the form was measured.
const PLATFORM: bool = cfg!(any(target_os = "linux", windows));

/// A unit's arguments in the stored form ([`args_for`]).
#[derive(Debug)]
pub(crate) struct Formed {
    pub(crate) args: Vec<String>,
    /// The invocation must run with `RUSTC_BOOTSTRAP=1`: its compiler takes
    /// the remap only so.
    pub(crate) bootstrap: bool,
}

/// Cargo's arguments `args` with rustc's cwd remap added, when the unit
/// compiles in the stored form: a workspace unit (Cargo asked for
/// incremental state) of a compiler that takes part in seeding, whose paths
/// the kept lane can make relative, compiled on Linux or Windows by a
/// compiler that takes the remap without bootstrap, or with it where
/// [`BOOTSTRAP_ENV`] allows; a test or binary only while the machine edits
/// its crate ([`wanted`] in the store `cache_dir` names). `seeding` is
/// `[cache] seed_incremental`. None leaves the arguments as they are.
pub(crate) fn args_for(
    args: &[String],
    env: &InvocationEnv,
    seeding: bool,
    cache_dir: impl FnOnce(&RustcArgs) -> PathBuf,
) -> Option<Formed> {
    if !PLATFORM || !seeding || !may_ask_for_incremental(args) {
        return None;
    }
    let parsed = RustcArgs::parse_for(args, env).ok()?;
    // A caller's own remap of the cwd keeps the caller's form.
    if parsed
        .unstable_flags
        .iter()
        .any(|flag| flag.starts_with("remap-cwd-prefix="))
    {
        return None;
    }
    // The kept lane's arguments name the target folder relative to the
    // checkout only when it lies inside it.
    let cwd = env.cwd()?;
    let target = parsed.target_dir()?;
    if !target.starts_with(cwd) || target == cwd {
        return None;
    }
    let mut with = args.to_vec();
    with.push(remap_flag());
    let formed = RustcArgs::parse_for(&with, env).ok()?;
    if !takes_form(&formed, |crate_name| wanted(&cache_dir(&formed), crate_name)) {
        return None;
    }
    // Clippy's driver takes rustc's options as rustc does: ask rustc.
    let compiler = parsed.inner_rustc.as_deref().unwrap_or(&parsed.rustc);
    let version = crate::cache_key::rustc_version_text_for(compiler, env)?;
    if !worktree_seed::compiler_supports_automatic_seed(&version) {
        return None;
    }
    let crate_name = parsed.crate_name.as_deref()?;
    let caller_bootstrap = env.var_os("RUSTC_BOOTSTRAP");
    let accepts = |bootstrap: Option<&std::ffi::OsStr>, restrict: bool| {
        crate::cache_key::rustc_accepts_cwd_remap_for(
            compiler,
            crate_name,
            worktree_seed::REMAP_PREFIX,
            bootstrap,
            restrict,
            env,
        )
    };
    let bootstrap = form_bootstrap(
        accepts(caller_bootstrap.as_deref(), false)?,
        caller_bootstrap.is_none()
            && parsed.unstable_flags.is_empty()
            && parsed.target.is_none()
            && allowed(env.var(BOOTSTRAP_ENV).ok().as_deref()),
        || accepts(Some(std::ffi::OsStr::new("1")), true),
    )?;
    if bootstrap {
        with.push("-Zallow-features=".into());
    }
    Some(Formed {
        args: with,
        bootstrap,
    })
}

/// Whether Cargo's arguments `args` may ask for incremental state, before
/// they are parsed: they name it, or a response file (`@path`) may. Cargo
/// writes a crate's arguments to one on Windows when the command line would
/// pass its length limit, as a crate with many dependencies has: those were
/// the largest crates, which never took the form.
fn may_ask_for_incremental(args: &[String]) -> bool {
    args.iter()
        .any(|arg| arg.contains("incremental=") || arg.starts_with('@'))
}

/// Whether a unit takes the stored form with bootstrap (`Some(true)`),
/// without (`Some(false)`), or not at all: its compiler took the remap as
/// the caller runs it (`plain`), else, where bootstrap may be given (no
/// caller's own bootstrap or unstable flag, and [`BOOTSTRAP_ENV`] on), it
/// takes it with bootstrap and every feature refused.
fn form_bootstrap(
    plain: bool,
    may_bootstrap: bool,
    with_bootstrap: impl FnOnce() -> Option<bool>,
) -> Option<bool> {
    if plain {
        Some(false)
    } else if may_bootstrap && with_bootstrap() == Some(true) {
        Some(true)
    } else {
        None
    }
}

/// Whether a [`BOOTSTRAP_ENV`] value turns it on.
fn allowed(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Whether a unit whose arguments with the remap are `formed` compiles in
/// the stored form, `edited` telling whether the machine edits a crate: a
/// check always, a test or binary while its crate is edited.
fn takes_form(formed: &RustcArgs, edited: impl FnOnce(&str) -> bool) -> bool {
    stored_form(formed)
        && (!program(formed) || formed.crate_name.as_deref().is_some_and(edited))
}

fn remap_flag() -> String {
    format!("-Zremap-cwd-prefix={}", worktree_seed::REMAP_PREFIX)
}

/// Whether a compile of `args` for the store runs in the stored form
/// ([`StoredGraph`]): they carry the cwd remap [`args_for`] adds, Cargo
/// asked for incremental state, and the kept lane's arguments can be made
/// from them in their checkout. A compile Kache retargets to a folder of
/// its own (`KACHE_VERIFY`) stays in the form.
pub(crate) fn stored_form(args: &RustcArgs) -> bool {
    PLATFORM && formed_args(args, &args.all_args, Path::new("graph")).is_some()
}

/// The arguments a compile of `args` (`all_args`, perhaps retargeted) for
/// the store runs with in the stored form, its graph made in `graph`.
fn formed_args(args: &RustcArgs, all_args: &[String], graph: &Path) -> Option<Vec<String>> {
    let remaps: Vec<&String> = args
        .unstable_flags
        .iter()
        .filter(|flag| flag.starts_with("remap-cwd-prefix="))
        .collect();
    if remaps.len() != 1
        || remaps[0].strip_prefix("remap-cwd-prefix=") != Some(worktree_seed::REMAP_PREFIX)
        || args.incremental.is_none()
        || args.skip_path_remap()
        || !worktree_seed::seeds_its_compiler(args)
        || (emits_code(args) && !program(args))
    {
        return None;
    }
    let cwd = args.invocation_env().cwd()?;
    let with_graph = rewrite_incremental(all_args, graph)?;
    worktree_seed::portable_args(&with_graph, args.source_file.as_deref(), cwd)
}

/// Whether `args` emit code, which can name this machine's paths.
fn emits_code(args: &RustcArgs) -> bool {
    args.emits_link()
        || args
            .emit
            .iter()
            .any(|kind| matches!(kind.as_str(), "obj" | "asm" | "llvm-ir" | "llvm-bc"))
}

/// A test or binary that is not a build script.
fn program(args: &RustcArgs) -> bool {
    args.is_user_facing_executable() && !crate::build_script::is_build_script_compilation(args)
}

/// Whether the entry of a compile of `args` stays on this machine whatever
/// the remote's settings: a program in the stored form, whose code names
/// this machine's paths.
pub(crate) fn stays_local(args: &RustcArgs) -> bool {
    stored_form(args) && emits_code(args)
}

/// Where the graphs of a store's compiles go: the routed store's cache
/// folder, the pool's cap, and the seeding guard receivers key seeds with.
#[derive(Clone, Debug)]
pub(crate) struct SeedPool {
    cache_dir: PathBuf,
    max_bytes: u64,
    guard: Vec<u8>,
}

impl SeedPool {
    pub(crate) fn new(cache_dir: PathBuf, max_bytes: u64, guard: &[u8]) -> Self {
        Self {
            cache_dir,
            max_bytes,
            guard: guard.to_vec(),
        }
    }
}

/// The graph a compile in the stored form makes, in a folder of its own
/// under the unit's profile.
pub(crate) struct StoredGraph {
    dir: PathBuf,
    args: Vec<String>,
}

impl StoredGraph {
    /// The graph of a compile of `args` with `all_args` for the store, when
    /// it is in the stored form ([`stored_form`]).
    pub(crate) fn for_compile(args: &RustcArgs, all_args: &[String]) -> Option<Self> {
        if !PLATFORM {
            return None;
        }
        let profile = args
            .incremental
            .as_deref()
            .and_then(|incremental| args.resolve_invocation_path(incremental))?
            .parent()?
            .to_path_buf();
        let making = profile.join(AUTO_ROOT).join(MAKING);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        let dir = making.join(format!("{}-{nanos}", std::process::id()));
        let args = formed_args(args, all_args, &dir)?;
        // rustc makes the folders it lacks; what is there must be ours.
        let _ = fs::create_dir_all(&making);
        sweep_abandoned(&making);
        Some(Self { dir, args })
    }

    /// The compiler's arguments.
    pub(crate) fn args(&self) -> &[String] {
        &self.args
    }

    /// After the compile of `args`: its graph goes to `pool` when the
    /// compile `succeeded` and the machine edits the crate; otherwise it goes.
    pub(crate) fn finish(self, args: &RustcArgs, succeeded: bool, pool: Option<&SeedPool>) {
        let published = succeeded && pool.is_some_and(|pool| self.publish(args, pool));
        if !published {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn publish(&self, args: &RustcArgs, pool: &SeedPool) -> bool {
        if pool.max_bytes == 0 || !lints_ran(args) {
            return false;
        }
        let (Some(crate_name), Some(cwd), Some(target), Some(incremental)) = (
            args.crate_name.as_deref(),
            args.invocation_env().cwd(),
            args.target_dir(),
            args.incremental
                .as_deref()
                .and_then(|incremental| args.resolve_invocation_path(incremental)),
        ) else {
            return false;
        };
        if !wanted(&pool.cache_dir, crate_name) {
            return false;
        }
        let Some(suffix) = incremental
            .parent()
            .and_then(|profile| profile.strip_prefix(&target).ok())
        else {
            return false;
        };
        let bootstrap = args.invocation_env().var_os("RUSTC_BOOTSTRAP");
        let Some(key) =
            worktree_seed::seed_key(args, &self.args, &pool.guard, bootstrap.as_deref(), cwd)
        else {
            return false;
        };
        let externs = worktree_seed::ExternRecord::of(args, cwd, None);
        seed_pool::publish_stored(
            &pool.cache_dir,
            suffix,
            &self.dir,
            &key,
            externs.as_ref(),
            pool.max_bytes,
        )
    }
}

/// Whether every lint the unit's compiler has ran: Clippy's driver lints a
/// workspace package Cargo was not asked for only without `--no-deps`. A
/// graph made without them would replay none for the items a receiver keeps.
fn lints_ran(args: &RustcArgs) -> bool {
    args.inner_rustc.is_none()
        || args.invocation_env().var_os("CARGO_PRIMARY_PACKAGE").is_some()
        || !args
            .invocation_env()
            .var("CLIPPY_ARGS")
            .is_ok_and(|clippy_args| clippy_args.contains("--no-deps"))
}

/// Remove the graphs under `making` whose compile ended long ago without
/// taking them away.
fn sweep_abandoned(making: &Path) {
    let Ok(entries) = fs::read_dir(making) else {
        return;
    };
    for entry in entries.flatten() {
        let old = fs::symlink_metadata(entry.path())
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > ABANDONED_AFTER);
        if old {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Record under `cache_dir` that a checkout compiled `crate_name` because
/// it changed it there: the crate's stored compiles keep their graphs for
/// [`WANTED_FOR`].
pub(crate) fn note_edited(cache_dir: &Path, crate_name: &str) {
    if !plain_crate_name(crate_name) {
        return;
    }
    let dir = cache_dir.join(seed_pool::POOL).join(WANTED);
    if fs::create_dir_all(&dir).is_ok() && real_directory(&dir) {
        let path = dir.join(crate_name);
        if !unsafe_file(&path) {
            let _ = File::create(path);
        }
    }
}

/// Whether a checkout on the machine changed `crate_name` within
/// [`WANTED_FOR`] ([`note_edited`]).
fn wanted(cache_dir: &Path, crate_name: &str) -> bool {
    plain_crate_name(crate_name)
        && fs::symlink_metadata(cache_dir.join(seed_pool::POOL).join(WANTED).join(crate_name))
            .ok()
            .filter(fs::Metadata::is_file)
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age <= WANTED_FOR)
}

fn plain_crate_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}


#[cfg(test)]
mod tests {
    use super::*;

    /// Checks, and the tests and binaries of edited crates, take the stored
    /// form; a library's code and a build script keep the plain one, and
    /// only a program's entry stays on the machine.
    #[test]
    fn only_units_whose_code_stays_here_take_the_stored_form() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("checkout");
        let env = crate::invocation::InvocationEnv::from_parts(
            std::iter::empty::<(&str, &str)>(),
            Some(cwd.clone()),
            None,
            temp.path().to_path_buf(),
        );
        // Cargo 1.100's folder of a unit's own outputs.
        let deps = cwd.join("target/debug/build/mid/0123456789abcdef/out");
        let unit = |name: &str, kind: &[&str], remap: bool| {
            let mut argv: Vec<String> = ["/toolchain/bin/rustc", "--crate-name", name, "--edition=2024", "src/lib.rs"]
                .map(String::from)
                .to_vec();
            argv.extend(kind.iter().map(|arg| arg.to_string()));
            argv.extend([
                "-C".into(),
                format!("incremental={}", cwd.join("target/debug/incremental").display()),
                "--out-dir".into(),
                deps.display().to_string(),
                "-L".into(),
                format!("dependency={}", deps.display()),
            ]);
            if remap {
                argv.push(remap_flag());
            }
            RustcArgs::parse_for(&argv, &env).unwrap()
        };
        let check = ["--crate-type", "lib", "--emit=dep-info,metadata"];
        let library = ["--crate-type", "lib", "--emit=dep-info,metadata,link"];
        let test = ["--test", "--emit=dep-info,link"];
        let binary = ["--crate-type", "bin", "--emit=dep-info,link"];
        assert!(stored_form(&unit("mid", &check, true)) && !stays_local(&unit("mid", &check, true)));
        assert!(stored_form(&unit("mid", &test, true)) && stays_local(&unit("mid", &test, true)));
        assert!(stored_form(&unit("app", &binary, true)) && stays_local(&unit("app", &binary, true)));
        assert!(!stored_form(&unit("mid", &library, true)) && !stays_local(&unit("mid", &library, true)));
        assert!(!stored_form(&unit("build_script_build", &binary, true)));
        // The form is the flag's: without it nothing changes.
        assert!(!stored_form(&unit("mid", &check, false)) && !stays_local(&unit("mid", &test, false)));
        // A test or binary takes it while its crate is edited; a check
        // always, as the checks above it key on its metadata.
        let edited = |name: &str| name == "mid";
        assert!(takes_form(&unit("mid", &test, true), edited));
        assert!(!takes_form(&unit("app", &binary, true), edited));
        assert!(takes_form(&unit("other", &check, true), edited));
        assert!(!takes_form(&unit("mid", &library, true), edited));
        // A release rustc's form, every feature refused, is the stored form too.
        let mut released = vec!["/toolchain/bin/rustc".to_string()];
        released.extend(unit("mid", &check, true).all_args);
        released.push("-Zallow-features=".into());
        let released = RustcArgs::parse_for(&released, &env).unwrap();
        assert!(stored_form(&released) && !stays_local(&released));
    }

    /// A unit whose arguments Cargo put in a response file may still ask for
    /// incremental state; one that names neither cannot.
    #[test]
    fn arguments_in_a_response_file_may_ask_for_incremental_state() {
        let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        assert!(may_ask_for_incremental(&args(&["rustc", "-C", "incremental=C:\\t\\debug\\incremental"])));
        assert!(may_ask_for_incremental(&args(&["rustc", "@C:\\t\\rustc-args.txt"])));
        assert!(!may_ask_for_incremental(&args(&["rustc", "--crate-name", "dep", "src/lib.rs"])));
    }

    /// A compiler that takes the remap as the caller runs it never gets
    /// bootstrap; one that takes it only with bootstrap gets it where the
    /// caller allows it and the compiler then takes it, else no stored form.
    #[test]
    fn a_release_rustc_takes_the_form_only_where_bootstrap_is_allowed() {
        let never = || -> Option<bool> { panic!("a compiler that took the remap is not asked again") };
        assert_eq!(form_bootstrap(true, true, never), Some(false));
        assert_eq!(form_bootstrap(true, false, never), Some(false));
        assert_eq!(form_bootstrap(false, true, || Some(true)), Some(true));
        assert_eq!(form_bootstrap(false, true, || Some(false)), None);
        assert_eq!(form_bootstrap(false, true, || None), None);
        let unasked = || -> Option<bool> { panic!("bootstrap that may not be given is not probed") };
        assert_eq!(form_bootstrap(false, false, unasked), None);
        for on in ["1", "true", " YES ", "on"] {
            assert!(allowed(Some(on)), "{on}");
        }
        for off in ["", "0", "false", "no", "off", "2"] {
            assert!(!allowed(Some(off)), "{off}");
        }
        assert!(!allowed(None));
    }
}
