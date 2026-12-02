//! A portable identity for the units Clippy's driver compiles.
//!
//! `cargo clippy` runs each workspace member through `clippy-driver`, which it
//! names as `RUSTC_WORKSPACE_WRAPPER` by its absolute path. Cargo hashes that
//! path into a member unit's `-C metadata` and `-C extra-filename` (its
//! `compute_metadata`, to keep Clippy's outputs apart from `cargo check`'s),
//! so the same member compiled from another toolchain folder (another
//! `RUSTUP_HOME`, another user's home) gets another crate id, other symbol
//! hashes and other file names, and its key matches no other machine's.
//!
//! For such a unit Kache hands rustc a portable id instead: a hash of what
//! decides the unit, with every path left out, and of the identity its
//! dependencies were given the same way. The compiler, or a hit, writes the
//! unit's outputs as `<crate>-<portable id>`, and once it ends with success
//! each is linked to the name Cargo expects, `<crate>-<Cargo's id>`; the
//! portable names stay beside them, where rustc looks for a dependency's
//! dependencies first. Beside the outputs, `lib<crate>-<Cargo's id>.kache-unit`
//! holds the portable id, which a unit above reads for its `--extern`.
//!
//! The id comes from the arguments alone, never from a dependency's bytes, so
//! an edit below a unit leaves its name, crate id and incremental session
//! where they were. Left out, and keyed as Cargo spells them: units that may
//! hand Cargo their metadata before they end (a library compiled to both
//! `metadata` and `link`, which Cargo can pipeline on rustc's artifact
//! notice), units with explicit output paths, and every unit while
//! `KACHE_CLIPPY_UNIT_ID=0`.

use crate::args::{ExternDep, RustcArgs, format_crate_output_stem};
use crate::invocation::InvocationEnv;
use anyhow::Result;
use std::path::{Path, PathBuf};

/// The extension of the file holding a unit's portable id.
const SIDECAR_EXTENSION: &str = "kache-unit";

/// Changes whenever the id is computed differently.
const ID_VERSION: &str = "kache.workspace-wrapper-unit.v1";

/// Codegen options that name a path or the unit's own id, never what it is.
const LEFT_OUT_CODEGEN: [&str; 6] = [
    "metadata",
    "extra-filename",
    "incremental",
    "linker",
    "link-arg",
    "link-args",
];

/// Run one rustc invocation through `run`, with the portable id when `args`
/// is a Clippy unit that can take one.
pub(crate) fn run_for(
    args: &[String],
    env: &InvocationEnv,
    run: impl FnOnce(&[String]) -> Result<i32>,
) -> Result<i32> {
    let Ok(parsed) = RustcArgs::parse_for(args, env) else {
        return run(args);
    };
    if !parsed.is_clippy_chain() {
        return run(args);
    }
    let Some(plan) = Plan::new(args, &parsed, env) else {
        // A unit compiled under Cargo's id leaves no portable id behind for
        // the units above it to read.
        if let Some(sidecar) = sidecar_path(&parsed, parsed.extra_filename.as_deref()) {
            let _ = remove_file(&sidecar);
        }
        return run(args);
    };
    if let Err(error) = write_file(&plan.sidecar, plan.id.as_bytes()) {
        tracing::debug!(%error, "portable unit id: no sidecar, compiling under Cargo's id");
        return run(args);
    }
    let exit = run(&plan.args)?;
    if exit != 0 {
        return Ok(exit);
    }
    match plan.link_cargo_names() {
        Ok(()) => Ok(exit),
        Err(error) => {
            use std::io::Write as _;
            let _ = writeln!(
                crate::invocation::io::stderr(),
                "kache: could not link {}'s outputs to Cargo's names: {error:#}",
                plan.crate_name
            );
            Ok(1)
        }
    }
}

