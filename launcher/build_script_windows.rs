//! The program Cargo runs on Windows in place of a build script whose run
//! kache caches: the Windows counterpart of `build_script.rs` beside it.
//!
//! kache's own build script compiles this file when kache is built for a
//! Windows target, and `src/build_script.rs` embeds the result and copies it
//! over every build script it caches. Windows has no `exec`, so it starts the
//! pinned kache as a child with the same arguments, standard handles and
//! environment (plus `KACHE_BUILD_SCRIPT_PATH`, the path Cargo ran), waits
//! for it, and exits with its code. The environment is passed on as a whole,
//! so Cargo's `DEP_<LINKS>_<KEY>` variables arrive whatever their spelling.
//!
//! It reads `.kache-launch` beside itself, written by kache at install time:
//! the preserved script's file name, the pinned kache's path relative to the
//! profile directory, and the way up from this directory to the profile
//! directory, each NUL-terminated (UTF-8). A missing, empty or cut-short
//! record (a power loss) runs `<this path>.kache-real`, or in Cargo's legacy
//! layout `build_script_<name>-<hash>.exe.kache-real`, directly. When that
//! kache is gone (a pruned
//! or partially restored target directory) it runs the preserved script
//! directly: uncached is always acceptable.

use std::path::{Path, PathBuf};
use std::process::Command;

const SHIM_PATH_ENV: &str = "KACHE_BUILD_SCRIPT_PATH";
const LAUNCH_RECORD: &str = ".kache-launch";
const REAL_SUFFIX: &str = ".kache-real";

fn main() {
    match launch() {
        Ok(code) => std::process::exit(code),
        Err(message) => {
            eprintln!("kache: build-script launcher: {message}");
            std::process::exit(127)
        }
    }
}

fn launch() -> Result<i32, String> {
    let invoked = std::env::current_exe().map_err(|error| format!("locating itself: {error}"))?;
    let directory = invoked
        .parent()
        .ok_or("its own path has no directory")?
        .to_path_buf();
    let record = std::fs::read(directory.join(LAUNCH_RECORD));
    let (real, kache) = match record {
        Ok(record) if !torn(&record) => targets(&directory, &record)?,
        // No record, or one a power loss left empty, zero-filled or cut
        // short (kache writes it without flushing it): run the script kache
        // preserved under this path's own name, or in Cargo's legacy layout
        // under the compiled name, uncached. The next install writes the
        // record again.
        record => {
            let mut direct = invoked.clone().into_os_string();
            direct.push(REAL_SUFFIX);
            let found = [Some(PathBuf::from(direct)), legacy_real(&invoked)]
                .into_iter()
                .flatten()
                .find(|real| real.is_file());
            let Some(real) = found else {
                return Err(match record {
                    Ok(_) => "the launch record is incomplete".into(),
                    Err(error) => format!("reading {LAUNCH_RECORD}: {error}"),
                });
            };
            (real, None)
        }
    };
    let arguments = std::env::args_os().skip(1);
    // Resolve the relative hops before CreateProcess: they can push the
    // spelling past MAX_PATH, and verbatim Windows paths cannot contain them.
    let status = match kache
        .and_then(|path| path.canonicalize().ok())
        .filter(|path| path.is_file())
    {
        Some(kache) => Command::new(kache)
            .args(arguments)
            .env(SHIM_PATH_ENV, &invoked)
            .status(),
        None => Command::new(&real).args(arguments).status(),
    }
    .map_err(|error| format!("starting the build script: {error}"))?;
    // The child's whole exit code, an NTSTATUS such as an access violation
    // included.
    Ok(status.code().unwrap_or(1))
}

/// The script kache preserved for a launcher Cargo's legacy layout runs:
/// `<profile>/build/<pkg>-<hash>/build-script-<name>.exe` is a hard link
/// to the compiled `build_script_<name>-<hash>.exe`, which kache preserved as
/// `build_script_<name>-<hash>.exe.kache-real`. `None` for any other path.
fn legacy_real(invoked: &Path) -> Option<PathBuf> {
    let name = invoked.file_name()?.to_str()?;
    let (stem, extension) = name.rsplit_once('.').unwrap_or((name, ""));
    if !stem.starts_with("build-script-") {
        return None;
    }
    let unit = invoked.parent()?.file_name()?.to_str()?;
    let (_, hash) = unit.rsplit_once('-')?;
    if hash.is_empty() || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut compiled = format!("{}-{hash}", stem.replace('-', "_"));
    if !extension.is_empty() {
        compiled.push('.');
        compiled.push_str(extension);
    }
    compiled.push_str(REAL_SUFFIX);
    Some(invoked.with_file_name(compiled))
}

/// Whether a launch record holds less than kache ever writes: two fields, the
/// first a script's name.
fn torn(record: &[u8]) -> bool {
    let mut fields = record.split(|&byte| byte == 0);
    !matches!((fields.next(), fields.next()), (Some(name), Some(_)) if !name.is_empty())
}

/// The preserved script and the pinned kache named by a launch record read
/// from `directory`.
fn targets(directory: &Path, record: &[u8]) -> Result<(PathBuf, Option<PathBuf>), String> {
    let text = std::str::from_utf8(record).map_err(|_| "the launch record is not UTF-8")?;
    let mut fields = text.split('\0');
    let (Some(real_name), Some(kache_relative)) = (fields.next(), fields.next()) else {
        return Err("the launch record is incomplete".into());
    };
    if real_name.is_empty() {
        return Err("the launch record names no script".into());
    }
    let to_profile = fields.next().filter(|field| !field.is_empty());
    let kache = match to_profile {
        Some(to_profile) if !kache_relative.is_empty() => {
            Some(directory.join(to_profile).join(kache_relative))
        }
        _ => None,
    };
    Ok((directory.join(real_name), kache))
}
