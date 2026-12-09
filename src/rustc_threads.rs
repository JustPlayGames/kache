//! rustc's parallel front end for private incremental compiles
//! (`KACHE_RUSTC_THREADS`).
//!
//! `KACHE_RUSTC_THREADS=N` (2 to [`MAX_THREADS`]) gives `-Zthreads=N` to the
//! compiles kache runs to their end on a private incremental lane: a unit a
//! checkout changed and the units built on it, the compiles an edit waits
//! for. A compile kache stores is never touched, so no store entry, key or
//! fingerprint differs from a build without the setting: `-Z threads` is left
//! out of every key already, and what this adds never reaches one. Nor is a
//! cold private compile that may stop at its dep-info for a stored artifact.
//!
//! The parallel front end does not write the same metadata bytes twice (the
//! crate hash stays the same), which is one more reason its outputs stay
//! private.
//!
//! The front end's threads take jobserver tokens, so the build's `-j` still
//! bounds the machine's threads. A compile that chooses its own thread count
//! keeps it.
//!
//! On a toolchain that is not a nightly, `-Z` needs `RUSTC_BOOTSTRAP`. When
//! neither the caller nor kache's worktree seeding set it, the compile gets
//! `RUSTC_BOOTSTRAP=1` in its own environment, never in the one kache keys,
//! with `-Zallow-features=`, so a source that names a `#![feature]` fails as it
//! fails without the setting. A source that reads `RUSTC_BOOTSTRAP` itself
//! (`env!`, `option_env!`) names it in its dep-info: as for the incremental
//! bootstrap, its metadata is held back until the dep-info proves the source
//! did not, and a compile whose source did is discarded and run again
//! without threads.

use crate::args::RustcArgs;
use crate::invocation::InvocationEnv;

/// The variable that turns the parallel front end on, with its thread count.
pub(crate) const ENV: &str = "KACHE_RUSTC_THREADS";

/// Opt-out variable (`0`, `off`, `false`, `no`) for applying `KACHE_RUSTC_THREADS`
/// to stored compiles (metadata, rlibs, and leaf executables) on deterministic nightlies.
pub(crate) const STORED_ENV: &str = "KACHE_RUSTC_STORED_THREADS";

/// First nightly commit date whose parallel front end emits byte-identical `.rmeta`
/// metadata to `-Zthreads=1` (upstream deterministic parallel frontend metadata).
const DETERMINISTIC_METADATA_NIGHTLY_FROM: &str = "2026-10-22";

/// The most threads one compile is given.
pub(crate) const MAX_THREADS: u32 = 64;

/// What a private compile gets: arguments after its own, and whether its
/// child needs `RUSTC_BOOTSTRAP=1` for them.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Threads {
    pub(crate) args: Vec<String>,
    pub(crate) bootstrap: bool,
}

/// Whether `parsed` runs rustc's parallel front end: the count it names
/// (`-Z threads`, the last one winning; `--jobs-frontend`, likewise), else
/// its toolchain's default, which is two threads on a nightly's rustc (and a
/// local build's) and one on a release's. Clippy's driver is asked about the
/// rustc under it; a rustc that cannot be asked counts as a release's.
pub(crate) fn runs_parallel_front_end(parsed: &RustcArgs, env: &InvocationEnv) -> bool {
    if chooses(&parsed.all_args, "threads") {
        return parsed.runs_parallel_frontend();
    }
    if let Some(jobs) = parsed.frontend_jobs.last() {
        return jobs.trim() != "1";
    }
    let compiler = parsed.inner_rustc.as_deref().unwrap_or(&parsed.rustc);
    crate::cache_key::rustc_version_text_for(compiler, env)
        .as_deref()
        .and_then(accepts_unstable)
        .unwrap_or(false)
}

/// The thread count `value` asks for: 2 or more, at most [`MAX_THREADS`].
pub(crate) fn count(value: Option<&str>) -> Option<u32> {
    let threads: u32 = value?.trim().parse().ok()?;
    (threads >= 2).then_some(threads.min(MAX_THREADS))
}

