//! The packages a build names on its Cargo command line, for
//! [`super::NewTarget::named`].
//!
//! Cargo's target-info probe does not say what the build is for. On Linux
//! the command line of the Cargo that sent it can be read
//! ([`super::parent_cargo_args`]), and a build that names its packages with
//! `-p` needs their units and what those units use, nothing else: a new
//! checkout's first `cargo xtask` (an alias of `run --package xtask`) used
//! 490 of the 4,805-6,314 units its donors held. Anything this cannot read
//! for certain, the whole workspace, `--exclude`, `--manifest-path`, a
//! pattern or an alias it cannot expand, names nothing, and the seeding
//! copies every unit as before.
//!
//! `cargo nextest run` probes first from the `cargo metadata` it runs, whose
//! command line names nothing: there the packages are read from
//! cargo-nextest's, the process that started that Cargo
//! ([`nextest_packages`]). A new checkout's first `cargo nextest run -p`
//! of a small library, `--no-run`, was seeded with all 5,678 units of its
//! donor in 11.5 s.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Cargo's subcommands that build the packages they select with `-p`.
const BUILDS: &[&str] = &[
    "b", "bench", "build", "c", "check", "clippy", "d", "doc", "fix", "r", "run", "rustc",
    "rustdoc", "t", "test",
];

/// Cargo's subcommands that are not aliases and build nothing seeding knows
/// of (an alias of one of these names is ignored by Cargo too).
const OTHERS: &[&str] = &[
    "add",
    "clean",
    "config",
    "fetch",
    "generate-lockfile",
    "help",
    "info",
    "init",
    "install",
    "locate-project",
    "login",
    "logout",
    "metadata",
    "new",
    "owner",
    "package",
    "pkgid",
    "publish",
    "read-manifest",
    "remove",
    "report",
    "search",
    "tree",
    "uninstall",
    "update",
    "vendor",
    "verify-project",
    "version",
    "yank",
];

/// Options before the subcommand that take the next argument as their value.
const GLOBAL_WITH_VALUE: &[&str] = &["--color", "--config", "--explain", "-C", "-Z"];

/// How many aliases deep an expansion may go: Cargo expands an alias of an
/// alias too, and refuses a loop.
const ALIAS_DEPTH: usize = 8;

/// The packages `args`, a Cargo command line (the program first), names
/// with `-p`/`--package` for a subcommand that builds them, its aliases
/// expanded from Cargo's configuration as seen from `cwd`, with `alias_env`
/// reading `CARGO_ALIAS_<NAME>`. `None` when it names none or anything this
/// does not read for certain ([`self`]).
pub(super) fn named_packages(
    args: &[String],
    cwd: &Path,
    cargo_home: Option<&Path>,
    alias_env: &dyn Fn(&str) -> Option<String>,
) -> Option<BTreeSet<String>> {
    let mut args: Vec<String> = args.iter().skip(1).cloned().collect();
    let mut cwd = cwd.to_path_buf();
    for _ in 0..=ALIAS_DEPTH {
        let at = subcommand_at(&args, &mut cwd)?;
        let subcommand = args[at].clone();
        if BUILDS.contains(&subcommand.as_str()) {
            return selected(&args[at + 1..]);
        }
        if OTHERS.contains(&subcommand.as_str()) {
            return None;
        }
        let expansion = alias(&subcommand, &cwd, cargo_home, alias_env)?;
        if expansion.is_empty() {
            return None;
        }
        args.splice(at..=at, expansion);
    }
    None
}

/// Where the subcommand is in `args`, a Cargo command line without its
/// program: past `+toolchain` and the options before it. Follows `-C` in
/// `cwd`.
fn subcommand_at(args: &[String], cwd: &mut PathBuf) -> Option<usize> {
    let mut at = 0;
    while let Some(arg) = args.get(at) {
        if at == 0 && arg.starts_with('+') {
            at += 1;
        } else if arg == "-C" {
            *cwd = cwd.join(args.get(at + 1)?);
            at += 2;
        } else if GLOBAL_WITH_VALUE.contains(&arg.as_str()) {
            at += 2;
        } else if arg.starts_with('-') {
            at += 1;
        } else {
            return Some(at);
        }
    }
    None
}

