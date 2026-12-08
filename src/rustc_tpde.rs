//! The TPDE back end for a checkout's own unoptimized code (`KACHE_RUSTC_TPDE`).
//!
//! rustc 1.102's nightlies can hand code generation to TPDE, a fast LLVM-IR
//! back end, with `-Zllvm-tpde`: rustc loads `tpde-plugin` from its sysroot
//! (`<sysroot>/lib/rustlib/<host>/lib/tpde-plugin.so`), and with `=try` a
//! module TPDE cannot compile goes to LLVM as before. TPDE compiles opt-level
//! 0 code an order of magnitude faster than LLVM's back end.
//!
//! `KACHE_RUSTC_TPDE=try` asks for it on the compiles it suits: a package
//! under the build's working folder (Cargo runs rustc there, with a relative
//! source path, for its workspace's own packages; a registry or git crate's
//! source is absolute), not a Clippy check, compiled at opt-level 0 without
//! LTO, emitting code (`link` or `obj`), for rustc's own host, by a rustc that
//! takes `-Z` options and has the plugin in its sysroot. Anything else
//! compiles as it was asked. A compile that names `-Zllvm-tpde` itself keeps
//! its own.
//!
//! The flag goes onto the compile's arguments before kache reads them, so
//! the compile, its key and its stored entry are those of a caller that
//! passed it: TPDE's output is the same for the same input (checked on a
//! workspace's libraries, byte for byte across runs and target folders), and
//! the key folds the plugin's bytes beside the flag
//! ([`crate::cache_key`]), which `rustc -vV` does not describe. A kache
//! without this setting ignores the variable.

use std::path::{Path, PathBuf};

use crate::args::RustcArgs;
use crate::invocation::InvocationEnv;

/// The variable that turns TPDE on for the compiles it suits.
pub(crate) const ENV: &str = "KACHE_RUSTC_TPDE";

/// The plugin's file name in the sysroot's host library folder.
pub(crate) const PLUGIN: &str = "tpde-plugin";

/// The `-Zllvm-tpde` mode `value` asks for: `try` alone (a module TPDE
/// cannot compile goes to LLVM). Anything else is off.
pub(crate) fn mode(value: Option<&str>) -> Option<&'static str> {
    match value?.trim() {
        "try" | "1" | "on" | "true" | "yes" => Some("try"),
        _ => None,
    }
}

/// `args` (a rustc invocation, rustc first) with `-Zllvm-tpde` added when
/// [`ENV`] asks for it and the compile suits it (module docs); `None` when
/// it stays as it is.
pub(crate) fn args_for(args: &[String], env: &InvocationEnv) -> Option<Vec<String>> {
    let mode = mode(env.var(ENV).ok().as_deref())?;
    let parsed = RustcArgs::parse_for(args, env).ok()?;
    if !suits(&parsed) {
        return None;
    }
    let version = crate::cache_key::rustc_version_text_for(&parsed.rustc, env)?;
    if !crate::rustc_threads::accepts_unstable(&version).unwrap_or(false) {
        return None;
    }
    let host = crate::cache_key::rustc_host_triple(&version)?;
    if parsed.target.as_deref().is_some_and(|target| target != host) {
        return None;
    }
    crate::cache_key::tpde_plugin_for(&parsed, &version, env)?;
    let mut with = args.to_vec();
    with.push(format!("-Zllvm-tpde={mode}"));
    Some(with)
}

/// Whether the compile itself suits TPDE, before its toolchain is asked.
fn suits(parsed: &RustcArgs) -> bool {
    parsed.crate_name.is_some()
        && parsed.source_file.as_deref().is_some_and(Path::is_relative)
        && !parsed.is_clippy_chain()
        && matches!(parsed.get_codegen_opt("opt-level"), None | Some("0"))
        && !lto(parsed)
        && emits_code(parsed)
        && !names_tpde(&parsed.unstable_flags)
}

/// Whether the compile asks for LTO, which TPDE refuses.
fn lto(parsed: &RustcArgs) -> bool {
    let off = |value: Option<&str>| matches!(value, Some("no" | "n" | "off" | "false"));
    parsed
        .codegen_opts
        .iter()
        .any(|(name, value)| match name.as_str() {
            "lto" => !off(value.as_deref()),
            "linker-plugin-lto" => !off(value.as_deref()),
            _ => false,
        })
}

