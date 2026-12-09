use super::Check;
use crate::invocation::process::CommandExt;
use anyhow::{Context, Result, bail, ensure};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub(super) fn check() -> Check {
    let result = probe();
    let pass = result.is_ok();
    Check {
        label: "Cache probe",
        pass,
        detail: match result {
            Ok(()) => "Rust compile, store and restore produced a local hit with identical bytes (isolated temporary cache; no remote access)".into(),
            Err(error) => format!("{error:#}"),
        },
        fix: (!pass).then(|| "check the Rust toolchain on PATH and the failure above; this probe uses an isolated configuration, so inspect the other checks for problems with the configured store".into()),
    }
}

fn probe() -> Result<()> {
    let fixture = tempfile::Builder::new().prefix("kache-doctor-").tempdir()?;
    // The canonical spelling, as the compiler's working directory reads: a
    // source named through a symlinked temp dir (`/tmp` on macOS) would keep
    // its raw path, and kache does not store an output that names its
    // checkout.
    let root = &fixture.path().canonicalize()?;
    let config = root.join("config.toml");
    let result = probe_in(root, &config);
    // The first compilation starts a daemon in the fixture's cache. Stop it
    // before the fixture goes: shutting down, it writes the cache folder
    // (index, bind locks, store) back into the removed fixture.
    stop_daemon(root, &config);
    result
}

/// `kache daemon stop` for the probe's configuration, within a deadline;
/// nothing to do when no daemon holds the probe's run lock. The probe's
/// store is its own runtime dir, so its daemon binds where
/// `default_daemon_socket` says (`ipc/d.sock` since #2041).
fn stop_daemon(root: &Path, config: &Path) {
    let cache = root.join("cache");
    let run_lock =
        crate::config::default_daemon_socket(&cache, &cache, None).with_extension("run.lock");
    let held = fs::OpenOptions::new()
        .write(true)
        .open(&run_lock)
        .is_ok_and(|file| match file.try_lock() {
            Ok(()) => {
                let _ = file.unlock();
                false
            }
            Err(_) => true,
        });
    if !held {
        return;
    }
    let Some(exe) = crate::platform::frontend_executable().ok() else {
        return;
    };
    let mut command = crate::platform::self_command(&exe, "daemon");
    command
        .arg("stop")
        .current_dir(root)
        .env("KACHE_CONFIG", config)
        .env("KACHE_HOST_CONFIG", "")
        .env("KACHE_LOG", "off")
        .env_remove("KACHE_LOG_FILE")
        .env_remove("KACHE_ACTIVE")
        .env_remove("KACHE_SOCKET_PATH");
    let _ = run(&mut command, &root.join("daemon-stop.log"), Duration::from_secs(10));
}

fn probe_in(root: &Path, config: &Path) -> Result<()> {
    let cache = root.join("cache");
    let output = root.join("target/debug/deps");
    fs::create_dir_all(&output)?;
    fs::write(
        config,
        toml::to_string(&serde_json::json!({"cache": {
            "ignore_env": true,
            "local_only": true,
            "local_store": cache.to_str().context("temporary cache path is not UTF-8")?,
            "runtime_dir": cache.to_str().context("temporary runtime path is not UTF-8")?,
            "min_store_compile_ms": 0,
            "auto_recover_min_free_bytes": 0,
        }}))?,
    )?;
    let source = root.join("lib.rs");
    fs::write(&source, "pub fn answer() -> u32 { 42 }\n")?;
    let exe = crate::platform::frontend_executable().context("locating the running frontend")?;
    let mut command = crate::platform::self_command(&exe, "rustc");
    command
        .args([
            "--crate-name",
            "kache_doctor_probe",
            "--crate-type",
            "rlib",
            "--edition=2021",
            "--emit=link,dep-info",
            "--out-dir",
        ])
        .arg(&output)
        .arg(&source)
        .current_dir(root)
        .env("KACHE_CONFIG", config)
        .env("KACHE_HOST_CONFIG", "")
        .env("KACHE_LOG", "off")
        .env("KACHE_LOG_FILE_PATH", root.join("probe.log"))
        .env("TMPDIR", root)
        .env("TMP", root)
        .env("TEMP", root)
        .env_remove("KACHE_LOG_FILE")
        .env_remove("KACHE_ACTIVE")
        .env_remove("RUSTC_WRAPPER")
        .env_remove("CARGO_BUILD_RUSTC_WRAPPER")
        .env_remove("OUT_DIR")
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env("CARGO_PRIMARY_PACKAGE", "1")
        .env("CARGO_PKG_NAME", "kache_doctor_probe")
        .env("CARGO_MANIFEST_DIR", root);
    let log = root.join("compiler.log");
    run(&mut command, &log, Duration::from_secs(30)).context("first Rust compilation")?;
    let events = crate::events::read_events(&cache.join("events.jsonl"))?;
    let first = events
        .last()
        .context("first compilation recorded no cache event")?;
    ensure!(
        matches!(
            first.result,
            crate::events::EventResult::Miss | crate::events::EventResult::Dup
        ),
        "first compilation was not stored: {}",
        crate::report::uncached_compile_words(first)
    );
    ensure!(
        first.store_error.is_empty(),
        "first compilation could not be stored: {}",
        first.store_error
    );
    let expected = fs::read(output.join("libkache_doctor_probe.rlib"))?;
    fs::remove_dir_all(&output)?;
    fs::create_dir_all(&output)?;
    run(&mut command, &log, Duration::from_secs(30)).context("second Rust compilation")?;
    let events = crate::events::read_events(&cache.join("events.jsonl"))?;
    let second = events
        .last()
        .context("second compilation recorded no cache event")?;
    ensure!(
        second.result == crate::events::EventResult::LocalHit,
        "second compilation was {}, expected a local hit",
        second.result
    );
    ensure!(
        second.compiler_runs == 0,
        "cache hit unexpectedly ran the compiler"
    );
    ensure!(
        first.cache_key == second.cache_key,
        "the two identical compilations produced different cache keys"
    );
    ensure!(
        expected == fs::read(output.join("libkache_doctor_probe.rlib"))?,
        "restored Rust library differs from the first compilation"
    );
    Ok(())
}