/// One unit's rewrite: its new argv, where its outputs land and their names.
struct Plan {
    args: Vec<String>,
    /// The response file `args` names, kept until the compile ends.
    _response: Option<crate::compile::RustcResponseFile>,
    id: String,
    sidecar: PathBuf,
    out_dir: PathBuf,
    crate_name: String,
    emit: Vec<String>,
    /// Cargo's `-C extra-filename` and the portable one, when Cargo passed one.
    names: Option<(String, String)>,
}

impl Plan {
    fn new(args: &[String], parsed: &RustcArgs, env: &InvocationEnv) -> Option<Self> {
        if !applies(parsed) {
            return None;
        }
        let crate_name = parsed.crate_name.clone()?;
        let out_dir = parsed.resolve_invocation_path(parsed.out_dir.as_deref()?)?;
        let cargo_extra = parsed.extra_filename.clone();
        if cargo_extra.as_deref().is_some_and(|extra| {
            !extra
                .strip_prefix('-')
                .is_some_and(crate::cargo_layout::is_unit_hash)
        }) {
            return None;
        }
        let rustc = parsed.inner_rustc.as_deref()?;
        let tools = Tools {
            wrapper: parsed.rustc.file_stem()?.to_str()?.to_ascii_lowercase(),
            rustc: crate::cache_key::get_rustc_version_for(rustc, env).ok()?,
            driver: crate::cache_key::get_clippy_version_for(&parsed.rustc, env).ok()?,
        };
        let id = portable_id(parsed, &tools, |path| dependency_id(parsed, path));
        let extra = format!("-{id}");
        let rewritten = rewrite_identity(
            &parsed.all_args,
            &id,
            cargo_extra.is_some().then_some(extra.as_str()),
        )?;
        let (rustc_args, response) = if parsed.has_expanded_argfiles() {
            let temp = env.resolve(env.temp_dir())?;
            let response = crate::compile::RustcResponseFile::new_in(
                &temp,
                rewritten.iter().map(String::as_str),
            )
            .ok()?;
            (vec![response.argument().to_string()], Some(response))
        } else {
            (rewritten, None)
        };
        let wrapper_args = args.len().checked_sub(parsed.raw_args().len())?;
        let mut args = args[..wrapper_args].to_vec();
        args.extend(rustc_args);
        Some(Self {
            args,
            _response: response,
            sidecar: sidecar_path(parsed, cargo_extra.as_deref())?,
            id,
            out_dir,
            crate_name,
            emit: parsed.emit.clone(),
            names: cargo_extra.map(|cargo| (cargo, extra)),
        })
    }

    /// Link each output rustc wrote under the portable name to Cargo's name.
    fn link_cargo_names(&self) -> Result<()> {
        let Some((cargo, portable)) = &self.names else {
            return Ok(());
        };
        let from = format_crate_output_stem(&self.crate_name, portable);
        let to = format_crate_output_stem(&self.crate_name, cargo);
        let outputs = crate::compile::discover_output_files(
            None,
            Some(&self.out_dir),
            Some(&self.crate_name),
            Some(portable),
            &self.emit,
        )?;
        for (path, name) in outputs {
            let Some(cargo_name) = cargo_name(&name, &from, &to) else {
                continue;
            };
            replace_with_link(&path, &self.out_dir.join(cargo_name))?;
        }
        Ok(())
    }
}

/// Whether a Clippy unit can take the portable id.
fn applies(args: &RustcArgs) -> bool {
    let off = args
        .invocation_env()
        .var("KACHE_CLIPPY_UNIT_ID")
        .is_ok_and(|value| {
            ["0", "off", "false", "no"].contains(&value.trim().to_ascii_lowercase().as_str())
        });
    // Cargo may start the units above a library on rustc's notice that its
    // metadata is written, before this wrapper could give it Cargo's name.
    let pipelinable = args.emits_rlib() && args.emit.iter().any(|kind| kind == "metadata");
    !off && !pipelinable
        && !args.argfile_expansion_failed()
        && args.output.is_none()
        && !args.explicit_emit_output
}

