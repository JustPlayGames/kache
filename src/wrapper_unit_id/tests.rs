use super::*;

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn env_in(cwd: &Path, vars: &[(&str, &str)]) -> InvocationEnv {
    InvocationEnv::from_parts(
        vars.iter().copied(),
        Some(cwd.to_path_buf()),
        None,
        cwd.join("tmp"),
    )
}

fn parse(argv: &[String], env: &InvocationEnv) -> RustcArgs {
    RustcArgs::parse_for(argv, env).unwrap()
}

fn tools() -> Tools {
    Tools {
        wrapper: "clippy-driver".into(),
        rustc: "rustc 1.100.1".into(),
        driver: "clippy 0.1.100".into(),
    }
}

/// A Clippy unit as Cargo spells it from a checkout at `root` with the
/// driver in `toolchain`, plus `extra` arguments.
fn clippy_unit(root: &str, toolchain: &str, cargo_id: &str, extra: &[&str]) -> Vec<String> {
    let mut argv = strings(&[
        &format!("{toolchain}/bin/clippy-driver"),
        &format!("{toolchain}/bin/rustc"),
        "--crate-name",
        "app",
        "--edition=2021",
        "crates/app/src/lib.rs",
        "--error-format=json",
        "--json=diagnostic-rendered-ansi,artifacts,future-incompat",
        "--crate-type",
        "lib",
        "--emit=dep-info,metadata",
        "-C",
        "debuginfo=2",
        "--cfg",
        "feature=\"default\"",
        "-C",
        &format!("metadata={cargo_id}"),
        "-C",
        &format!("extra-filename=-{cargo_id}"),
        "--out-dir",
        &format!("{root}/target/debug/deps"),
        "-L",
        &format!("dependency={root}/target/debug/deps"),
        "--extern",
        &format!("leaf={root}/target/debug/deps/libleaf-0123456789abcdef.rmeta"),
    ]);
    argv.extend(strings(extra));
    argv
}

fn id_of(argv: &[String], cwd: &Path, vars: &[(&str, &str)]) -> String {
    let env = env_in(cwd, vars);
    let args = parse(argv, &env);
    portable_id(&args, &tools(), |path| {
        path.file_name().unwrap().to_string_lossy().into_owned()
    })
}

#[test]
fn the_id_leaves_out_paths_diagnostics_and_cargos_own_id() {
    let here = id_of(
        &clippy_unit(
            "/work/one",
            "/home/a/.rustup/toolchains/x",
            "aaaaaaaaaaaaaaaa",
            &[],
        ),
        Path::new("/work/one"),
        &[],
    );
    assert_eq!(here.len(), 16);
    assert!(crate::cargo_layout::is_unit_hash(&here));
    let elsewhere = clippy_unit(
        "/srv/two",
        "/opt/tools/rustup/toolchains/x",
        "bbbbbbbbbbbbbbbb",
        &[
            "-C",
            "incremental=/srv/two/target/debug/incremental",
            "-C",
            "linker=/opt/cc",
            "--diagnostic-width=120",
            "--color=always",
            "--remap-path-prefix=/srv/two=.",
            "-L",
            "native=/srv/two/out",
        ],
    );
    assert_eq!(id_of(&elsewhere, Path::new("/srv/two"), &[]), here);
}