/// Whether `args`, a Cargo command line (the program first), runs `cargo
/// metadata`.
pub(super) fn runs_metadata(args: &[String]) -> bool {
    let args = args.get(1..).unwrap_or_default();
    subcommand_at(args, &mut PathBuf::new()).is_some_and(|at| args[at] == "metadata")
}

/// The packages cargo-nextest's command line `args` (`cargo-nextest nextest
/// run ...`, the program first) names for a subcommand that builds its
/// tests, as [`named_packages`] reads a build's. `None` for anything else.
pub(super) fn nextest_packages(args: &[String]) -> Option<BTreeSet<String>> {
    let at = args.iter().position(|arg| arg == "nextest")?;
    match args.get(at + 1)?.as_str() {
        "run" | "r" | "list" | "archive" => selected(&args[at + 2..]),
        _ => None,
    }
}

/// The packages a build subcommand's arguments select by name.
fn selected(args: &[String]) -> Option<BTreeSet<String>> {
    let mut packages = BTreeSet::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let spec = match arg.as_str() {
            "--" => break,
            "--workspace" | "--all" | "--exclude" | "--manifest-path" => return None,
            "-p" | "--package" => args.next()?.as_str(),
            _ if arg.starts_with("--exclude=") || arg.starts_with("--manifest-path=") => {
                return None;
            }
            _ if arg.starts_with("--package=") => &arg["--package=".len()..],
            _ if arg.starts_with("-p") && !arg.starts_with("--") => &arg[2..],
            _ => continue,
        };
        packages.insert(spec_name(spec)?);
    }
    (!packages.is_empty()).then_some(packages)
}

/// The package name of a package spec: `name`, `name@version`,
/// `name:version` or `<url>#name@version`. `None` for a pattern and for a
/// spec that names the package by its source alone (`<url>#version`).
fn spec_name(spec: &str) -> Option<String> {
    if spec.contains(['*', '?', '[']) {
        return None;
    }
    let spec = spec.rsplit_once('#').map_or(spec, |(_, fragment)| fragment);
    let name = spec.split(['@', ':']).next()?;
    let valid = name
        .chars()
        .next()
        .is_some_and(|first| first.is_alphabetic() || first == '_')
        && name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '-' || c == '_');
    valid.then(|| name.to_owned())
}

/// The arguments the alias `name` stands for: `CARGO_ALIAS_<NAME>`, else
/// `alias.<name>` in the nearest Cargo configuration file up from `cwd`
/// that has it, else in `cargo_home`'s. A string is split on whitespace,
/// as Cargo splits it.
fn alias(
    name: &str,
    cwd: &Path,
    cargo_home: Option<&Path>,
    alias_env: &dyn Fn(&str) -> Option<String>,
) -> Option<Vec<String>> {
    let variable = format!("CARGO_ALIAS_{}", name.to_uppercase().replace('-', "_"));
    if let Some(value) = alias_env(&variable) {
        return Some(value.split_whitespace().map(str::to_owned).collect());
    }
    let files = cwd
        .ancestors()
        .map(|dir| dir.join(".cargo"))
        .chain(cargo_home.map(Path::to_path_buf))
        .flat_map(|dir| [dir.join("config.toml"), dir.join("config")]);
    files.into_iter().find_map(|file| alias_in(&file, name))
}