/// The thread count the invocation's environment asks for.
pub(crate) fn configured(env: &InvocationEnv) -> Option<u32> {
    count(env.var(ENV).ok().as_deref())
}

/// What a private compile of `parsed` with `args` (the arguments it will
/// run with) gets, `bootstrap` saying whether kache sets `RUSTC_BOOTSTRAP=1`
/// for it already. `None`: nothing to add.
pub(crate) fn for_private_compile(
    env: &InvocationEnv,
    parsed: &RustcArgs,
    args: &[String],
    bootstrap: bool,
) -> Option<Threads> {
    let threads = configured(env)?;
    parsed.crate_name.as_ref()?;
    if parsed.runs_parallel_frontend() || chooses(args, "threads") {
        return None;
    }
    let caller_bootstrap = env
        .var_os("RUSTC_BOOTSTRAP")
        .is_some_and(|value| !value.is_empty());
    // Clippy's driver reports its own version: ask the rustc under it.
    let compiler = parsed.inner_rustc.as_deref().unwrap_or(&parsed.rustc);
    let nightly = crate::cache_key::rustc_version_text_for(compiler, env)
        .as_deref()
        .and_then(accepts_unstable)?;
    Some(plan(
        threads,
        args,
        nightly || caller_bootstrap || bootstrap,
    ))
}

/// Whether `KACHE_RUSTC_STORED_THREADS` allows parallel front-end threads on
/// stored metadata-only compiles (enabled by default unless set to `0`/`off`/`false`/`no`).
pub(crate) fn stored_enabled(env: &InvocationEnv) -> bool {
    stored_enabled_value(env.var(STORED_ENV).ok().as_deref())
}

fn stored_enabled_value(value: Option<&str>) -> bool {
    !matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "off" | "false" | "no")
    )
}

/// What a stored compile gets when the underlying `rustc` is a nightly dated
/// `>= 2026-10-22` whose parallel front end emits byte-identical metadata and
/// codegen outputs to `-Zthreads=1`. Applies to metadata-only (`check`/`clippy`),
/// `lib`/`rlib`, and leaf user-facing executable (`bin`/`--test`) compiles
/// (excluding `proc-macro`, `dylib`, `cdylib`, and `staticlib`). Never sets
/// `RUSTC_BOOTSTRAP` and never changes cache keys.
pub(crate) fn for_stored_compile(
    env: &InvocationEnv,
    parsed: &RustcArgs,
    args: &[String],
) -> Option<Threads> {
    if !stored_enabled(env) || !stored_output_supported(parsed) {
        return None;
    }
    let threads = configured(env)?;
    parsed.crate_name.as_ref()?;
    if parsed.runs_parallel_frontend() || chooses(args, "threads") {
        return None;
    }
    let compiler = parsed.inner_rustc.as_deref().unwrap_or(&parsed.rustc);
    let version = crate::cache_key::rustc_version_text_for(compiler, env)?;
    if !deterministic_metadata_nightly(&version) {
        return None;
    }
    Some(Threads {
        args: vec![format!("-Zthreads={threads}")],
        bootstrap: false,
    })
}

/// Whether `parsed` emits only metadata, a library `.rlib`, or a leaf executable
/// (`bin`/`--test`), excluding `proc-macro`/`dylib`/`cdylib`/`staticlib`.
fn stored_output_supported(parsed: &RustcArgs) -> bool {
    if !parsed.emits_link() {
        return true;
    }
    if parsed.has_crate_type(|kind| matches!(kind, "proc-macro" | "dylib" | "cdylib" | "staticlib"))
    {
        return false;
    }
    parsed.emits_rlib() || parsed.is_user_facing_executable()
}