/// What the id folds besides the arguments: the tools that compile the unit.
struct Tools {
    /// The workspace wrapper's file name, without its folder.
    wrapper: String,
    /// The inner rustc's `-vV`.
    rustc: String,
    /// The wrapper's `--version`.
    driver: String,
}

/// The portable id of a unit: 16 hex digits, the shape of Cargo's own.
///
/// It folds what Kache keys a unit by, without the paths: the tools, the
/// crate's name, types, edition, target, emit kinds, codegen options but the
/// unit's own id and paths, cfgs, `-Z` and lint flags, native libraries and
/// the remaining arguments, the source path as Cargo spelled it relative to
/// the workspace, the package, and each `--extern` by name and by
/// `dependency` (the dependency's portable id, or Cargo's file name).
fn portable_id(args: &RustcArgs, tools: &Tools, dependency: impl Fn(&Path) -> String) -> String {
    let mut hasher = blake3::Hasher::new();
    let mut fold = |field: &str, value: &str| {
        for part in [field, value] {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part.as_bytes());
        }
    };
    fold("version", ID_VERSION);
    fold("wrapper", &tools.wrapper);
    fold("rustc", &tools.rustc);
    fold("driver", &tools.driver);
    fold("crate", args.crate_name.as_deref().unwrap_or_default());
    for kind in &args.crate_types {
        fold("type", kind);
    }
    fold("edition", args.edition.as_deref().unwrap_or_default());
    fold("test", if args.is_test { "1" } else { "0" });
    fold("target", args.target.as_deref().unwrap_or_default());
    let mut emit: Vec<&str> = args.emit.iter().map(String::as_str).collect();
    emit.sort_unstable();
    for kind in emit {
        fold("emit", kind);
    }
    for (name, value) in &args.codegen_opts {
        if !LEFT_OUT_CODEGEN.contains(&name.as_str()) {
            fold("codegen", name);
            fold("value", value.as_deref().unwrap_or_default());
        }
    }
    for (field, values) in [
        ("cfg", &args.cfgs),
        ("unstable", &args.unstable_flags),
        ("lint", &args.outcome_lint_flags),
        ("native", &args.link_libs),
        ("residual", &args.residual_args),
    ] {
        for value in values {
            fold(field, value);
        }
    }
    fold("source", &source_identity(args));
    let env = args.invocation_env();
    for name in ["CARGO_PKG_NAME", "CARGO_PKG_VERSION"] {
        fold(name, &env.var(name).unwrap_or_default());
    }
    for ExternDep { name, path } in &args.externs {
        fold("extern", name);
        fold("of", &path.as_deref().map(&dependency).unwrap_or_default());
    }
    hasher.finalize().to_hex()[..16].to_string()
}

/// The source file as Cargo spelled it, relative to the working directory
/// when it is below it: Cargo runs a member's rustc in the workspace root.
fn source_identity(args: &RustcArgs) -> String {
    let Some(source) = args.source_file.as_deref() else {
        return String::new();
    };
    let relative = args
        .invocation_env()
        .cwd()
        .and_then(|cwd| source.strip_prefix(cwd).ok())
        .unwrap_or(source);
    relative.to_string_lossy().into_owned()
}

/// What a unit folds for one of its `--extern` files: the portable id its
/// sidecar holds, else the file's name, which carries Cargo's id and no path.
fn dependency_id(args: &RustcArgs, path: &Path) -> String {
    let Some(path) = args.resolve_invocation_path(path) else {
        return String::new();
    };
    if let Some(id) = extern_sidecar(&path)
        .and_then(|sidecar| std::fs::read_to_string(sidecar).ok())
        .filter(|id| crate::cargo_layout::is_unit_hash(id))
    {
        return format!("id:{id}");
    }
    format!(
        "file:{}",
        path.file_name().unwrap_or_default().to_string_lossy()
    )
}