/// `alias.<name>` in the Cargo configuration file `file`.
fn alias_in(file: &PathBuf, name: &str) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(file).ok()?;
    let config: toml::Value = toml::from_str(&text).ok()?;
    match config.get("alias")?.get(name)? {
        toml::Value::String(value) => Some(value.split_whitespace().map(str::to_owned).collect()),
        toml::Value::Array(values) => values
            .iter()
            .map(|value| value.as_str().map(str::to_owned))
            .collect(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn named(line: &str, cwd: &Path) -> Option<Vec<String>> {
        let args: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
        named_packages(&args, cwd, None, &|_| None).map(|set| set.into_iter().collect())
    }

    #[test]
    fn a_build_names_its_packages() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        assert_eq!(named("cargo build -p a", cwd), Some(vec!["a".into()]));
        assert_eq!(
            named(
                "cargo +1.100.0 --locked -v clippy -p a --package b --all-targets",
                cwd
            ),
            Some(vec!["a".into(), "b".into()])
        );
        assert_eq!(
            named(
                "cargo --color always test --package=a@1.2.3 -pb:0.1 -- -p c",
                cwd
            ),
            Some(vec!["a".into(), "b".into()])
        );
        assert_eq!(
            named(
                "cargo check -p registry+https://example.org/index#serde@1.0.0",
                cwd
            ),
            Some(vec!["serde".into()])
        );
    }

    #[test]
    fn whatever_it_cannot_read_for_certain_names_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        for line in [
            "cargo build",
            "cargo build --workspace -p a",
            "cargo build -p a --all",
            "cargo build -p a --exclude b",
            "cargo build -p a --manifest-path x/Cargo.toml",
            "cargo build -p 'a*'",
            "cargo build -p https://example.org/a#1.0.0",
            "cargo build -p",
            "cargo tree -p a",
            "cargo unknown-alias -p a",
            "cargo",
        ] {
            assert_eq!(named(line, cwd), None, "{line}");
        }
    }

    #[test]
    fn an_alias_is_expanded_from_the_nearest_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("w");
        let member = workspace.join("crates").join("m");
        std::fs::create_dir_all(workspace.join(".cargo")).unwrap();
        std::fs::create_dir_all(member.join(".cargo")).unwrap();
        std::fs::write(
            workspace.join(".cargo").join("config.toml"),
            "[alias]\nxtask = \"run --quiet --package xtask --\"\nboth = [\"build\", \"-p\", \"a\", \"-p\", \"b\"]\nloop = \"loop\"\nchain = \"xtask\"\n",
        )
        .unwrap();
        std::fs::write(
            member.join(".cargo").join("config.toml"),
            "[alias]\nxtask = \"check -p near\"\n",
        )
        .unwrap();
        assert_eq!(
            named("cargo xtask kache --check -p not-cargos", &workspace),
            Some(vec!["xtask".into()])
        );
        assert_eq!(named("cargo chain", &workspace), Some(vec!["xtask".into()]));
        assert_eq!(
            named("cargo both", &workspace),
            Some(vec!["a".into(), "b".into()])
        );
        assert_eq!(named("cargo xtask", &member), Some(vec!["near".into()]));
        assert_eq!(named("cargo loop", &workspace), None);
        let args: Vec<String> = ["cargo", "xtask"].map(str::to_owned).to_vec();
        let from_env =
            |name: &str| (name == "CARGO_ALIAS_XTASK").then(|| "build -p env".to_owned());
        assert_eq!(
            named_packages(&args, &workspace, None, &from_env),
            Some(BTreeSet::from(["env".to_owned()]))
        );
    }

    #[test]
    fn a_nextest_run_names_its_packages_from_cargo_nextests_command_line() {
        let line =
            |line: &str| -> Vec<String> { line.split_whitespace().map(str::to_owned).collect() };
        let nextest = |text: &str| {
            nextest_packages(&line(text)).map(|set| set.into_iter().collect::<Vec<_>>())
        };
        assert_eq!(
            nextest("/home/u/.cargo/bin/cargo-nextest nextest run -p a --lib -E test(x)"),
            Some(vec!["a".into()])
        );
        assert_eq!(
            nextest("cargo-nextest nextest r --package=b -p c --no-run"),
            Some(vec!["b".into(), "c".into()])
        );
        assert_eq!(
            nextest("cargo-nextest nextest list -p a"),
            Some(vec!["a".into()])
        );
        assert_eq!(nextest("cargo-nextest nextest run --workspace"), None);
        assert_eq!(nextest("cargo-nextest nextest run"), None);
        assert_eq!(
            nextest("cargo-nextest nextest show-config test-groups -p a"),
            None
        );
        assert_eq!(nextest("cargo test -p a"), None);
        assert!(runs_metadata(&line("cargo metadata --format-version 1")));
        assert!(runs_metadata(&line("/x/cargo +1.100.0 --locked metadata")));
        assert!(!runs_metadata(&line("cargo build -p metadata")));
        assert!(!runs_metadata(&line("cargo")));
    }

    #[test]
    fn the_cargo_homes_configuration_comes_last() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let cwd = dir.path().join("w");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(
            home.join("config.toml"),
            "[alias]\nx = \"build -p from-home\"\n",
        )
        .unwrap();
        let args: Vec<String> = ["cargo", "x"].map(str::to_owned).to_vec();
        assert_eq!(
            named_packages(&args, &cwd, Some(&home), &|_| None),
            Some(BTreeSet::from(["from-home".to_owned()]))
        );
    }
}