/// Whether `rustc -vV` describes a nightly/dev compiler dated on or after
/// [`DETERMINISTIC_METADATA_NIGHTLY_FROM`].
pub(crate) fn deterministic_metadata_nightly(version: &str) -> bool {
    if accepts_unstable(version) != Some(true) {
        return false;
    }
    let Some(date) = commit_date(version) else {
        return false;
    };
    date >= DETERMINISTIC_METADATA_NIGHTLY_FROM
}

fn commit_date(version: &str) -> Option<&str> {
    if let Some(date) = version
        .lines()
        .find_map(|line| line.strip_prefix("commit-date: "))
        .map(str::trim)
        .filter(|d| is_iso_date(d))
    {
        return Some(date);
    }
    // Fallback to the `(<hash> YYYY-MM-DD)` paren in the first line.
    let first = version.lines().next()?;
    let inside = first.split_once('(')?.1.split_once(')')?.0;
    inside
        .split_whitespace()
        .last()
        .filter(|d| is_iso_date(d))
}

fn is_iso_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

/// The arguments for `threads` threads; `unstable_allowed`: the compile
/// accepts `-Z` already.
fn plan(threads: u32, args: &[String], unstable_allowed: bool) -> Threads {
    let mut added = vec![format!("-Zthreads={threads}")];
    if !unstable_allowed && !chooses(args, "allow-features") {
        added.push("-Zallow-features=".into());
    }
    Threads {
        args: added,
        bootstrap: !unstable_allowed,
    }
}

/// Whether `rustc -vV`'s text is a toolchain that takes `-Z` as it is: a
/// nightly or a local build. `None` when the text names no release.
pub(crate) fn accepts_unstable(version: &str) -> Option<bool> {
    let release = version
        .lines()
        .find_map(|line| line.strip_prefix("release: "))
        .or_else(|| version.split_whitespace().nth(1))?;
    Some(release.contains("-nightly") || release.contains("-dev"))
}