/// File-backed output avoids blocked pipes; the managed child owns its process
/// tree so a deadline also stops compiler descendants.
fn run(command: &mut Command, log: &Path, timeout: Duration) -> Result<()> {
    let file = fs::File::create(log)?;
    command
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file);
    let mut child = command
        .invocation_spawn_in_group()
        .context("starting probe compiler")?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            if status.success() {
                return Ok(());
            }
            let mut output = Vec::new();
            fs::File::open(log)?.take(8192).read_to_end(&mut output)?;
            bail!(
                "compiler exited with {status}: {}",
                String::from_utf8_lossy(&output).trim()
            );
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            bail!(
                "probe compiler did not finish within {} ms",
                timeout.as_millis()
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::OpenOptionsExt;
    use std::sync::mpsc;

    /// Bounds waits for what happens by itself; only a broken `run` reaches
    /// it. The stalled descendant sleeps twice as long, so a `run` that
    /// waited for it, or left it running, cannot pass by its own exit.
    const HANG_GUARD: Duration = Duration::from_secs(120);

    /// `run` on a thread of its own, so that a `run` that never returns
    /// fails the test instead of hanging it: `None` at the guard.
    fn run_within_guard(
        mut command: Command,
        log: &Path,
        timeout: Duration,
    ) -> Option<Result<()>> {
        let log = log.to_owned();
        let (sent, answer) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sent.send(run(&mut command, &log, timeout));
        });
        answer.recv_timeout(HANG_GUARD).ok()
    }

    /// Reads the descendant's pipe until no process holds it open (its
    /// end of file) and returns what it read, or an error with what it
    /// read when a holder is still alive at the guard.
    fn read_until_released(pipe: &mut fs::File) -> std::result::Result<String, String> {
        let deadline = Instant::now() + HANG_GUARD;
        let mut read = Vec::new();
        let mut buffer = [0; 256];
        loop {
            match pipe.read(&mut buffer) {
                Ok(0) => return Ok(String::from_utf8_lossy(&read).into_owned()),
                Ok(count) => read.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(String::from_utf8_lossy(&read).into_owned());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("reading the descendant's pipe: {error}"),
            }
        }
    }

    /// Stops the descendants a failing check leaves behind.
    fn kill_reported(pids: &str) {
        for pid in pids.split_whitespace() {
            let _ = Command::new("kill").args(["-KILL", pid]).status();
        }
    }

    #[test]
    fn failed_and_stalled_compilers_return_details_and_finish() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("compiler.log");
        let mut failed = Command::new("/bin/sh");
        failed.args(["-c", "echo probe-failure >&2; exit 7"]);
        // It exits by itself; the timeout only bounds a broken run.
        let error = run_within_guard(failed, &log, HANG_GUARD)
            .expect("a compiler that exits must not hold run up")
            .unwrap_err();
        assert!(error.to_string().contains("probe-failure"));
        assert!(error.to_string().contains('7'));

        // The descendant writes its pid into a pipe it keeps open and then
        // sleeps past the guard: it never finishes by itself, so the check
        // does not depend on when the deadline's kill lands. The pipe's end
        // of file says every process holding it has exited.
        let fifo = dir.path().join("descendant");
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let mut pipe = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        let script = format!(
            "sh -c 'exec 3>\"$1\"; echo $$ >&3; exec sleep {} 3>&3' descendant \"$1\" & wait",
            2 * HANG_GUARD.as_secs()
        );
        let started = Instant::now();
        let mut timeout = Duration::from_millis(30);
        loop {
            let mut stalled = Command::new("/bin/sh");
            stalled.args(["-c", &script, "doctor-probe"]).arg(&fifo);
            let Some(result) = run_within_guard(stalled, &log, timeout) else {
                let mut held = String::new();
                let _ = pipe.read_to_string(&mut held);
                kill_reported(&held);
                panic!("run must return once its deadline has passed");
            };
            let error = result.unwrap_err();
            assert!(error.to_string().contains("did not finish"));
            let reported = read_until_released(&mut pipe).unwrap_or_else(|held| {
                kill_reported(&held);
                panic!(
                    "the timeout must terminate compiler descendants too (still running: {held:?})"
                )
            });
            if !reported.trim().is_empty() {
                break;
            }
            // The deadline came before the descendant started, so nothing
            // was checked: give it longer.
            assert!(
                started.elapsed() < HANG_GUARD,
                "the descendant never started before the deadline"
            );
            timeout *= 2;
        }
    }
}