#[test]
fn the_id_changes_with_what_decides_the_unit() {
    let root = Path::new("/work/one");
    let base = clippy_unit("/work/one", "/t", "aaaaaaaaaaaaaaaa", &[]);
    let vars = [("CARGO_PKG_NAME", "app"), ("CARGO_PKG_VERSION", "0.1.0")];
    let id = id_of(&base, root, &vars);
    let swap = |from: &str, to: &str| -> Vec<String> {
        let mut argv = base.clone();
        let at = argv.iter().position(|arg| arg == from).unwrap();
        argv[at] = to.to_string();
        argv
    };
    let add = |extra: &[&str]| {
        let mut argv = base.clone();
        argv.extend(strings(extra));
        argv
    };
    let cases: Vec<(&str, Vec<String>)> = vec![
        ("crate name", swap("app", "other")),
        ("crate type", swap("lib", "rlib")),
        ("edition", swap("--edition=2021", "--edition=2024")),
        (
            "emit",
            swap("--emit=dep-info,metadata", "--emit=dep-info,link"),
        ),
        (
            "source",
            swap("crates/app/src/lib.rs", "crates/app/src/main.rs"),
        ),
        ("codegen", swap("debuginfo=2", "debuginfo=0")),
        ("cfg", swap("feature=\"default\"", "feature=\"extra\"")),
        ("test", add(&["--test"])),
        ("target", add(&["--target", "wasm32-unknown-unknown"])),
        ("unstable", add(&["-Z", "share-generics"])),
        ("lint", add(&["-D", "warnings"])),
        ("native library", add(&["-l", "z"])),
        ("extern name", add(&["--extern", "more"])),
        (
            "extern",
            swap(
                "leaf=/work/one/target/debug/deps/libleaf-0123456789abcdef.rmeta",
                "leaf=/work/one/target/debug/deps/libleaf-fedcba9876543210.rmeta",
            ),
        ),
    ];
    for (what, argv) in cases {
        assert_ne!(id_of(&argv, root, &vars), id, "{what}");
    }
    for (name, value) in [
        ("CARGO_PKG_NAME", "renamed"),
        ("CARGO_PKG_VERSION", "0.2.0"),
    ] {
        let mut changed = vars;
        changed.iter_mut().find(|(var, _)| *var == name).unwrap().1 = value;
        assert_ne!(id_of(&base, root, &changed), id, "{name}");
    }
    let env = env_in(root, &vars);
    let args = parse(&base, &env);
    let dependency = |path: &Path| path.file_name().unwrap().to_string_lossy().into_owned();
    for tools in [
        Tools {
            wrapper: "other-driver".into(),
            ..tools()
        },
        Tools {
            rustc: "rustc 1.101.0".into(),
            ..tools()
        },
        Tools {
            driver: "clippy 0.1.101".into(),
            ..tools()
        },
    ] {
        assert_ne!(portable_id(&args, &tools, dependency), id);
    }
}

#[test]
fn an_absolute_source_below_the_checkout_counts_as_cargos_relative_one() {
    let relative = clippy_unit("/work/one", "/t", "aaaaaaaaaaaaaaaa", &[]);
    let mut absolute = relative.clone();
    let at = absolute
        .iter()
        .position(|arg| arg == "crates/app/src/lib.rs")
        .unwrap();
    absolute[at] = "/srv/two/crates/app/src/lib.rs".into();
    let root = Path::new("/srv/two");
    assert_eq!(id_of(&absolute, root, &[]), id_of(&relative, root, &[]));
    absolute[at] = "/elsewhere/crates/app/src/lib.rs".into();
    assert_ne!(id_of(&absolute, root, &[]), id_of(&relative, root, &[]));
}

#[test]
fn a_dependency_counts_by_its_portable_id_never_by_its_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let env = env_in(dir.path(), &[]);
    let args = parse(&clippy_unit("/w", "/t", "aaaaaaaaaaaaaaaa", &[]), &env);
    let rmeta = dir.path().join("libleaf-0123456789abcdef.rmeta");
    std::fs::write(&rmeta, b"first bytes").unwrap();
    assert_eq!(
        dependency_id(&args, &rmeta),
        "file:libleaf-0123456789abcdef.rmeta"
    );
    let sidecar = dir.path().join("libleaf-0123456789abcdef.kache-unit");
    std::fs::write(&sidecar, b"not an id").unwrap();
    assert_eq!(
        dependency_id(&args, &rmeta),
        "file:libleaf-0123456789abcdef.rmeta"
    );
    std::fs::write(&sidecar, b"1111222233334444").unwrap();
    assert_eq!(dependency_id(&args, &rmeta), "id:1111222233334444");
    std::fs::write(&rmeta, b"other bytes after an edit").unwrap();
    assert_eq!(dependency_id(&args, &rmeta), "id:1111222233334444");
    // A relative extern resolves against the invocation's directory.
    assert_eq!(
        dependency_id(&args, Path::new("libleaf-0123456789abcdef.rmeta")),
        "id:1111222233334444"
    );
}