/// `<out-dir>/lib<crate><Cargo's extra filename>.kache-unit`.
fn sidecar_path(args: &RustcArgs, cargo_extra: Option<&str>) -> Option<PathBuf> {
    let stem = format_crate_output_stem(args.crate_name.as_deref()?, cargo_extra.unwrap_or(""));
    Some(
        args.resolve_invocation_path(args.out_dir.as_deref()?)?
            .join(format!("lib{stem}.{SIDECAR_EXTENSION}")),
    )
}

/// The sidecar beside an `--extern` file: `libfoo-<id>.rmeta` (or `.rlib`,
/// `.so`, `.dylib`) and Windows' `foo-<id>.dll` both have
/// `libfoo-<id>.kache-unit`.
fn extern_sidecar(path: &Path) -> Option<PathBuf> {
    let stem = path.file_stem()?.to_str()?;
    let windows_dll = path.extension().is_some_and(|extension| extension == "dll");
    let name = if stem.starts_with("lib") && !windows_dll {
        format!("{stem}.{SIDECAR_EXTENSION}")
    } else {
        format!("lib{stem}.{SIDECAR_EXTENSION}")
    };
    Some(path.with_file_name(name))
}

/// `args` with `-C metadata` set to `id` and, when given, `-C extra-filename`
/// to `extra`. `None` unless exactly one `-C metadata` was there to replace,
/// and no extra filename when `extra` is `None`.
fn rewrite_identity(args: &[String], id: &str, extra: Option<&str>) -> Option<Vec<String>> {
    let mut rewritten = Vec::with_capacity(args.len());
    let (mut metadata, mut extras) = (0, 0);
    let mut codegen_value = false;
    for arg in args {
        let (prefix, value) = if codegen_value {
            ("", arg.as_str())
        } else if let Some(value) = arg.strip_prefix("--codegen=") {
            ("--codegen=", value)
        } else if let Some(value) = arg.strip_prefix("-C").filter(|value| !value.is_empty()) {
            ("-C", value)
        } else {
            codegen_value = arg == "-C" || arg == "--codegen";
            rewritten.push(arg.clone());
            continue;
        };
        codegen_value = false;
        let replaced = match value.split_once('=').map(|(name, _)| name) {
            Some("metadata") => {
                metadata += 1;
                format!("{prefix}metadata={id}")
            }
            Some("extra-filename") => {
                extras += 1;
                format!("{prefix}extra-filename={}", extra?)
            }
            _ => arg.clone(),
        };
        rewritten.push(replaced);
    }
    (metadata == 1 && extras == usize::from(extra.is_some())).then_some(rewritten)
}

/// The name Cargo expects for an output rustc wrote as `name`: `from` (the
/// crate's stem under the portable id) replaced by `to`, after an optional
/// `lib`.
fn cargo_name(name: &str, from: &str, to: &str) -> Option<String> {
    let (lib, rest) = match name.strip_prefix("lib") {
        Some(rest) if rest.starts_with(from) => ("lib", rest),
        _ => ("", name),
    };
    let suffix = rest.strip_prefix(from)?;
    (suffix.is_empty() || suffix.starts_with('.')).then(|| format!("{lib}{to}{suffix}"))
}

/// Make `target` another name of `source`: a hard link, else a copy.
fn replace_with_link(source: &Path, target: &Path) -> Result<()> {
    use kache_store::workspace::{Operation, dispatch};
    remove_file(target)?;
    let linked = dispatch(Operation::Hardlink(source, target))
        .unwrap_or_else(|| std::fs::hard_link(source, target));
    if linked.is_ok() {
        return Ok(());
    }
    let executable = is_executable(source);
    dispatch(Operation::Copy(source, target, executable))
        .unwrap_or_else(|| kache_fs::copy_writable(source, target, executable).map(drop))?;
    Ok(())
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        false
    }
}

fn remove_file(path: &Path) -> Result<()> {
    kache_store::link::clear_target(path)
}

fn write_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use kache_store::workspace::{Operation, dispatch};
    dispatch(Operation::Write(path, bytes, 0o644)).unwrap_or_else(|| std::fs::write(path, bytes))
}

#[cfg(test)]
mod tests;
