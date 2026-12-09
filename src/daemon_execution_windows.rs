//! The daemon owns the pipeline; its frontend owns native Windows launches.

use super::execution_policy::unfinished_reply;
use super::*;
use crate::invocation::{
    InvocationContext, InvocationEnv,
    io::InvocationIo,
    process::Cancellation,
    windows_broker::{Broker, Call},
};
use kache_ipc::windows_handles::PeerProcess;
use kache_protocol::execution::{
    EXECUTION_VERSION, ExecutionChannels, ExecutionCommand, ExecutionEntry, ExecutionReply,
    ExecutionRequest, NativeString, windows::Reply,
};
use std::ffi::OsString;
use tokio::io::AsyncReadExt;

const PREPARE_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn probe(
    stream: &TokioStream,
    client_pid: u32,
    version: &str,
    client_trust: bool,
    daemon: &Daemon,
) -> kache_protocol::execution::ExecutionStatus {
    let problem = if version != daemon.version {
        Some("client and daemon releases differ".to_owned())
    } else {
        match PeerProcess::for_connection(stream, client_pid).and_then(|peer| {
            peer.delegation_problem(client_trust && daemon.config.trust_daemon_execution)
        }) {
            Ok(problem) => problem.map(str::to_owned),
            Err(error) => Some(format!(
                "cannot verify Windows process security context: {error}"
            )),
        }
    };
    kache_protocol::execution::ExecutionStatus {
        protocol_version: EXECUTION_VERSION,
        eligible: problem.is_none(),
        client_trust_enabled: client_trust,
        daemon_trust_enabled: daemon.config.trust_daemon_execution,
        detail: problem.map_or_else(
            || "client process and restore broker".to_owned(),
            |reason| format!("local engine: {reason}"),
        ),
    }
}

struct Prepared {
    entry: ExecutionEntry,
    args: Vec<String>,
    env: InvocationEnv,
    executable: PathBuf,
    started_at: Instant,
}

impl Prepared {
    fn decode(request: ExecutionRequest, version: &str) -> Result<Self> {
        anyhow::ensure!(
            request.version == EXECUTION_VERSION && request.client_version == version,
            "compiler client and daemon execution versions differ"
        );
        anyhow::ensure!(
            request.creation_mask.is_none(),
            "compiler creation policy belongs to another platform"
        );
        anyhow::ensure!(
            matches!(
                request.channels,
                ExecutionChannels::Windows {
                    process_broker: true,
                    ..
                }
            ),
            "Windows compiler requires frontend-owned native process creation"
        );
        let vars = request
            .env
            .iter()
            .map(|(key, value)| Ok((key.decode()?, value.decode()?)))
            .collect::<Result<Vec<(OsString, OsString)>>>()?;
        anyhow::ensure!(
            vars.iter().all(|(key, _)| {
                use std::os::windows::ffi::OsStrExt;
                let key = key.encode_wide().collect::<Vec<_>>();
                !key.is_empty()
                    && (key[0] != u16::from(b'=') || key.len() > 1)
                    && !key[1..].contains(&u16::from(b'='))
            }),
            "invalid compiler environment key"
        );
        let env = InvocationEnv::from_parts(
            vars,
            Some(PathBuf::from(request.cwd.decode()?)),
            request
                .home
                .as_ref()
                .map(NativeString::decode)
                .transpose()?
                .map(PathBuf::from),
            PathBuf::from(request.temp.decode()?),
        )
        .with_cache_dir(
            request
                .cache
                .as_ref()
                .map(NativeString::decode)
                .transpose()?
                .map(PathBuf::from),
        );
        env.validate()?;
        anyhow::ensure!(
            env.cwd().is_some_and(Path::is_dir)
                && env.home_dir().is_none_or(Path::is_absolute)
                && env.cache_dir().is_none_or(Path::is_absolute),
            "compiler directories are unavailable"
        );
        let executable = PathBuf::from(request.executable.decode()?);
        anyhow::ensure!(
            executable.is_absolute(),
            "compiler frontend path must be absolute"
        );
        let args = request
            .argv
            .iter()
            .map(|arg| {
                arg.decode()?
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("compiler arguments require local execution"))
            })
            .collect::<Result<Vec<_>>>()?;
        anyhow::ensure!(!args.is_empty(), "compiler argv is empty");
        anyhow::ensure!(
            request.entry != ExecutionEntry::Original
                || crate::original_compiler_request(&args, &env),
            "original entry is not a compiler invocation"
        );
        let started_at = Instant::now()
            .checked_sub(Duration::from_micros(request.startup_micros))
            .context("invalid compiler startup duration")?;
        Ok(Self {
            entry: request.entry,
            args,
            env,
            executable,
            started_at,
        })
    }
}

/// Counts a handed-over compile in [`Daemon::compiles_in_flight`] while held.
struct InFlight(Arc<std::sync::atomic::AtomicUsize>);