#[test]
fn an_externs_sidecar_sits_beside_it_under_the_lib_name() {
    for (extern_file, sidecar) in [
        ("/t/deps/libleaf-01.rmeta", "/t/deps/libleaf-01.kache-unit"),
        ("/t/deps/libleaf-01.rlib", "/t/deps/libleaf-01.kache-unit"),
        ("/t/deps/libshout-01.so", "/t/deps/libshout-01.kache-unit"),
        ("/t/deps/shout-01.dll", "/t/deps/libshout-01.kache-unit"),
        ("/t/deps/liblib-01.dll", "/t/deps/libliblib-01.kache-unit"),
    ] {
        assert_eq!(
            extern_sidecar(Path::new(extern_file)),
            Some(PathBuf::from(sidecar)),
            "{extern_file}"
        );
    }
}

#[test]
fn the_rewrite_replaces_each_spelling_of_the_two_options() {
    let id = "1111222233334444";
    let extra = Some("-1111222233334444");
    for (argv, expected) in [
        (
            vec![
                "-C",
                "metadata=aa",
                "-C",
                "extra-filename=-aa",
                "--cfg",
                "x",
            ],
            Some(vec![
                "-C",
                "metadata=1111222233334444",
                "-C",
                "extra-filename=-1111222233334444",
                "--cfg",
                "x",
            ]),
        ),
        (
            vec![
                "-Cmetadata=aa",
                "--codegen=extra-filename=-aa",
                "-Copt-level=1",
            ],
            Some(vec![
                "-Cmetadata=1111222233334444",
                "--codegen=extra-filename=-1111222233334444",
                "-Copt-level=1",
            ]),
        ),
        (
            vec!["--codegen", "metadata=aa", "--codegen=extra-filename=-aa"],
            Some(vec![
                "--codegen",
                "metadata=1111222233334444",
                "--codegen=extra-filename=-1111222233334444",
            ]),
        ),
        // A cfg named like the option is not one.
        (
            vec!["--cfg", "metadata=aa", "-C", "extra-filename=-aa"],
            None,
        ),
        (vec!["-C", "extra-filename=-aa"], None),
        (
            vec![
                "-C",
                "metadata=aa",
                "-C",
                "metadata=bb",
                "-C",
                "extra-filename=-aa",
            ],
            None,
        ),
    ] {
        assert_eq!(
            rewrite_identity(&strings(&argv), id, extra),
            expected.map(|expected| strings(&expected)),
            "{argv:?}"
        );
    }
    // Without Cargo's extra filename only the metadata changes, and an extra
    // filename the plan did not expect stops the rewrite.
    assert_eq!(
        rewrite_identity(&strings(&["-C", "metadata=aa"]), id, None),
        Some(strings(&["-C", "metadata=1111222233334444"]))
    );
    assert_eq!(
        rewrite_identity(
            &strings(&["-C", "metadata=aa", "-C", "extra-filename=-aa"]),
            id,
            None
        ),
        None
    );
    assert_eq!(
        rewrite_identity(&strings(&["-C", "metadata=aa"]), id, extra),
        None
    );
}

#[test]
fn an_output_takes_cargos_name_for_the_same_kind() {
    for (name, from, to, expected) in [
        (
            "libapp-vv.rmeta",
            "app-vv",
            "app-xx",
            Some("libapp-xx.rmeta"),
        ),
        ("app-vv.d", "app-vv", "app-xx", Some("app-xx.d")),
        ("app-vv", "app-vv", "app-xx", Some("app-xx")),
        ("app-vv.exe", "app-vv", "app-xx", Some("app-xx.exe")),
        (
            "liblibx-vv.rmeta",
            "libx-vv",
            "libx-xx",
            Some("liblibx-xx.rmeta"),
        ),
        ("libx-vv.d", "libx-vv", "libx-xx", Some("libx-xx.d")),
        ("libapp-vvw.rmeta", "app-vv", "app-xx", None),
        ("other-vv.d", "app-vv", "app-xx", None),
    ] {
        assert_eq!(cargo_name(name, from, to).as_deref(), expected, "{name}");
    }
}