/// Whether `args` set the `-Z` option `name` (`-Zname…` or `-Z name…`).
fn chooses(args: &[String], name: &str) -> bool {
    let names = |value: &str| {
        let option = value.split_once('=').map_or(value, |(option, _)| option);
        option.replace('_', "-") == name
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "-Z" {
            if iter.next().is_some_and(|value| names(value)) {
                return true;
            }
        } else if let Some(value) = arg.strip_prefix("-Z")
            && names(value)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn the_count_is_two_or_more_and_capped() {
        assert_eq!(count(None), None);
        assert_eq!(count(Some("")), None);
        assert_eq!(count(Some("0")), None);
        assert_eq!(count(Some("1")), None, "one thread is rustc's own default");
        assert_eq!(count(Some(" 8 ")), Some(8));
        assert_eq!(count(Some("1000")), Some(MAX_THREADS));
        assert_eq!(count(Some("eight")), None);
    }

    #[test]
    fn a_stable_compile_gets_bootstrap_and_no_features() {
        let stable = plan(8, &args(&["--crate-name", "a"]), false);
        assert_eq!(stable.args, args(&["-Zthreads=8", "-Zallow-features="]));
        assert!(stable.bootstrap);
        let seeded = plan(8, &args(&["-Zallow-features=", "--crate-name", "a"]), false);
        assert_eq!(
            seeded.args,
            args(&["-Zthreads=8"]),
            "a feature list the compile has stays its own"
        );
        let nightly = plan(16, &args(&["--crate-name", "a"]), true);
        assert_eq!(nightly.args, args(&["-Zthreads=16"]));
        assert!(!nightly.bootstrap);
    }

    #[test]
    fn options_are_found_in_both_spellings() {
        assert!(chooses(&args(&["-Zthreads=4"]), "threads"));
        assert!(chooses(&args(&["-Z", "threads=4"]), "threads"));
        assert!(!chooses(&args(&["-Zthreads-count=4"]), "threads"));
        assert!(chooses(
            &args(&["-Z", "allow_features=a"]),
            "allow-features"
        ));
        assert!(!chooses(&args(&["--cfg", "threads"]), "threads"));
    }

    /// A nightly's rustc starts two front-end threads unless the compile
    /// names a count, so a stop at its dep-info would keep jobserver tokens;
    /// a release's starts one.
    #[cfg(unix)]
    #[test]
    fn a_nightly_runs_the_parallel_front_end_unless_told_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut env = InvocationEnv::from_parts(
            Vec::<(std::ffi::OsString, std::ffi::OsString)>::new(),
            Some(root.clone()),
            None,
            root.clone(),
        );
        env.set("KACHE_CACHE_DIR", root.join("cache"));
        let rustc = |name: &str, release: &str| {
            let path = root.join(name);
            kache_fs::testutil::write_executable(
                &path,
                format!("#!/bin/sh\nprintf 'rustc {release} (fixture)\\nrelease: {release}\\n'\n"),
            );
            path.to_string_lossy().into_owned()
        };
        let (nightly, stable) = (rustc("nightly", "1.102.0-nightly"), rustc("stable", "1.100.1"));
        let runs = |rustc: &str, extra: &[&str]| {
            let mut list = vec![rustc, "--crate-name", "a", "a.rs"];
            list.extend_from_slice(extra);
            let parsed = RustcArgs::parse_for(&args(&list), &env).unwrap();
            runs_parallel_front_end(&parsed, &env)
        };
        assert!(runs(&nightly, &[]), "a nightly's default is two threads");
        assert!(!runs(&nightly, &["-Zthreads=1"]));
        assert!(!runs(&nightly, &["-Z", "threads=1"]));
        assert!(!runs(&nightly, &["--jobs-frontend=1"]));
        assert!(!runs(&stable, &[]), "a release's default is one thread");
        assert!(runs(&stable, &["-Zthreads=8"]));
        assert!(runs(&stable, &["--jobs-frontend=4"]));
    }

    #[test]
    fn nightly_and_local_toolchains_take_unstable_options() {
        let stable = "rustc 1.99.1 (58cf8f9c3 2026-10-13)\nbinary: rustc\nrelease: 1.99.1\n";
        let nightly = "rustc 1.101.0-nightly (8006091eb 2026-10-17)\nrelease: 1.101.0-nightly\n";
        assert_eq!(accepts_unstable(stable), Some(false));
        assert_eq!(accepts_unstable(nightly), Some(true));
        assert_eq!(accepts_unstable("rustc 1.102.0-dev"), Some(true));
        assert_eq!(accepts_unstable(""), None);
    }

    #[test]
    fn deterministic_metadata_nightly_gates_on_nightly_and_commit_date() {
        let modern = "rustc 1.102.0-nightly (522d96a57 2026-12-05)\ncommit-date: 2026-12-05\nrelease: 1.102.0-nightly\n";
        let boundary = "rustc 1.101.0-nightly (aaaaaaaaa 2026-10-22)\ncommit-date: 2026-10-22\nrelease: 1.101.0-nightly\n";
        let too_old = "rustc 1.101.0-nightly (8006091eb 2026-10-21)\ncommit-date: 2026-10-21\nrelease: 1.101.0-nightly\n";
        let wasm_old = "rustc 1.100.0-nightly (111111111 2026-09-20)\ncommit-date: 2026-09-20\nrelease: 1.100.0-nightly\n";
        let stable = "rustc 1.100.1 (222222222 2026-12-05)\ncommit-date: 2026-12-05\nrelease: 1.100.1\n";
        let no_date = "rustc 1.102.0-nightly (fixture)\nrelease: 1.102.0-nightly\n";
        assert!(deterministic_metadata_nightly(modern));
        assert!(deterministic_metadata_nightly(boundary));
        assert!(!deterministic_metadata_nightly(too_old));
        assert!(!deterministic_metadata_nightly(wasm_old));
        assert!(!deterministic_metadata_nightly(stable));
        assert!(!deterministic_metadata_nightly(no_date));

        assert!(stored_enabled_value(None));
        assert!(stored_enabled_value(Some("1")));
        assert!(!stored_enabled_value(Some("0")));
        assert!(!stored_enabled_value(Some("off")));
        assert!(!stored_enabled_value(Some("FALSE")));
    }

    #[cfg(unix)]
    #[test]
    fn stored_metadata_compile_uses_threads_only_on_deterministic_nightly() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let make_rustc = |name: &str, out: &str| {
            let path = root.join(name);
            kache_fs::testutil::write_executable(&path, format!("#!/bin/sh\nprintf '{out}'\n"));
            path.to_string_lossy().into_owned()
        };
        let modern = make_rustc(
            "modern",
            "rustc 1.102.0-nightly (522d96a57 2026-12-05)\\ncommit-date: 2026-12-05\\nrelease: 1.102.0-nightly\\n",
        );
        let old = make_rustc(
            "old",
            "rustc 1.100.0-nightly (111111111 2026-09-20)\\ncommit-date: 2026-09-20\\nrelease: 1.100.0-nightly\\n",
        );

        let mut env = InvocationEnv::from_parts(
            Vec::<(std::ffi::OsString, std::ffi::OsString)>::new(),
            Some(root.clone()),
            None,
            root.clone(),
        );
        env.set("KACHE_CACHE_DIR", root.join("cache"));
        env.set(ENV, "8");

        let check_args = args(&[&modern, "--crate-name", "a", "--emit=dep-info,metadata", "a.rs"]);
        let parsed = RustcArgs::parse_for(&check_args, &env).unwrap();
        let expected = Some(Threads { args: args(&["-Zthreads=8"]), bootstrap: false });
        assert_eq!(for_stored_compile(&env, &parsed, &check_args), expected);

        // rlib and leaf bin/test compiles also get -Zthreads on modern nightlies.
        let rlib_args = args(&[&modern, "--crate-name", "a", "--crate-type", "lib", "--emit=dep-info,metadata,link", "a.rs"]);
        let parsed_rlib = RustcArgs::parse_for(&rlib_args, &env).unwrap();
        assert_eq!(for_stored_compile(&env, &parsed_rlib, &rlib_args), expected);

        let test_args = args(&[&modern, "--crate-name", "a", "--test", "--emit=dep-info,link", "a.rs"]);
        let parsed_test = RustcArgs::parse_for(&test_args, &env).unwrap();
        assert_eq!(for_stored_compile(&env, &parsed_test, &test_args), expected);

        let bin_args = args(&[&modern, "--crate-name", "a", "--crate-type", "bin", "--emit=dep-info,link", "a.rs"]);
        let parsed_bin = RustcArgs::parse_for(&bin_args, &env).unwrap();
        assert_eq!(for_stored_compile(&env, &parsed_bin, &bin_args), expected);

        // proc-macro / dylib / cdylib / staticlib stay untouched.
        for kind in ["proc-macro", "dylib", "cdylib", "staticlib"] {
            let pm_args = args(&[&modern, "--crate-name", "a", "--crate-type", kind, "--emit=dep-info,link", "a.rs"]);
            let parsed_pm = RustcArgs::parse_for(&pm_args, &env).unwrap();
            assert_eq!(for_stored_compile(&env, &parsed_pm, &pm_args), None, "{kind} untouched");
        }

        // Pre-2026-10-22 nightly is untouched.
        let old_args = args(&[&old, "--crate-name", "a", "--emit=dep-info,metadata", "a.rs"]);
        let parsed_old = RustcArgs::parse_for(&old_args, &env).unwrap();
        assert_eq!(for_stored_compile(&env, &parsed_old, &old_args), None);

        // Opt-out via KACHE_RUSTC_STORED_THREADS=0.
        env.set(STORED_ENV, "0");
        assert_eq!(for_stored_compile(&env, &parsed, &check_args), None);
        assert_eq!(for_stored_compile(&env, &parsed_rlib, &rlib_args), None);
    }
}