/// Whether the compile writes machine code: `link` (an rlib, a program) or
/// `obj`; no `--emit` at all means `link`.
fn emits_code(parsed: &RustcArgs) -> bool {
    parsed.emit.is_empty() || parsed.emit.iter().any(|kind| kind == "link" || kind == "obj")
}

/// Whether `-Z` options name `llvm-tpde` already.
pub(crate) fn names_tpde(unstable_flags: &[String]) -> bool {
    unstable_flags.iter().any(|flag| {
        let option = flag.split_once('=').map_or(flag.as_str(), |(option, _)| option);
        option.replace('_', "-") == "llvm-tpde"
    })
}

/// Where rustc looks for the plugin in `sysroot` for `host`: the host's
/// library folder (rustc_codegen_llvm's `TpdeWrapper::get_tpde_path`).
pub(crate) fn plugin_in(sysroot: &Path, host: &str) -> PathBuf {
    sysroot
        .join("lib")
        .join("rustlib")
        .join(host)
        .join("lib")
        .join(format!("{PLUGIN}.{}", std::env::consts::DLL_EXTENSION))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(list: &[&str]) -> RustcArgs {
        let args: Vec<String> = list.iter().map(|arg| (*arg).to_owned()).collect();
        RustcArgs::parse(&args).unwrap()
    }

    const LIB: &[&str] = &[
        "rustc",
        "--crate-name",
        "app",
        "--edition=2024",
        "crates/app/src/lib.rs",
        "--crate-type",
        "lib",
        "--emit=dep-info,metadata,link",
        "-C",
        "embed-bitcode=no",
    ];

    fn with(extra: &[&str]) -> RustcArgs {
        let mut list = LIB.to_vec();
        list.extend_from_slice(extra);
        parse(&list)
    }

    #[test]
    fn only_try_turns_it_on() {
        assert_eq!(mode(Some("try")), Some("try"));
        assert_eq!(mode(Some(" 1 ")), Some("try"));
        assert_eq!(mode(Some("only")), None, "a module TPDE refuses must still compile");
        assert_eq!(mode(Some("0")), None);
        assert_eq!(mode(Some("off")), None);
        assert_eq!(mode(None), None);
    }

    #[test]
    fn a_workspace_library_at_opt_level_0_suits_it() {
        assert!(suits(&with(&[])));
        assert!(suits(&with(&["-C", "opt-level=0"])));
        assert!(suits(&with(&["-C", "lto=off"])));
    }

    #[test]
    fn optimized_checked_linted_or_outside_code_does_not() {
        assert!(!suits(&with(&["-C", "opt-level=1"])), "only opt-level 0");
        assert!(!suits(&with(&["-C", "opt-level=2"])));
        assert!(!suits(&with(&["-O"])));
        assert!(!suits(&with(&["-C", "lto"])), "TPDE refuses LTO");
        assert!(!suits(&with(&["-C", "linker-plugin-lto"])));
        assert!(!suits(&with(&["-Zllvm-tpde=only"])), "a compile's own choice stays");
        assert!(!suits(&with(&["-Z", "llvm_tpde"])));
        let check = parse(&[
            "rustc",
            "--crate-name",
            "app",
            "crates/app/src/lib.rs",
            "--emit=dep-info,metadata",
        ]);
        assert!(!suits(&check), "a check writes no code");
        // Absolute on this platform: on Windows a path without a drive is not.
        let registry_source = if cfg!(windows) {
            r"C:\Users\u\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f\serde-1.0.0\src\lib.rs"
        } else {
            "/home/u/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/serde-1.0.0/src/lib.rs"
        };
        let registry = parse(&[
            "rustc",
            "--crate-name",
            "serde",
            registry_source,
            "--emit=dep-info,metadata,link",
        ]);
        assert!(!suits(&registry), "a crate outside the working folder keeps LLVM");
        let clippy = parse(&[
            "/t/bin/clippy-driver",
            "/t/bin/rustc",
            "--crate-name",
            "app",
            "crates/app/src/lib.rs",
            "--emit=dep-info,metadata",
        ]);
        assert!(!suits(&clippy));
    }

    #[test]
    fn a_test_program_suits_it() {
        let test = parse(&[
            "rustc",
            "--crate-name",
            "app",
            "crates/app/src/lib.rs",
            "--emit=dep-info,link",
            "--test",
        ]);
        assert!(suits(&test));
    }

    /// A fixture rustc that reports `release` and the sysroot `sysroot`.
    #[cfg(unix)]
    fn fixture_rustc(dir: &Path, name: &str, release: &str, sysroot: &Path) -> PathBuf {
        let rustc = dir.join(name);
        kache_fs::testutil::write_executable(
            &rustc,
            format!(
                "#!/bin/sh\ncase \"$1\" in\n  -vV|--version) printf 'rustc {release} (fixture)\\nbinary: rustc\\nhost: x86_64-unknown-linux-gnu\\nrelease: {release}\\n' ;;\n  --print) printf '%s\\n' '{}' ;;\n  *) exit 1 ;;\nesac\n",
                sysroot.display()
            ),
        );
        rustc
    }

    /// What the wrapper hands on for a workspace library compiled by
    /// `rustc` with `extra` arguments, `KACHE_RUSTC_TPDE` set to `value`.
    #[cfg(unix)]
    fn handed_on(root: &Path, rustc: &Path, value: Option<&str>, extra: &[&str]) -> Vec<String> {
        let mut env = InvocationEnv::from_parts(
            Vec::<(std::ffi::OsString, std::ffi::OsString)>::new(),
            Some(root.to_path_buf()),
            None,
            root.to_path_buf(),
        );
        env.set("KACHE_CACHE_DIR", root.join("cache"));
        if let Some(value) = value {
            env.set(ENV, value);
        }
        let mut args = vec![rustc.to_string_lossy().into_owned()];
        args.extend(LIB[1..].iter().map(|arg| (*arg).to_owned()));
        args.extend(extra.iter().map(|arg| (*arg).to_owned()));
        args_for(&args, &env).unwrap_or(args)
    }

    /// The flag goes on only where rustc can load the plugin: a nightly whose
    /// sysroot holds it, compiling for its own host.
    #[cfg(unix)]
    #[test]
    fn the_flag_goes_on_where_rustc_can_load_the_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (with_plugin, without) = (root.join("with"), root.join("without"));
        let plugin = plugin_in(&with_plugin, "x86_64-unknown-linux-gnu");
        std::fs::create_dir_all(plugin.parent().unwrap()).unwrap();
        std::fs::write(&plugin, b"plugin").unwrap();
        std::fs::create_dir_all(&without).unwrap();
        let nightly = fixture_rustc(&root, "nightly", "1.102.0-nightly", &with_plugin);
        let bare = fixture_rustc(&root, "bare", "1.102.0-nightly", &without);
        let stable = fixture_rustc(&root, "stable", "1.100.1", &with_plugin);
        let tpde = |args: Vec<String>| args.iter().filter(|arg| arg.starts_with("-Zllvm-tpde")).count();

        let on = handed_on(&root, &nightly, Some("try"), &[]);
        assert_eq!(on.last().map(String::as_str), Some("-Zllvm-tpde=try"));
        assert_eq!(tpde(on), 1);
        let host = handed_on(&root, &nightly, Some("try"), &["--target", "x86_64-unknown-linux-gnu"]);
        assert_eq!(tpde(host), 1, "the host named as the target is the host");
        assert_eq!(tpde(handed_on(&root, &nightly, None, &[])), 0, "off unless asked for");
        assert_eq!(tpde(handed_on(&root, &bare, Some("try"), &[])), 0, "no plugin: rustc would fail");
        assert_eq!(tpde(handed_on(&root, &stable, Some("try"), &[])), 0, "a release takes no -Z");
        let wasm = handed_on(&root, &nightly, Some("try"), &["--target", "wasm32-unknown-unknown"]);
        assert_eq!(tpde(wasm), 0, "the plugin is the host's");
        let windows = handed_on(&root, &nightly, Some("try"), &["--target", "x86_64-pc-windows-msvc"]);
        assert_eq!(tpde(windows), 0);
    }

    #[test]
    fn the_plugin_is_in_the_hosts_library_folder() {
        assert_eq!(
            plugin_in(Path::new("/s"), "x86_64-unknown-linux-gnu"),
            PathBuf::from(format!(
                "/s/lib/rustlib/x86_64-unknown-linux-gnu/lib/tpde-plugin.{}",
                std::env::consts::DLL_EXTENSION
            ))
        );
    }
}