#[test]
fn only_units_whose_outputs_cargo_reads_after_they_end_take_the_id() {
    let root = Path::new("/w");
    let base = |extra: &[&str]| {
        let mut argv = strings(&[
            "/t/clippy-driver",
            "/t/rustc",
            "--crate-name",
            "app",
            "src/lib.rs",
            "--out-dir",
            "/w/deps",
        ]);
        argv.extend(strings(extra));
        argv
    };
    for (what, argv, vars, expected) in [
        (
            "check",
            base(&["--crate-type", "lib", "--emit=dep-info,metadata"]),
            &[][..],
            true,
        ),
        (
            "program",
            base(&["--crate-type", "bin", "--emit=dep-info,link"]),
            &[],
            true,
        ),
        (
            "library build",
            base(&["--crate-type", "lib", "--emit=dep-info,link"]),
            &[],
            true,
        ),
        (
            "pipelinable library",
            base(&["--crate-type", "lib", "--emit=dep-info,metadata,link"]),
            &[],
            false,
        ),
        (
            "pipelinable rlib",
            base(&["--crate-type", "rlib", "--emit=dep-info,metadata,link"]),
            &[],
            false,
        ),
        (
            "proc macro",
            base(&[
                "--crate-type",
                "proc-macro",
                "--emit=dep-info,metadata,link",
            ]),
            &[],
            true,
        ),
        (
            "output path",
            base(&["--emit=metadata", "-o", "/w/x.rmeta"]),
            &[],
            false,
        ),
        (
            "emit path",
            base(&["--emit=metadata=/w/x.rmeta"]),
            &[],
            false,
        ),
        (
            "missing response file",
            base(&["@/w/missing.args"]),
            &[],
            false,
        ),
        (
            "turned off",
            base(&["--emit=metadata"]),
            &[("KACHE_CLIPPY_UNIT_ID", "0")],
            false,
        ),
        (
            "left on",
            base(&["--emit=metadata"]),
            &[("KACHE_CLIPPY_UNIT_ID", "1")],
            true,
        ),
    ] {
        let env = env_in(root, vars);
        assert_eq!(applies(&parse(&argv, &env)), expected, "{what}");
    }
}