impl InFlight {
    fn begin(count: &Arc<std::sync::atomic::AtomicUsize>) -> Self {
        count.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self(Arc::clone(count))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

struct CancelOnDrop(Cancellation);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn write_reply(stream: &TokioStream, reply: &ExecutionReply) -> Result<()> {
    let mut frame = serde_json::to_vec(reply)?;
    frame.push(b'\n');
    let mut writer = stream;
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

/// Give a compile the frontend may already have committed back before it
/// started, so the frontend compiles it locally (upstream #2121).
async fn hand_back(stream: &TokioStream, reason: &str) -> Result<()> {
    tokio::time::timeout(
        PREPARE_TIMEOUT,
        write_reply(
            stream,
            &ExecutionReply::Fallback {
                reason: reason.into(),
            },
        ),
    )
    .await?
}

async fn decline(stream: &TokioStream, reason: impl ToString) -> Result<()> {
    tokio::time::timeout(
        PREPARE_TIMEOUT,
        write_reply(
            stream,
            &ExecutionReply::Declined {
                reason: reason.to_string(),
            },
        ),
    )
    .await?
}

pub(super) async fn handle(
    connection: &Arc<TokioStream>,
    reader: &mut BufReader<&TokioStream>,
    request: ExecutionRequest,
    daemon: &Arc<Daemon>,
    lifecycle: &Arc<Lifecycle>,
) -> Result<()> {
    let stream: &TokioStream = connection;
    let trusted_pipeline = request
        .channels
        .trusted_pipeline(daemon.config.trust_daemon_execution);
    let peer = match PeerProcess::for_connection(stream, request.client_pid) {
        Ok(peer) if peer.permits_delegation(trusted_pipeline).unwrap_or(false) => Arc::new(peer),
        _ => return decline(stream, "compiler security context requires local execution").await,
    };
    let prepared = match Prepared::decode(request, &daemon.version) {
        Ok(prepared) => prepared,
        Err(error) => return decline(stream, error).await,
    };
    let permit = match daemon.execution_workers.clone().try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => return decline(stream, "compiler workers are busy").await,
    };
    tokio::time::timeout(PREPARE_TIMEOUT, async {
        write_reply(
            stream,
            &ExecutionReply::Ready {
                version: EXECUTION_VERSION,
                descriptors: None,
            },
        )
        .await?;
        write_reply(stream, &ExecutionReply::Prepared).await
    })
    .await??;
    let mut frame = Vec::new();
    let commit = tokio::select! {
        // The frontend may already have written Commit: closing silently
        // would leave it to find a lost compile. Nothing has run: hand it back.
        _ = lifecycle.draining() => return hand_back(stream, "daemon is shutting down").await,
        line = tokio::time::timeout(PREPARE_TIMEOUT, read_bounded_line(reader, &mut frame)) => line??,
    }.context("compiler frontend disconnected before Commit")?;
    anyhow::ensure!(
        serde_json::from_str::<ExecutionCommand>(&commit)? == ExecutionCommand::Commit,
        "compiler frontend did not commit"
    );
    peer.verify_connection(stream)?;
    anyhow::ensure!(
        peer.permits_delegation(trusted_pipeline)?,
        "compiler security context changed before Commit"
    );
    tokio::time::timeout(
        PREPARE_TIMEOUT,
        write_reply(stream, &ExecutionReply::Accepted),
    )
    .await??;
    // Read before the broker takes the peer: the pipeline runs at its priority.
    let client_class = peer.priority_class().ok();
    let cancellation = Cancellation::default();
    let _cancel = CancelOnDrop(cancellation.clone());
    let (send, mut calls) = tokio::sync::mpsc::channel(8);
    // At most 64 frontend-owned children can be pending. Their final drops
    // can happen on this async task, so cleanup has a nonblocking channel.
    let (finish, mut finished) = tokio::sync::mpsc::unbounded_channel();
    // The pinned handle cannot name another process, whatever its PID.
    let priority = crate::scheduler::Priority::of_windows_class(client_class.unwrap_or(0));
    let broker = Arc::new(Broker::new(send, finish, peer, prepared.env.clone()));
    let context = InvocationContext {
        daemon: Some(Arc::clone(daemon)),
        env: prepared.env,
        started_at: prepared.started_at,
        shim_stem: prepared
            .executable
            .file_stem()
            .context("missing compiler frontend name")?
            .to_string_lossy()
            .into_owned(),
        io: InvocationIo::from_broker(broker),
        cancellation: Some(cancellation.clone()),
        priority: Some(priority),
    };
    let activity = daemon.request_clock.begin_activity();
    // From Accepted until the worker returns: shutdown waits for it, and its
    // client's connection stays open as long as the worker runs, even when a
    // drain past its bound cancels this task. A client that sees the
    // connection close after Commit therefore knows nothing of this compile
    // is still running here, and may run it again itself.
    let in_flight = InFlight::begin(&daemon.compiles_in_flight);
    let held_open = Arc::clone(connection);
    let mut worker = tokio::task::spawn_blocking(move || {
        let _in_flight = in_flight;
        let _held_open = held_open;
        let _activity = activity;
        let _permit = permit;
        let _priority = client_class.map(crate::platform::run_at_client_priority);
        // Read once the compile returned, and dropped with the worker.
        let io = context.io.clone();
        let result = match prepared.entry {
            ExecutionEntry::Compiler => crate::run_compiler_invocation(&prepared.args, context),
            ExecutionEntry::Original => crate::run_original_compiler_invocation(
                &prepared.args,
                context,
                &prepared.executable,
            ),
        };
        (result, io.output_written())
    });
    let mut unexpected = [0u8; 1];
    // A drain lets an accepted compile finish, as on Unix (not upstream
    // #2121's cancel and hand back).
    let result = loop {
        let call = tokio::select! {
            biased;
            disconnected = reader.read(&mut unexpected) => {
                let _ = disconnected;
                drop(calls);
                drop(finished);
                cancellation.cancel();
                let _ = worker.await;
                return Ok(());
            }
            // Reap completed owners before admitting another native spawn.
            Some(id) = finished.recv() => Call {
                command: kache_protocol::execution::windows::Command::Finish { id },
                result: None,
            },
            Some(call) = calls.recv() => call,
            result = &mut worker => break result,
        };
        if let Err(error) = service_call(stream, reader, call).await {
            drop(calls);
            drop(finished);
            cancellation.cancel();
            let _ = worker.await;
            return Err(error);
        }
    };
    // A pipeline error before any output is a cache failure, not a build
    // failure: the worker has returned and the frontend compiles locally
    // (upstream #2121).
    let reply = match result {
        Ok((Ok(exit_code), _)) => ExecutionReply::Complete { exit_code },
        Ok((Err(error), written)) => unfinished_reply(written, format!("{error:#}")),
        Err(error) => ExecutionReply::Failed {
            message: format!("compiler worker failed: {error}"),
        },
    };
    write_reply(stream, &reply).await
}

async fn service_call(
    stream: &TokioStream,
    reader: &mut BufReader<&TokioStream>,
    call: Call,
) -> Result<()> {
    write_reply(
        stream,
        &ExecutionReply::WindowsControl {
            command: call.command,
        },
    )
    .await?;
    let mut frame = Vec::new();
    let line = read_bounded_line(reader, &mut frame)
        .await?
        .context("compiler frontend disconnected during a native operation")?;
    let reply = serde_json::from_str::<Reply>(&line)?;
    if let Some(sender) = call.result {
        let _ = sender.send(Ok(reply));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparation_preserves_windows_hidden_environment_entries() {
        let root = tempfile::tempdir().unwrap();
        let native = |value: &std::ffi::OsStr| NativeString::capture(value);
        let request = ExecutionRequest {
            version: EXECUTION_VERSION,
            entry: ExecutionEntry::Compiler,
            client_version: crate::VERSION.into(),
            client_pid: std::process::id(),
            creation_mask: None,
            argv: vec![native("rustc".as_ref())],
            env: vec![
                (native("X".as_ref()), native("".as_ref())),
                (native("UNICODE_🦀".as_ref()), native("value".as_ref())),
                (native("=C:".as_ref()), native(r"C:\work".as_ref())),
                (native("=::".as_ref()), native(r"::\".as_ref())),
                (native("=ExitCode".as_ref()), native("00000000".as_ref())),
            ],
            cwd: native(root.path().as_os_str()),
            home: None,
            temp: native(root.path().as_os_str()),
            cache: None,
            executable: native(std::env::current_exe().unwrap().as_os_str()),
            startup_micros: 0,
            channels: ExecutionChannels::Windows {
                stdin: 0,
                stdout: 0,
                stderr: 0,
                process_broker: true,
                trusted_pipeline: false,
            },
        };
        let prepared = Prepared::decode(request.clone(), crate::VERSION).unwrap();
        for (key, value) in request.env {
            assert_eq!(
                prepared
                    .env
                    .var_os(&key.decode().unwrap().to_string_lossy()),
                Some(value.decode().unwrap())
            );
        }
    }

    #[test]
    fn preparation_rejects_malformed_windows_environment_keys() {
        let root = tempfile::tempdir().unwrap();
        let native = |value: &std::ffi::OsStr| NativeString::capture(value);
        let request = ExecutionRequest {
            version: EXECUTION_VERSION,
            entry: ExecutionEntry::Compiler,
            client_version: crate::VERSION.into(),
            client_pid: std::process::id(),
            creation_mask: None,
            argv: vec![native("rustc".as_ref())],
            env: vec![],
            cwd: native(root.path().as_os_str()),
            home: None,
            temp: native(root.path().as_os_str()),
            cache: None,
            executable: native(std::env::current_exe().unwrap().as_os_str()),
            startup_micros: 0,
            channels: ExecutionChannels::Windows {
                stdin: 0,
                stdout: 0,
                stderr: 0,
                process_broker: true,
                trusted_pipeline: false,
            },
        };
        for key in ["", "=", "A=B", "=A=B"] {
            let mut request = request.clone();
            request
                .env
                .push((native(key.as_ref()), native("value".as_ref())));
            assert!(Prepared::decode(request, crate::VERSION).is_err(), "{key}");
        }
    }
}