/// A Clippy chain of stand-in tools in `dir`, compiling `app` into `deps`.
#[cfg(unix)]
fn stand_in_chain(dir: &Path, extra: &[&str]) -> (Vec<String>, InvocationEnv) {
    use std::os::unix::fs::PermissionsExt;
    let bin = dir.join("toolchain/bin");
    std::fs::create_dir_all(&bin).unwrap();
    for (tool, says) in [
        ("rustc", "rustc 1.100.1\nhost: x86_64-unknown-linux-gnu"),
        ("clippy-driver", "clippy 0.1.100"),
    ] {
        let path = bin.join(tool);
        std::fs::write(&path, format!("#!/bin/sh\nprintf '%s\\n' '{says}'\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::create_dir_all(dir.join("deps")).unwrap();
    std::fs::create_dir_all(dir.join("tmp")).unwrap();
    let mut argv = vec![
        bin.join("clippy-driver").display().to_string(),
        bin.join("rustc").display().to_string(),
    ];
    argv.extend(strings(&[
        "--crate-name",
        "app",
        "src/lib.rs",
        "--crate-type",
        "lib",
        "--emit=dep-info,metadata",
        "-C",
        "metadata=aaaaaaaaaaaaaaaa",
        "-C",
        "extra-filename=-aaaaaaaaaaaaaaaa",
        "--out-dir",
    ]));
    argv.push(dir.join("deps").display().to_string());
    argv.extend(strings(extra));
    let cache = dir.join("cache");
    let env = env_in(dir, &[("XDG_CACHE_HOME", cache.to_str().unwrap())]);
    (argv, env)
}

/// What a compiler run with `args` writes, as rustc names it.
#[cfg(unix)]
fn compile_into(dir: &Path, args: &[String]) -> String {
    let joined = args.join(" ");
    let extra = joined
        .split("extra-filename=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap()
        .to_string();
    std::fs::write(dir.join(format!("deps/libapp{extra}.rmeta")), b"metadata").unwrap();
    std::fs::write(dir.join(format!("deps/app{extra}.d")), b"dep-info").unwrap();
    extra
}

#[cfg(unix)]
#[test]
fn a_clippy_unit_compiles_under_the_portable_id_and_ends_under_cargos_names() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let (argv, env) = stand_in_chain(dir.path(), &[]);
    let deps = dir.path().join("deps");
    // A stale output from an earlier compile, read-only as a restore leaves it.
    let stale = deps.join("libapp-aaaaaaaaaaaaaaaa.rmeta");
    std::fs::write(&stale, b"stale").unwrap();
    let mut readonly = std::fs::metadata(&stale).unwrap().permissions();
    readonly.set_readonly(true);
    std::fs::set_permissions(&stale, readonly).unwrap();

    let mut seen = None;
    let exit = run_for(&argv, &env, |args| {
        seen = Some(args.to_vec());
        compile_into(dir.path(), args);
        Ok(0)
    })
    .unwrap();
    assert_eq!(exit, 0);
    let seen = seen.unwrap();
    assert_eq!(seen[..2], argv[..2], "the chain's programs stay");
    let id = std::fs::read_to_string(deps.join("libapp-aaaaaaaaaaaaaaaa.kache-unit")).unwrap();
    assert!(crate::cargo_layout::is_unit_hash(&id));
    assert!(seen.contains(&format!("metadata={id}")), "{seen:?}");
    assert!(seen.contains(&format!("extra-filename=-{id}")), "{seen:?}");
    for (portable, cargo) in [
        (
            format!("libapp-{id}.rmeta"),
            "libapp-aaaaaaaaaaaaaaaa.rmeta",
        ),
        (format!("app-{id}.d"), "app-aaaaaaaaaaaaaaaa.d"),
    ] {
        let portable = std::fs::metadata(deps.join(portable)).unwrap();
        let cargo = std::fs::metadata(deps.join(cargo)).unwrap();
        assert_eq!(cargo.ino(), portable.ino(), "{cargo:?}");
    }
    assert_eq!(std::fs::read(&stale).unwrap(), b"metadata");

    // The same unit from another toolchain folder takes the same id.
    let other = tempfile::tempdir().unwrap();
    let (moved, moved_env) = stand_in_chain(other.path(), &[]);
    let mut moved_id = None;
    run_for(&moved, &moved_env, |args| {
        moved_id = Some(compile_into(other.path(), args));
        Ok(0)
    })
    .unwrap();
    assert_eq!(moved_id.unwrap(), format!("-{id}"));
}

#[cfg(unix)]
#[test]
fn a_failed_clippy_unit_leaves_cargos_names_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (argv, env) = stand_in_chain(dir.path(), &[]);
    let exit = run_for(&argv, &env, |args| {
        compile_into(dir.path(), args);
        Ok(101)
    })
    .unwrap();
    assert_eq!(exit, 101);
    assert!(
        !dir.path()
            .join("deps/libapp-aaaaaaaaaaaaaaaa.rmeta")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn a_response_file_is_rewritten_into_one_of_kaches() {
    let dir = tempfile::tempdir().unwrap();
    let (argv, env) = stand_in_chain(dir.path(), &[]);
    let file = dir.path().join("cargo.args");
    std::fs::write(&file, argv[2..].join("\n")).unwrap();
    let compact = vec![
        argv[0].clone(),
        argv[1].clone(),
        format!("@{}", file.display()),
    ];
    let mut expanded = None;
    run_for(&compact, &env, |args| {
        assert_eq!(args.len(), 3, "{args:?}");
        let path = args[2].strip_prefix('@').unwrap();
        assert_ne!(Path::new(path), file);
        let lines: Vec<String> = std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        compile_into(dir.path(), &lines);
        expanded = Some(lines);
        Ok(0)
    })
    .unwrap();
    let expanded = expanded.unwrap();
    assert!(
        expanded
            .iter()
            .any(|arg| arg.starts_with("metadata=") && arg != "metadata=aaaaaaaaaaaaaaaa"),
        "{expanded:?}"
    );
    assert!(
        dir.path()
            .join("deps/libapp-aaaaaaaaaaaaaaaa.rmeta")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn a_unit_left_under_cargos_id_drops_its_old_sidecar() {
    let dir = tempfile::tempdir().unwrap();
    let (argv, env) = stand_in_chain(dir.path(), &[]);
    let sidecar = dir.path().join("deps/libapp-aaaaaaaaaaaaaaaa.kache-unit");
    std::fs::write(&sidecar, b"1111222233334444").unwrap();
    let mut pipelinable = argv.clone();
    let at = pipelinable
        .iter()
        .position(|arg| arg == "--emit=dep-info,metadata")
        .unwrap();
    pipelinable[at] = "--emit=dep-info,metadata,link".into();
    let mut seen = None;
    run_for(&pipelinable, &env, |args| {
        seen = Some(args.to_vec());
        Ok(0)
    })
    .unwrap();
    assert_eq!(seen.unwrap(), pipelinable);
    assert!(!sidecar.exists());
}

#[cfg(unix)]
#[test]
fn other_compilers_pass_through_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let (argv, env) = stand_in_chain(dir.path(), &[]);
    let plain = argv[1..].to_vec();
    let mut seen = None;
    run_for(&plain, &env, |args| {
        seen = Some(args.to_vec());
        Ok(0)
    })
    .unwrap();
    assert_eq!(seen.unwrap(), plain);
}

#[cfg(unix)]
#[test]
fn a_unit_whose_cargo_id_has_another_shape_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    let (mut argv, env) = stand_in_chain(dir.path(), &[]);
    let at = argv
        .iter()
        .position(|arg| arg == "extra-filename=-aaaaaaaaaaaaaaaa")
        .unwrap();
    argv[at] = "extra-filename=-unstable".into();
    let mut seen = None;
    run_for(&argv, &env, |args| {
        seen = Some(args.to_vec());
        Ok(0)
    })
    .unwrap();
    assert_eq!(seen.unwrap(), argv);
}

#[cfg(unix)]
#[test]
fn a_unit_whose_sidecar_cannot_be_written_compiles_under_cargos_id() {
    let dir = tempfile::tempdir().unwrap();
    let (argv, env) = stand_in_chain(dir.path(), &[]);
    std::fs::remove_dir(dir.path().join("deps")).unwrap();
    let mut seen = None;
    run_for(&argv, &env, |args| {
        seen = Some(args.to_vec());
        Ok(0)
    })
    .unwrap();
    assert_eq!(seen.unwrap(), argv);
}

#[cfg(unix)]
#[test]
fn an_output_that_cannot_take_cargos_name_fails_the_unit() {
    let dir = tempfile::tempdir().unwrap();
    let (argv, env) = stand_in_chain(dir.path(), &[]);
    let blocked = dir.path().join("deps/libapp-aaaaaaaaaaaaaaaa.rmeta");
    std::fs::create_dir(&blocked).unwrap();
    let exit = run_for(&argv, &env, |args| {
        compile_into(dir.path(), args);
        Ok(0)
    })
    .unwrap();
    assert_eq!(exit, 1);
}

#[cfg(unix)]
#[test]
fn a_copied_output_keeps_its_execute_bits() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    for (mode, executable) in [(0o755, true), (0o644, false)] {
        let path = dir.path().join(format!("file-{mode:o}"));
        std::fs::write(&path, b"x").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(is_executable(&path), executable, "{mode:o}");
    }
    assert!(!is_executable(&dir.path().join("missing")));
}
