//! Synchronous compiler handoff with fallback rights ending at the first Commit write,
//! except when the daemon goes away after it (see [`Attempt::Lost`]) or hands
//! the compile back (see [`Attempt::HandedBack`]).

#[cfg(all(test, windows))]
use crate::prelude::*;
use anyhow::{Context, Result, bail, ensure};
use kache_protocol::execution::{
    EXECUTION_VERSION, ExecutionCommand, ExecutionReply, ExecutionRequest,
};
use std::io::{BufRead, Read, Write};
#[cfg(unix)]
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::time::Duration;

const PREPARE_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(not(windows))]
const MAX_REPLY_BYTES: u64 = 64 << 10;
#[cfg(windows)]
use windows::MAX_REPLY_BYTES;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
mod windows_client;
#[cfg(windows)]
use windows::Connection;
#[cfg(unix)]
mod unix;
mod workspace;
#[cfg(unix)]
use unix::Connection;
#[cfg(unix)]
mod unix_client;

/// How long every client runs its compiles locally once a daemon let one
/// request wait out [`PREPARE_TIMEOUT`] (stopped, swapping, or stuck in IO).
/// Without it each compile of a build waits the timeout again, one after the
/// other: a few seconds per unit instead of none.
const UNRESPONSIVE_BACKOFF: Duration = Duration::from_secs(30);

/// A request that failed only after waiting this long found the daemon there
/// but not answering; quicker failures (no daemon, a refused or reset
/// connection, an older daemon declining) say nothing about its health.
const UNRESPONSIVE_AFTER: Duration = Duration::from_secs(2);

/// The marker beside the daemon's endpoint that tells clients it did not
/// answer: its modification time is when that was last seen.
pub fn unresponsive_marker(socket: &Path) -> std::path::PathBuf {
    let mut name = socket.file_name().unwrap_or_default().to_owned();
    name.push(".unresponsive");
    socket.with_file_name(name)
}

/// Whether clients should leave the daemon behind `socket` alone for now: it
/// did not answer a request less than [`UNRESPONSIVE_BACKOFF`] ago.
pub fn daemon_unresponsive(socket: &Path) -> bool {
    marker_age(&unresponsive_marker(socket)).is_some_and(|age| age < UNRESPONSIVE_BACKOFF)
}

fn marker_age(marker: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(marker).ok()?.modified().ok()?;
    // A time in the future (a clock step) counts as fresh.
    Some(modified.elapsed().unwrap_or_default())
}

/// Note that the daemon did not answer (or that this client is the one that
/// tries it again once the backoff is over): the marker's time becomes now.
fn mark_unresponsive(marker: &Path) {
    let touched = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(marker)
        .and_then(|file| file.set_modified(std::time::SystemTime::now()));
    if let Err(error) = touched {
        tracing::debug!(%error, marker = %marker.display(), "could not mark the daemon unresponsive");
    }
}

/// Set on the engine a frontend starts after [`Attempt::HandedBack`], so the
/// engine compiles at once instead of asking a daemon again (upstream #2121).
pub const HANDED_BACK_ENV: &str = "KACHE_EXECUTION_HANDED_BACK";

/// How a hand-off ended when it permits local execution, or the exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attempt {
    /// The daemon ran the compiler.
    Completed(i32),
    /// A running daemon answered and declined (its compiler workers were
    /// busy): starting a daemon would only find this one.
    Declined,
    /// No daemon took the request: none listens, it did not answer, or the
    /// request could not be made. A daemon may be worth starting.
    Unavailable,
    /// The daemon took the compile (Commit was sent) and then went away
    /// without an answer: its connection closed (it was stopped, restarted
    /// or killed). Nothing of that attempt is still running: this client's
    /// own compiler children were killed and reaped before this returns,
    /// and a daemon keeps the connection open until its worker for the
    /// compile has returned, so the connection closing means the worker or
    /// the whole daemon is gone. The caller may run the compiler locally,
    /// once, instead of failing the build.
    Lost,
    /// This invocation cannot be handed to a daemon in its current process
    /// context (upstream #1867): the request could not be made, or the
    /// daemon's peer check refused it before Commit. Starting a daemon
    /// cannot help, so none is started; the caller compiles locally.
    LocalOnly,
    /// The daemon took the compile (Commit may have been sent) and gave it
    /// back ([`ExecutionReply::Fallback`], upstream #2121) before anything
    /// reached this client's output streams, once nothing it started could
    /// still act: it was stopping before it began the compile, or the
    /// compile's worker returned with a cache or daemon error. The caller
    /// compiles locally, once, and neither asks nor starts a daemon for it:
    /// that would only repeat what made the daemon give it up.
    HandedBack,
}

impl Attempt {
    /// The daemon's exit code for a completed compile.
    pub fn exit_code(self) -> Option<i32> {
        match self {
            Self::Completed(exit) => Some(exit),
            Self::Declined
            | Self::Unavailable
            | Self::Lost
            | Self::LocalOnly
            | Self::HandedBack => None,
        }
    }
}

/// The daemon's end of a committed compile closed before its answer: the
/// connection ended (EOF, reset, broken pipe), not a reply that said the
/// compile failed.
#[derive(Debug)]
struct DaemonLost(String);

impl std::fmt::Display for DaemonLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the daemon went away during the compile: {}", self.0)
    }
}

impl std::error::Error for DaemonLost {}

/// Whether a failure after Commit means the daemon went away (its
/// connection ended) rather than an answer it gave: an end of stream where
/// a reply should be, or a reset or broken connection on any read or write.
fn daemon_lost(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause.downcast_ref::<DaemonLost>().is_some()
            || cause.downcast_ref::<std::io::Error>().is_some_and(|error| {
                matches!(
                    error.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::BrokenPipe
                )
            })
    })
}

/// A running daemon's refusal of a request before Commit.
#[derive(Debug)]
struct DaemonDeclined(String);

impl std::fmt::Display for DaemonDeclined {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the daemon declined the compiler request: {}", self.0)
    }
}

impl std::error::Error for DaemonDeclined {}

/// `None` permits local execution. An error means Commit may have reached the
/// daemon and the caller must not run the compiler again.
pub fn try_execute(
    socket: &Path,
    request: &ExecutionRequest,
    #[cfg(unix)] descriptors: &[BorrowedFd<'_>],
) -> Result<Option<i32>> {
    try_execute_attempt(
        socket,
        request,
        #[cfg(unix)]
        descriptors,
    )
    .map(Attempt::exit_code)
}

/// [`try_execute`], telling a running daemon's refusal apart from no daemon.
///
/// A daemon that did not answer one client in [`PREPARE_TIMEOUT`] is skipped
/// by every client for [`UNRESPONSIVE_BACKOFF`]; then one client tries it
/// again (it renews the marker first, so the others keep going locally
/// meanwhile) and clears the marker once it answers.
pub fn try_execute_attempt(
    socket: &Path,
    request: &ExecutionRequest,
    #[cfg(unix)] descriptors: &[BorrowedFd<'_>],
) -> Result<Attempt> {
    let marker = unresponsive_marker(socket);
    let marked = match marker_age(&marker) {
        Some(age) if age < UNRESPONSIVE_BACKOFF => {
            tracing::debug!("daemon did not answer {age:?} ago; compiling locally");
            return Ok(Attempt::Unavailable);
        }
        Some(_) => {
            mark_unresponsive(&marker);
            true
        }
        None => false,
    };
    let started = std::time::Instant::now();
    let mut committed = false;
    let result = exchange(
        socket,
        request,
        #[cfg(unix)]
        descriptors,
        &mut committed,
    );
    if committed || result.is_ok() {
        if marked {
            let _ = std::fs::remove_file(&marker);
        }
    } else if started.elapsed() >= UNRESPONSIVE_AFTER {
        mark_unresponsive(&marker);
    } else if marked {
        // Not a hang: the daemon is gone or declined. Nothing to wait out.
        let _ = std::fs::remove_file(&marker);
    }
    finish_attempt(result, committed)
}

/// Whether a failure before Commit was the daemon refusing this process
/// (its peer check), which a daemon started anew would refuse too.
fn permission_denied(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
    })
}

/// What an exchange the daemon answered to its end reports.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// The daemon ran the compiler, which exited with this code.
    Exit(i32),
    /// The daemon handed the compile back ([`ExecutionReply::Fallback`]).
    Fallback(String),
}

fn finish_attempt(result: Result<Outcome>, committed: bool) -> Result<Attempt> {
    match result {
        Ok(Outcome::Exit(exit)) => Ok(Attempt::Completed(exit)),
        Ok(Outcome::Fallback(reason)) => {
            tracing::debug!(%reason, "daemon handed the compile back");
            Ok(Attempt::HandedBack)
        }
        Err(error) if !committed && error.downcast_ref::<DaemonDeclined>().is_some() => {
            tracing::debug!(%error, "daemon declined compiler execution");
            Ok(Attempt::Declined)
        }
        Err(error) if !committed && permission_denied(&error) => {
            tracing::debug!(%error, "daemon refused this process's compiler request");
            Ok(Attempt::LocalOnly)
        }
        Err(error) if !committed => {
            tracing::debug!(%error, "daemon did not prepare compiler execution");
            Ok(Attempt::Unavailable)
        }
        // `exchange` has returned, so the client-owned compiler children of
        // this attempt are killed and reaped (its broker's drop).
        Err(error) if daemon_lost(&error) => {
            tracing::warn!(%error, "daemon went away during a committed compile");
            Ok(Attempt::Lost)
        }
        Err(error) => Err(error.context(
            "daemon compilation did not complete; the compiler will not be run again locally",
        )),
    }
}

fn exchange(
    socket: &Path,
    request: &ExecutionRequest,
    #[cfg(unix)] descriptors: &[BorrowedFd<'_>],
    committed: &mut bool,
) -> Result<Outcome> {
    #[cfg(unix)]
    let (mut unix_client, broker_files) = if matches!(
        request.channels,
        kache_protocol::execution::ExecutionChannels::UnixClient { .. }
    ) {
        let (client, files) = unix_client::Client::prepare(request, descriptors)?;
        (Some(client), Some(files))
    } else {
        (None, None)
    };
    #[cfg(windows)]
    let mut client = windows_client::Client::default();
    #[cfg(unix)]
    let stream = Connection::connect(socket)?;
    #[cfg(windows)]
    let stream = Connection::connect(socket, request.channels.trusted_pipeline(true))?;
    write_message(
        &mut &stream,
        &kache_protocol::Request::ExecuteV1(Box::new(request.clone())),
    )?;
    let mut reader = std::io::BufReader::new(&stream);
    let ready = read_reply(&mut reader)?;
    if let ExecutionReply::Declined { reason } = &ready {
        return Err(DaemonDeclined(reason.clone()).into());
    }
    #[cfg(unix)]
    {
        let ticket = match ready {
            ExecutionReply::Ready {
                version: EXECUTION_VERSION,
                descriptors: Some(ticket),
            } => ticket,
            reply => bail!("compiler execution was not ready: {reply:?}"),
        };
        let endpoint = PathBuf::from(ticket.endpoint.decode()?);
        ensure!(endpoint.is_absolute(), "invalid descriptor endpoint");
        let datagram = std::os::unix::net::UnixDatagram::unbound()?;
        datagram.set_write_timeout(Some(PREPARE_TIMEOUT))?;
        datagram.connect(endpoint)?;
        #[cfg(unix)]
        let files = {
            let mut files = descriptors.to_vec();
            if let Some(broker_files) = &broker_files {
                let kache_protocol::execution::ExecutionChannels::UnixClient { terminal, .. } =
                    request.channels
                else {
                    unreachable!()
                };
                files.splice(
                    3 + usize::from(terminal)..3 + usize::from(terminal),
                    broker_files.iter().map(AsFd::as_fd),
                );
            }
            files
        };
        #[cfg(unix)]
        let descriptors = files.as_slice();
        crate::descriptors::send(datagram.as_fd(), &ticket.key, descriptors)?;
    }

    #[cfg(windows)]
    ensure!(
        matches!(
            ready,
            ExecutionReply::Ready {
                version: EXECUTION_VERSION,
                descriptors: None
            }
        ),
        "compiler execution was not ready: {ready:?}"
    );
    ensure!(
        matches!(read_reply(&mut reader)?, ExecutionReply::Prepared),
        "compiler execution was not prepared"
    );

    // macOS can drain an in-flight socket when its last sender descriptor
    // closes. Prepared confirms the daemon has installed its own descriptors.
    #[cfg(unix)]
    drop(broker_files);

    #[cfg(windows)]
    stream.prepare_commit()?;
    if let Err(error) = send_commit(&mut &stream, committed) {
        // A daemon that began to stop before it read Commit hands the compile
        // back and closes (upstream #2121). The read keeps the preparation
        // deadline: nothing is running for this compile.
        if let Ok(ExecutionReply::Fallback { reason }) = read_reply(&mut reader) {
            return Ok(Outcome::Fallback(reason));
        }
        return Err(error.context("sending compiler Commit"));
    }
    stream.commit_written()?;
    match read_reply(&mut reader).context("waiting for compiler acceptance")? {
        ExecutionReply::Accepted => {}
        ExecutionReply::Fallback { reason } => return Ok(Outcome::Fallback(reason)),
        reply => bail!("daemon did not acknowledge compiler execution: {reply:?}"),
    }
    #[cfg(windows)]
    loop {
        match read_reply(&mut reader)? {
            ExecutionReply::Complete { exit_code } => return Ok(Outcome::Exit(exit_code)),
            ExecutionReply::Fallback { reason } => return Ok(Outcome::Fallback(reason)),
            ExecutionReply::Failed { message } => bail!("{message}"),
            ExecutionReply::WindowsControl { command } => {
                write_message(&mut &stream, &client.execute_from(command, &stream))?;
            }
            reply => bail!("invalid compiler completion: {reply:?}"),
        }
    }
    #[cfg(unix)]
    loop {
        #[cfg(unix)]
        if let Some(client) = &mut unix_client
            && reader.buffer().is_empty()
            && client.ready(stream.as_fd())?
        {
            if !client
                .service()
                .context("servicing client-owned native operations")?
            {
                // The worker can release its broker before the async handler
                // writes Complete. Completion still comes from that handler.
                unix_client = None;
            }
            continue;
        }
        return match read_reply(&mut reader).context("waiting for compiler completion")? {
            ExecutionReply::Complete { exit_code } => Ok(Outcome::Exit(exit_code)),
            ExecutionReply::Fallback { reason } => Ok(Outcome::Fallback(reason)),
            ExecutionReply::Failed { message } => bail!("{message}"),
            reply => bail!("invalid compiler completion: {reply:?}"),
        };
    }
}

/// The pause before the `attempt`-th retry of [`retry_until`]: 1 ms for the
/// first eight, then doubling every eight to at most 16 ms. A reply that is
/// already on its way is still picked up within a millisecond or two, while
/// a client waiting seconds on a busy daemon polls about 60 times a second
/// instead of a thousand (each poll a PeekNamedPipe or open on Windows,
/// across every compile waiting at once).
#[cfg(any(test, windows))]
fn retry_pause(attempt: u32) -> Duration {
    Duration::from_millis(1u64 << (attempt / 8).min(4))
}

#[cfg(any(test, windows))]
fn retry_until<T>(
    deadline: Option<std::time::Instant>,
    mut operation: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let mut attempt = 0u32;
    loop {
        match operation() {
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                if deadline.is_some_and(|until| std::time::Instant::now() >= until) {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
                std::thread::sleep(retry_pause(attempt));
                attempt = attempt.saturating_add(1);
            }
            result => return result,
        }
    }
}

fn send_commit(writer: &mut impl Write, committed: &mut bool) -> Result<()> {
    // Do this BEFORE the first Commit write, including partial-write errors.
    *committed = true;
    write_message(writer, &ExecutionCommand::Commit)
}

fn write_message(writer: &mut impl Write, message: &impl serde::Serialize) -> Result<()> {
    let mut frame = serde_json::to_vec(message)?;
    frame.push(b'\n');
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}

fn read_reply(reader: &mut impl BufRead) -> Result<ExecutionReply> {
    let mut frame = Vec::new();
    reader.take(MAX_REPLY_BYTES).read_until(b'\n', &mut frame)?;
    if frame.last() != Some(&b'\n') {
        ensure!(
            (frame.len() as u64) < MAX_REPLY_BYTES,
            "compiler execution response exceeds {MAX_REPLY_BYTES} bytes"
        );
        // The stream ended before a whole reply: the daemon's end closed.
        return Err(DaemonLost("incomplete compiler execution response".into()).into());
    }
    Ok(serde_json::from_slice(&frame)?)
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    // Upstream #1867's cases on the fork's `Attempt`: its `Recoverable` is
    // the fork's `Unavailable`, `Complete` is `Completed`; a committed
    // compile whose daemon went away is the fork's `Lost`.
    #[test]
    fn precommit_permission_denial_requires_local_execution() {
        let error = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let error = anyhow::Error::from(error).context("checking daemon process security");
        assert_eq!(
            finish_attempt(Err(error), false).unwrap(),
            Attempt::LocalOnly
        );
    }

    #[test]
    fn absent_busy_or_stale_daemon_still_allows_a_start() {
        for kind in [
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::ConnectionRefused,
            std::io::ErrorKind::TimedOut,
        ] {
            assert_eq!(
                finish_attempt(Err(std::io::Error::from(kind).into()), false).unwrap(),
                Attempt::Unavailable
            );
        }
        assert_eq!(
            finish_attempt(
                Err(anyhow::anyhow!("unsupported execution protocol")),
                false
            )
            .unwrap(),
            Attempt::Unavailable
        );
    }

    #[test]
    fn committed_errors_never_become_a_start_or_a_plain_local_fallback() {
        let error = finish_attempt(
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into()),
            true,
        )
        .unwrap_err();
        assert!(error.to_string().contains("will not be run again locally"));
        assert_eq!(
            finish_attempt(
                Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe).into()),
                true
            )
            .unwrap(),
            Attempt::Lost
        );
        assert_eq!(
            finish_attempt(Ok(Outcome::Exit(17)), true).unwrap(),
            Attempt::Completed(17)
        );
        assert_eq!(
            finish_attempt(Ok(Outcome::Fallback("daemon is shutting down".into())), true).unwrap(),
            Attempt::HandedBack
        );
        assert_eq!(Attempt::Completed(17).exit_code(), Some(17));
        assert_eq!(Attempt::Unavailable.exit_code(), None);
        assert_eq!(Attempt::LocalOnly.exit_code(), None);
        assert_eq!(Attempt::HandedBack.exit_code(), None);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use kache_protocol::execution::{ExecutionChannels, ExecutionEntry, NativeString};
    use std::fs::File;
    use std::os::unix::net::{UnixDatagram, UnixListener};

    #[cfg(unix)]
    #[test]
    fn client_process_broker_transfers_live_pipes_and_reaps_the_native_child() {
        use kache_protocol::execution::{
            process::{Spawn, Stdio as Plan},
            unix::{Command, Reply},
        };
        use std::os::unix::net::UnixStream;
        use std::os::unix::process::ExitStatusExt;

        let root = tempfile::tempdir_in("/tmp").unwrap();
        let path = root.path().join("control");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut fixture = fixture(root.path());
        fixture
            .files
            .extend((0..3).map(|_| tempfile::tempfile().unwrap()));
        fixture.request.channels = ExecutionChannels::UnixClient {
            terminal: true,
            jobserver: vec![70, 71],
            trusted_pipeline: false,
        };
        std::thread::scope(|threads| {
            let server = threads.spawn(|| {
                let (mut stream, _) =
                    retry_until(Some(std::time::Instant::now() + PREPARE_TIMEOUT), || {
                        listener.accept()
                    })
                    .unwrap();
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(PREPARE_TIMEOUT)).unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let endpoint = root.path().join("fds");
                let datagram = UnixDatagram::bind(&endpoint).unwrap();
                datagram.set_read_timeout(Some(PREPARE_TIMEOUT)).unwrap();
                let ticket = kache_protocol::execution::DescriptorTicket {
                    endpoint: NativeString::capture(endpoint.as_os_str()),
                    key: [31; 16],
                };
                write_message(
                    &mut stream,
                    &ExecutionReply::Ready {
                        version: EXECUTION_VERSION,
                        descriptors: Some(ticket.clone()),
                    },
                )
                .unwrap();
                // Model a receiver which has sent Ready but has not installed
                // the in-flight socket descriptors yet. macOS drains a socket
                // if its sender closes the last installed descriptor here.
                std::thread::sleep(std::time::Duration::from_millis(20));
                let mut files =
                    crate::descriptors::receive(datagram.as_fd(), &ticket.key, 8).unwrap();
                let control = UnixStream::from(files.remove(4));
                let pipes = UnixDatagram::from(files.remove(4));
                pipes.set_read_timeout(Some(PREPARE_TIMEOUT)).unwrap();
                control.set_read_timeout(Some(PREPARE_TIMEOUT)).unwrap();
                let mut control = std::io::BufReader::new(control);
                write_message(&mut stream, &ExecutionReply::Prepared).unwrap();
                line.clear();
                reader.read_line(&mut line).unwrap();
                assert_eq!(
                    serde_json::from_str::<ExecutionCommand>(&line).unwrap(),
                    ExecutionCommand::Commit
                );
                write_message(&mut stream, &ExecutionReply::Accepted).unwrap();
                let native = |value: &str| NativeString::capture(value.as_ref());
                write_message(
                    control.get_mut(),
                    &Command::Spawn {
                        command: Box::new(Spawn {
                            program: native("/bin/sh"),
                            args: vec![
                                native("-c"),
                                native("printf '%s' \"$PPID\"; printf native-error >&2; exit 19"),
                            ],
                            env: Vec::new(),
                            cwd: NativeString::capture(root.path().as_os_str()),
                            stdio: Plan::OUTPUT,
                        }),
                        jobserver: Vec::new(),
                    },
                )
                .unwrap();
                let mut reply = || {
                    let mut line = String::new();
                    control.read_line(&mut line).unwrap();
                    serde_json::from_str::<Reply>(&line).unwrap()
                };
                let Reply::Spawned { id, pid } = reply() else {
                    panic!("missing native child");
                };
                assert_ne!(pid, std::process::id());
                let mut outputs = crate::descriptors::receive(pipes.as_fd(), &[0; 16], 2)
                    .unwrap()
                    .into_iter()
                    .map(File::from);
                let mut parent = String::new();
                outputs.next().unwrap().read_to_string(&mut parent).unwrap();
                assert_eq!(parent, std::process::id().to_string());
                let mut error = String::new();
                outputs.next().unwrap().read_to_string(&mut error).unwrap();
                assert_eq!(error, "native-error");
                let deadline = std::time::Instant::now() + PREPARE_TIMEOUT;
                let raw = loop {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "native child was never reaped"
                    );
                    write_message(control.get_mut(), &Command::TryWait { id }).unwrap();
                    let mut line = String::new();
                    control.read_line(&mut line).unwrap();
                    let Reply::Waited { status, .. } =
                        serde_json::from_str::<Reply>(&line).unwrap()
                    else {
                        panic!("missing status");
                    };
                    if let Some(status) = status {
                        break status;
                    }
                };
                assert_eq!(std::process::ExitStatus::from_raw(raw).code(), Some(19));
                write_message(control.get_mut(), &Command::Release { id }).unwrap();
                let mut line = String::new();
                control.read_line(&mut line).unwrap();
                assert_eq!(serde_json::from_str::<Reply>(&line).unwrap(), Reply::Done);
                write_message(&mut stream, &ExecutionReply::Complete { exit_code: 19 }).unwrap();
            });
            let descriptors = fixture.files.iter().map(AsFd::as_fd).collect::<Vec<_>>();
            assert_eq!(
                try_execute(&path, &fixture.request, &descriptors).unwrap(),
                Some(19)
            );
            server.join().unwrap();
        });
    }

    #[derive(Clone, Copy, Debug)]
    enum Disconnect {
        BeforeReady,
        LegacyDaemon,
        Declined,
        BeforePrepared,
        AfterPrepared,
        AfterCommit,
        AfterAccepted,
        FailedAfterAccepted,
        GarbageAfterAccepted,
        /// The daemon hands the compile back right after Prepared and closes
        /// without reading Commit (it began to stop).
        FallbackBeforeCommit,
        /// The daemon answers Commit with Fallback instead of Accepted.
        FallbackForCommit,
        /// The daemon accepts, then hands the compile back (its worker
        /// returned a cache error before any output).
        FallbackAfterAccepted,
    }

    struct Fixture {
        request: ExecutionRequest,
        files: Vec<File>,
    }

    fn fixture(root: &Path) -> Fixture {
        let input = root.join("input");
        std::fs::write(&input, b"native-input").unwrap();
        let native = |value: &std::ffi::OsStr| NativeString::capture(value);
        Fixture {
            request: ExecutionRequest {
                version: EXECUTION_VERSION,
                entry: ExecutionEntry::Compiler,
                client_version: env!("CARGO_PKG_VERSION").into(),
                client_pid: std::process::id(),
                creation_mask: Some(0o022),
                argv: vec![native("/bin/true".as_ref())],
                env: vec![(
                    native("CLIENT".as_ref()),
                    native("execution-fixture".as_ref()),
                )],
                cwd: native(root.as_os_str()),
                home: None,
                temp: native(root.as_os_str()),
                cache: None,
                executable: native(std::env::current_exe().unwrap().as_os_str()),
                startup_micros: 0,
                channels: ExecutionChannels::Unix {
                    terminal: false,
                    jobserver: vec![],
                },
            },
            files: vec![
                File::open(input).unwrap(),
                File::create(root.join("out")).unwrap(),
                File::create(root.join("err")).unwrap(),
            ],
        }
    }

    fn disconnected_exchange(stage: Disconnect) -> Result<Option<i32>> {
        attempted_exchange(stage).map(Attempt::exit_code)
    }

    fn attempted_exchange(stage: Disconnect) -> Result<Attempt> {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let path = root.path().join("control");
        let listener = UnixListener::bind(&path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let context = fixture(root.path());
        std::thread::scope(|threads| {
            let server = threads.spawn(|| {
                let (mut stream, _) =
                    retry_until(Some(std::time::Instant::now() + PREPARE_TIMEOUT), || {
                        listener.accept()
                    })
                    .unwrap();
                stream.set_nonblocking(false).unwrap();
                stream.set_read_timeout(Some(PREPARE_TIMEOUT)).unwrap();
                stream.set_write_timeout(Some(PREPARE_TIMEOUT)).unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let kache_protocol::Request::ExecuteV1(request) =
                    serde_json::from_str(&line).unwrap()
                else {
                    panic!("wrong request: {line}");
                };
                assert_eq!(request.entry, ExecutionEntry::Compiler);
                assert_eq!(request.argv[0].decode().unwrap(), "/bin/true");
                if matches!(stage, Disconnect::BeforeReady) {
                    return;
                }
                if matches!(stage, Disconnect::Declined) {
                    write_message(
                        &mut stream,
                        &ExecutionReply::Declined {
                            reason: "compiler workers are busy".into(),
                        },
                    )
                    .unwrap();
                    return;
                }
                if matches!(stage, Disconnect::LegacyDaemon) {
                    write_message(
                        &mut stream,
                        &kache_protocol::Response::err("unknown request"),
                    )
                    .unwrap();
                    return;
                }
                let endpoint = root.path().join("fds");
                let datagram = UnixDatagram::bind(&endpoint).unwrap();
                datagram.set_nonblocking(true).unwrap();
                let ticket = kache_protocol::execution::DescriptorTicket {
                    endpoint: NativeString::capture(endpoint.as_os_str()),
                    key: [29; 16],
                };
                write_message(
                    &mut stream,
                    &ExecutionReply::Ready {
                        version: EXECUTION_VERSION,
                        descriptors: Some(ticket.clone()),
                    },
                )
                .unwrap();
                let started = std::time::Instant::now();
                let files = loop {
                    match crate::descriptors::receive(datagram.as_fd(), &ticket.key, 3) {
                        Ok(files) => break files,
                        Err(error) => {
                            assert_eq!(
                                error.kind(),
                                std::io::ErrorKind::WouldBlock,
                                "receive failed: {error}"
                            );
                            assert!(started.elapsed() < PREPARE_TIMEOUT);
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                };
                assert_eq!(files.len(), 3);
                if matches!(stage, Disconnect::BeforePrepared) {
                    return;
                }
                write_message(&mut stream, &ExecutionReply::Prepared).unwrap();
                if matches!(stage, Disconnect::AfterPrepared) {
                    return;
                }
                let fallback = ExecutionReply::Fallback {
                    reason: "daemon is shutting down".into(),
                };
                if matches!(stage, Disconnect::FallbackBeforeCommit) {
                    write_message(&mut stream, &fallback).unwrap();
                    return;
                }
                line.clear();
                reader.read_line(&mut line).unwrap();
                assert_eq!(
                    serde_json::from_str::<ExecutionCommand>(&line).unwrap(),
                    ExecutionCommand::Commit
                );
                if matches!(stage, Disconnect::AfterCommit) {
                    return;
                }
                if matches!(stage, Disconnect::FallbackForCommit) {
                    write_message(&mut stream, &fallback).unwrap();
                    return;
                }
                write_message(&mut stream, &ExecutionReply::Accepted).unwrap();
                if matches!(stage, Disconnect::FallbackAfterAccepted) {
                    write_message(&mut stream, &fallback).unwrap();
                }
                if matches!(stage, Disconnect::FailedAfterAccepted) {
                    write_message(
                        &mut stream,
                        &ExecutionReply::Failed {
                            message: "compiler worker failed".into(),
                        },
                    )
                    .unwrap();
                }
                if matches!(stage, Disconnect::GarbageAfterAccepted) {
                    std::io::Write::write_all(&mut stream, b"not a reply\n").unwrap();
                }
            });
            let result = try_execute_attempt(
                &path,
                &context.request,
                &context.files.iter().map(AsFd::as_fd).collect::<Vec<_>>(),
            );
            server.join().unwrap();
            result
        })
    }

    /// A client that may start a daemon (Windows) starts one only when none
    /// answered: a running daemon that declined would only be found again.
    #[test]
    fn a_running_daemons_refusal_is_told_apart_from_no_daemon() {
        assert_eq!(
            attempted_exchange(Disconnect::Declined).unwrap(),
            Attempt::Declined
        );
        for stage in [
            Disconnect::BeforeReady,
            Disconnect::LegacyDaemon,
            Disconnect::BeforePrepared,
        ] {
            assert_eq!(
                attempted_exchange(stage).unwrap(),
                Attempt::Unavailable,
                "{stage:?}"
            );
        }
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let context = fixture(root.path());
        assert_eq!(
            try_execute_attempt(
                &root.path().join("absent"),
                &context.request,
                &context.files.iter().map(AsFd::as_fd).collect::<Vec<_>>(),
            )
            .unwrap(),
            Attempt::Unavailable
        );
    }

    #[test]
    fn execution_disconnects_before_commit_allow_local_fallback() {
        for stage in [
            Disconnect::BeforeReady,
            Disconnect::LegacyDaemon,
            Disconnect::Declined,
            Disconnect::BeforePrepared,
        ] {
            assert_eq!(disconnected_exchange(stage).unwrap(), None, "{stage:?}");
        }
    }

    /// A daemon stopped or killed after Commit closes its connection with
    /// no answer: the build compiles locally instead of failing. An answer
    /// the daemon did give (a failed compile, a reply that is not one) still
    /// ends the attempt with an error and no second compile.
    #[test]
    fn a_daemon_gone_after_commit_is_lost_and_its_answers_stay_final() {
        for stage in [Disconnect::AfterCommit, Disconnect::AfterAccepted] {
            assert_eq!(
                attempted_exchange(stage).unwrap(),
                Attempt::Lost,
                "{stage:?}"
            );
        }
        for stage in [
            Disconnect::FailedAfterAccepted,
            Disconnect::GarbageAfterAccepted,
        ] {
            let error = attempted_exchange(stage).unwrap_err();
            assert!(
                error.to_string().contains("will not be run again locally"),
                "{stage:?}: {error:#}"
            );
        }
    }

    /// A daemon that hands the compile back (upstream #2121), before it
    /// read Commit, in place of Accepted or after it, lets the build compile
    /// locally: an answer, not a loss, so nothing is cleaned up for it.
    #[test]
    fn a_daemon_fallback_hands_the_compile_back() {
        for stage in [
            Disconnect::FallbackBeforeCommit,
            Disconnect::FallbackForCommit,
            Disconnect::FallbackAfterAccepted,
        ] {
            assert_eq!(
                attempted_exchange(stage).unwrap(),
                Attempt::HandedBack,
                "{stage:?}"
            );
        }
    }

    #[test]
    fn execution_disconnect_after_prepared_cannot_report_completion() {
        // The peer can close before the timeout is cleared (Unavailable), or
        // after the first Commit write is attempted (Lost): both compile
        // locally, and neither reports a completion.
        match attempted_exchange(Disconnect::AfterPrepared) {
            Ok(Attempt::Unavailable | Attempt::Lost) => {}
            other => panic!("disconnected peer after Prepared: {other:?}"),
        }
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::*;

    #[test]
    fn preparation_retries_only_transient_io_and_stops_at_the_deadline() {
        let mut attempts = 0;
        let value = retry_until(
            Some(std::time::Instant::now() + Duration::from_secs(1)),
            || {
                attempts += 1;
                match attempts {
                    1 => Err(std::io::ErrorKind::Interrupted.into()),
                    2 => Err(std::io::ErrorKind::WouldBlock.into()),
                    _ => Ok(42),
                }
            },
        )
        .unwrap();
        assert_eq!(value, 42);
        assert_eq!(attempts, 3);
        for kind in [
            std::io::ErrorKind::WouldBlock,
            std::io::ErrorKind::Interrupted,
        ] {
            let error = retry_until::<()>(Some(std::time::Instant::now()), || Err(kind.into()))
                .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        }
        let (send, receive) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = send.send(retry_until::<()>(None, || {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }));
        });
        let error = receive
            .recv_timeout(PREPARE_TIMEOUT)
            .expect("non-transient errors must stop retries without a deadline")
            .unwrap_err();
        worker.join().unwrap();
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn a_long_wait_polls_tens_of_times_a_second_not_a_thousand() {
        // A client waiting on a busy daemon retries until its deadline; at a
        // fixed 1 ms that was about 500 polls in half a second per waiting
        // compile.
        let mut attempts = 0u32;
        let started = std::time::Instant::now();
        let error = retry_until::<()>(Some(started + Duration::from_millis(500)), || {
            attempts += 1;
            Err(std::io::ErrorKind::WouldBlock.into())
        })
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(attempts < 100, "{attempts} polls in 500 ms");
        assert_eq!(retry_pause(0), Duration::from_millis(1));
        assert_eq!(retry_pause(100), Duration::from_millis(16));
    }

    #[test]
    fn execution_commit_write_and_flush_failures_are_always_irrevocable() {
        struct BrokenWriter {
            remaining: usize,
        }
        impl Write for BrokenWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if self.remaining == 0 {
                    return Err(std::io::ErrorKind::BrokenPipe.into());
                }
                let accepted = bytes.len().min(self.remaining);
                self.remaining -= accepted;
                Ok(accepted)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Err(std::io::ErrorKind::BrokenPipe.into())
            }
        }
        for remaining in 0..=b"\"commit\"\n".len() {
            let mut committed = false;
            assert!(send_commit(&mut BrokenWriter { remaining }, &mut committed).is_err());
            assert!(
                committed,
                "write failed after {remaining} bytes without ending fallback rights"
            );
        }
    }

    #[test]
    fn execution_reply_frames_are_bounded_and_must_be_complete() {
        assert!(read_reply(&mut &b"{\"execution\":\"prepared\"}\n"[..]).is_ok());
        assert!(read_reply(&mut &b"{\"execution\":\"prepared\"}"[..]).is_err());
        assert!(read_reply(&mut &b""[..]).is_err());
        let large = vec![b'x'; usize::try_from(MAX_REPLY_BYTES).unwrap() + 10];
        let mut source = &large[..];
        assert!(read_reply(&mut source).is_err());
        assert_eq!(source.len(), 10);
    }
}

#[cfg(all(test, unix))]
mod unresponsive_tests {
    use super::*;
    use kache_protocol::execution::{ExecutionChannels, ExecutionEntry, NativeString};
    use std::os::unix::net::UnixListener;

    fn request(root: &Path) -> ExecutionRequest {
        let native = |value: &std::ffi::OsStr| NativeString::capture(value);
        ExecutionRequest {
            version: EXECUTION_VERSION,
            entry: ExecutionEntry::Compiler,
            client_version: env!("CARGO_PKG_VERSION").into(),
            client_pid: std::process::id(),
            creation_mask: Some(0o022),
            argv: vec![native("/bin/true".as_ref())],
            env: vec![],
            cwd: native(root.as_os_str()),
            home: None,
            temp: native(root.as_os_str()),
            cache: None,
            executable: native(std::env::current_exe().unwrap().as_os_str()),
            startup_micros: 0,
            channels: ExecutionChannels::Unix {
                terminal: false,
                jobserver: vec![],
            },
        }
    }

    fn set_age(marker: &Path, age: Duration) {
        std::fs::File::options()
            .write(true)
            .open(marker)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - age)
            .unwrap();
    }

    /// A daemon that accepts but never answers (stopped, stuck in IO) costs
    /// one client the timeout; the next ones compile locally at once, and
    /// after the backoff one client tries it again.
    #[test]
    fn a_daemon_that_does_not_answer_is_skipped_by_the_next_clients() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let socket = root.path().join("daemon.sock");
        // Bound and listening, never accepted: connects succeed, replies never come.
        let _listener = UnixListener::bind(&socket).unwrap();
        let request = request(root.path());
        let marker = unresponsive_marker(&socket);
        assert_eq!(marker.file_name().unwrap(), "daemon.sock.unresponsive");
        assert!(!daemon_unresponsive(&socket));

        let started = std::time::Instant::now();
        assert_eq!(try_execute(&socket, &request, &[]).unwrap(), None);
        assert!(started.elapsed() >= UNRESPONSIVE_AFTER);
        assert!(daemon_unresponsive(&socket), "the timeout is remembered");

        let started = std::time::Instant::now();
        for _ in 0..5 {
            assert_eq!(try_execute(&socket, &request, &[]).unwrap(), None);
        }
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );

        // Past the backoff, one client tries again: it renews the marker first,
        // so the others keep compiling locally while it waits.
        set_age(&marker, UNRESPONSIVE_BACKOFF + Duration::from_secs(1));
        assert!(!daemon_unresponsive(&socket));
        std::thread::scope(|threads| {
            let prober = threads.spawn(|| try_execute(&socket, &request, &[]).unwrap());
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !daemon_unresponsive(&socket) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the prober did not renew the marker"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            let started = std::time::Instant::now();
            assert_eq!(try_execute(&socket, &request, &[]).unwrap(), None);
            assert!(started.elapsed() < Duration::from_secs(1));
            assert_eq!(prober.join().unwrap(), None);
        });
        assert!(daemon_unresponsive(&socket), "still not answering");
    }

    /// No daemon at all is no hang: nothing is remembered, and a stale marker
    /// goes once a quick failure shows there is nothing to wait out.
    #[test]
    fn a_missing_daemon_leaves_no_marker() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let socket = root.path().join("daemon.sock");
        let request = request(root.path());
        let marker = unresponsive_marker(&socket);
        assert_eq!(try_execute(&socket, &request, &[]).unwrap(), None);
        assert!(!marker.exists());
        std::fs::write(&marker, b"").unwrap();
        set_age(&marker, UNRESPONSIVE_BACKOFF * 2);
        assert_eq!(try_execute(&socket, &request, &[]).unwrap(), None);
        assert!(!marker.exists());
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use interprocess::local_socket::ListenerNonblockingMode;
    use kache_protocol::execution::{ExecutionChannels, ExecutionEntry, NativeString};

    #[derive(Clone, Copy, Debug)]
    enum Peer {
        Complete,
        Workspace,
        BeforePrepared,
        AfterCommit,
        Legacy,
    }

    fn request(root: &Path) -> ExecutionRequest {
        let native = |value: &std::ffi::OsStr| NativeString::capture(value);
        ExecutionRequest {
            version: EXECUTION_VERSION,
            entry: ExecutionEntry::Compiler,
            client_version: "fixture".into(),
            client_pid: std::process::id(),
            creation_mask: None,
            argv: vec![native("compiler".as_ref())],
            env: vec![],
            cwd: native(root.as_os_str()),
            home: None,
            temp: native(root.as_os_str()),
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
        }
    }

    fn exchange_with(peer: Peer) -> Result<Option<i32>> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("control");
        let listener = crate::ListenerOptions::new()
            .name(crate::socket_name(&path)?)
            .nonblocking(ListenerNonblockingMode::Both)
            .create_sync()?;
        let request = request(root.path());
        let restored = root.path().join("restored-output");
        let server = std::thread::spawn(move || -> Result<()> {
            let deadline = std::time::Instant::now() + PREPARE_TIMEOUT;
            let inner = retry_until(Some(deadline), || listener.accept())
                .context("accepting the execution client")?;
            let connection = Connection::from_stream(inner, deadline, false)?;
            let mut reader = std::io::BufReader::new(&connection);
            let mut line = String::new();
            reader
                .read_line(&mut line)
                .context("reading the execution request")?;
            ensure!(
                matches!(
                    serde_json::from_str::<kache_protocol::Request>(&line)?,
                    kache_protocol::Request::ExecuteV1(_)
                ),
                "expected execution request"
            );
            assert_identification_only(&connection)?;
            if matches!(peer, Peer::Legacy) {
                write_message(&mut &connection, &kache_protocol::Response::ok())?;
                return Ok(());
            }
            write_message(
                &mut &connection,
                &ExecutionReply::Ready {
                    version: EXECUTION_VERSION,
                    descriptors: None,
                },
            )?;
            if matches!(peer, Peer::BeforePrepared) {
                return Ok(());
            }
            // Exercise the client's empty-but-connected named-pipe read.
            std::thread::sleep(Duration::from_millis(4));
            write_message(&mut &connection, &ExecutionReply::Prepared)?;
            line.clear();
            reader
                .read_line(&mut line)
                .context("reading the execution commit")?;
            ensure!(
                serde_json::from_str::<ExecutionCommand>(&line)? == ExecutionCommand::Commit,
                "expected commit"
            );
            if matches!(peer, Peer::AfterCommit) {
                return Ok(());
            }
            write_message(&mut &connection, &ExecutionReply::Accepted)?;
            if matches!(peer, Peer::Workspace) {
                use kache_protocol::execution::{windows, workspace};
                use std::io::Seek;
                use std::os::windows::io::AsRawHandle;
                let mut contents = tempfile::tempfile()?;
                contents.write_all(b"client-restored\0\xff")?;
                contents.rewind()?;
                let mut call = |operation, contents| -> Result<windows::Reply> {
                    write_message(
                        &mut &connection,
                        &ExecutionReply::WindowsControl {
                            command: windows::Command::Workspace {
                                request: operation,
                                contents,
                            },
                        },
                    )?;
                    line.clear();
                    reader.read_line(&mut line)?;
                    Ok(serde_json::from_str(&line)?)
                };
                let operation = || workspace::Command::PrepareBytes {
                    target: NativeString::capture(restored.as_os_str()),
                };
                assert!(matches!(
                    call(operation(), Some(u64::MAX))?,
                    windows::Reply::Failed { .. }
                ));
                let windows::Reply::Workspace {
                    result: workspace::Reply::PreparedFile { id, .. },
                } = call(operation(), Some(contents.as_raw_handle() as usize as u64))?
                else {
                    bail!("client did not prepare restore contents")
                };
                assert!(!restored.exists());
                assert_eq!(
                    call(workspace::Command::Publish { id, replace: false }, None)?,
                    windows::Reply::Workspace {
                        result: workspace::Reply::Done
                    }
                );
                assert_eq!(std::fs::read(&restored)?, b"client-restored\0\xff");
            }

            write_message(
                &mut &connection,
                &ExecutionReply::Complete { exit_code: 19 },
            )?;
            Ok(())
        });
        // A complete peer must expose preparation errors, rather than letting
        // the availability fallback hide them behind the server's timeout.
        let result = if matches!(peer, Peer::Complete | Peer::Workspace) {
            exchange(&path, &request, &mut false).map(|outcome| match outcome {
                Outcome::Exit(exit) => Some(exit),
                Outcome::Fallback(_) => None,
            })
        } else {
            try_execute(&path, &request)
        };
        server
            .join()
            .expect("named-pipe peer panicked")
            .with_context(|| format!("peer {peer:?}; client returned {result:?}"))?;
        result
    }

    #[test]
    fn named_pipe_preparation_and_completion_preserve_commit_boundary() {
        assert_eq!(exchange_with(Peer::Complete).unwrap(), Some(19));
        for peer in [Peer::BeforePrepared, Peer::Legacy] {
            assert_eq!(exchange_with(peer).unwrap(), None);
        }
        let error = exchange_with(Peer::AfterCommit).unwrap_err();
        assert!(error.to_string().contains("will not be run again locally"));
    }

    #[test]
    fn named_pipe_client_restores_transformed_bytes_from_the_authenticated_daemon() {
        assert_eq!(exchange_with(Peer::Workspace).unwrap(), Some(19));
    }

    #[test]
    fn converting_a_client_handle_preserves_the_accepted_connection() -> Result<()> {
        use interprocess::os::windows::named_pipe::{DuplexPipeStream, pipe_mode::Bytes};
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::OwnedHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, SECURITY_IDENTIFICATION,
        };

        let root = tempfile::tempdir()?;
        let path = root.path().join("control");
        let listener = crate::ListenerOptions::new()
            .name(crate::socket_name(&path)?)
            .nonblocking(ListenerNonblockingMode::Both)
            .create_sync()?;
        let (accepted, wait_for_accept) = std::sync::mpsc::sync_channel(1);
        let server = std::thread::spawn(move || -> Result<()> {
            let deadline = std::time::Instant::now() + PREPARE_TIMEOUT;
            let inner = retry_until(Some(deadline), || listener.accept())?;
            let connection = Connection::from_stream(inner, deadline, false)?;
            // accept has created another free instance. Reopening the client's
            // handle here would switch to that instance and close this one.
            accepted.send(())?;
            let mut bytes = [0; 5];
            (&connection).read_exact(&mut bytes)?;
            ensure!(bytes == *b"bound", "request left its original connection");
            (&connection).write_all(&bytes)?;
            Ok(())
        });
        let result = (|| -> Result<()> {
            let handle: OwnedHandle = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_OVERLAPPED)
                .security_qos_flags(SECURITY_IDENTIFICATION)
                .open(format!(r"\\.\pipe\{}", crate::daemon_endpoint(&path)))?
                .into();
            wait_for_accept.recv_timeout(PREPARE_TIMEOUT)?;
            let pipe = DuplexPipeStream::<Bytes>::try_from(handle).map_err(std::io::Error::from)?;
            let inner = interprocess::os::windows::named_pipe::local_socket::Stream::from(pipe);
            let connection = Connection::from_stream(
                inner.into(),
                std::time::Instant::now() + PREPARE_TIMEOUT,
                false,
            )?;
            (&connection).write_all(b"bound")?;
            let mut reply = [0; 5];
            (&connection).read_exact(&mut reply)?;
            ensure!(reply == *b"bound", "reply left its original connection");
            Ok(())
        })();
        server
            .join()
            .expect("named-pipe server panicked")
            .with_context(|| format!("client returned {result:?}"))?;
        result
    }

    fn assert_identification_only(connection: &Connection) -> Result<()> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::Security::{
            GetTokenInformation, SecurityIdentification, TOKEN_QUERY, TokenImpersonationLevel,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};
        let crate::SyncStream::NamedPipe(pipe) = &connection.inner;
        let _impersonation = pipe.inner().impersonate_client()?;
        let mut token = std::ptr::null_mut();
        ensure!(
            unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token) } != 0,
            "{}",
            std::io::Error::last_os_error()
        );
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut level = 0i32;
        let mut size = 0u32;
        ensure!(
            unsafe {
                GetTokenInformation(
                    token.as_raw_handle(),
                    TokenImpersonationLevel,
                    (&mut level as *mut i32).cast(),
                    std::mem::size_of::<i32>() as u32,
                    &mut size,
                )
            } != 0,
            "{}",
            std::io::Error::last_os_error()
        );
        ensure!(
            level == SecurityIdentification,
            "the pipe server must not act with the compiler client's token"
        );
        Ok(())
    }

    struct PeerChild(std::process::Child);
    impl Drop for PeerChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn a_weaker_same_user_server_receives_no_request_or_commit() {
        use kunobi_daemon::local::peer::PeerCredentials as _;
        use std::os::windows::io::AsHandle;
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("control");
        let mut child = PeerChild(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--ignored",
                    "--exact",
                    "execution::windows_tests::weaker_server_fixture",
                    "--nocapture",
                ])
                .env("KACHE_WEAKER_PEER_ROOT", root.path())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !root.path().join("ready").exists() {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "weaker pipe fixture exited before listening"
            );
            assert!(
                std::time::Instant::now() < deadline,
                "weaker pipe fixture did not start"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        for trusted_pipeline in [false, true] {
            assert!(
                !crate::windows_security::matches_daemon(child.0.as_handle(), trusted_pipeline)
                    .unwrap()
            );
        }
        // Establish that a same-SID-only check would accept this real peer.
        use interprocess::os::windows::named_pipe::{DuplexPipeStream, pipe_mode::Bytes};
        let pipe = DuplexPipeStream::<Bytes>::connect_by_path_with_wait_mode(
            format!(r"\\.\pipe\{}", crate::daemon_endpoint(&socket)),
            interprocess::ConnectWaitMode::Timeout(PREPARE_TIMEOUT),
        )
        .unwrap();
        let probe: crate::SyncStream =
            interprocess::os::windows::named_pipe::local_socket::Stream::from(pipe).into();
        while !root.path().join("accepted").exists() {
            assert!(child.0.try_wait().unwrap().is_none());
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(probe.credentials().unwrap().same_user);
        assert_eq!(
            probe.credentials().unwrap().pid.unwrap().get(),
            child.0.id()
        );
        drop(probe);

        let mut committed = false;
        let error = exchange(&socket, &request(root.path()), &mut committed).unwrap_err();
        assert!(!committed);
        assert!(
            format!("{error:#}").contains("security context differs"),
            "{error:#}"
        );
        assert_eq!(try_execute(&socket, &request(root.path())).unwrap(), None);
        assert_eq!(
            try_execute_attempt(&socket, &request(root.path())).unwrap(),
            Attempt::LocalOnly,
            "restarting cannot make this weaker daemon's context compatible"
        );
        std::fs::write(root.path().join("done"), b"done").unwrap();
        while child.0.try_wait().unwrap().is_none() {
            assert!(
                std::time::Instant::now() < deadline,
                "weaker pipe fixture did not finish"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let status = child.0.wait().unwrap();
        let mut diagnostics = String::new();
        if let Some(mut stderr) = child.0.stderr.take() {
            stderr.read_to_string(&mut diagnostics).unwrap();
        }
        assert!(status.success(), "{diagnostics}");
        let received = std::fs::read_to_string(root.path().join("received")).unwrap();
        assert!(
            !received.is_empty(),
            "the credential probe must reach the server"
        );
        assert!(received.split(',').all(|count| count == "0"), "{received}");
    }

    #[test]
    #[ignore = "isolated primary token for named-pipe server admission"]
    fn weaker_server_fixture() {
        // `--include-ignored` must not change the calling test process token.
        let Some(root) = std::env::var_os("KACHE_WEAKER_PEER_ROOT") else {
            return;
        };
        let root = std::path::PathBuf::from(root);
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::Foundation::{GetLastError, LUID, SetLastError};
        use windows_sys::Win32::Security::{
            AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
            SE_PRIVILEGE_REMOVED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        let mut token = std::ptr::null_mut();
        assert_ne!(
            unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES,
                    &mut token,
                )
            },
            0
        );
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let name = "SeChangeNotifyPrivilege"
            .encode_utf16()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let mut luid: LUID = unsafe { std::mem::zeroed() };
        assert_ne!(
            unsafe { LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), &mut luid) },
            0
        );
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_REMOVED,
            }],
        };
        unsafe {
            SetLastError(0);
        }
        assert_ne!(
            unsafe {
                AdjustTokenPrivileges(
                    token.as_raw_handle(),
                    0,
                    &privileges,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            },
            0
        );
        assert_eq!(
            unsafe { GetLastError() },
            0,
            "the fixture must remove its privilege"
        );
        drop(token);
        let socket = root.join("control");
        let listener = crate::ListenerOptions::new()
            .name(crate::socket_name(&socket).unwrap())
            .nonblocking(ListenerNonblockingMode::Both)
            .create_sync()
            .unwrap();
        std::fs::write(root.join("ready"), b"ready").unwrap();
        let mut received = Vec::new();
        let limit = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            // The listener can discard a client that closes before accept.
            // Count observed bytes, rather than requiring every rejected
            // connection to survive long enough to be accepted in user space.
            let stream = match listener.accept() {
                Ok(stream) => stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if root.join("done").exists() {
                        break;
                    }
                    assert!(std::time::Instant::now() < limit);
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
                Err(error) => panic!("accepting the credential probe: {error}"),
            };
            std::fs::write(root.join("accepted"), b"accepted").unwrap();
            let deadline = std::time::Instant::now() + PREPARE_TIMEOUT;
            let mut byte = [0u8; 1];
            let count = retry_until(Some(deadline), || (&stream).read(&mut byte))
                .or_else(|error| {
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::UnexpectedEof
                    ) {
                        Ok(0)
                    } else {
                        Err(error)
                    }
                })
                .unwrap();
            received.push(count.to_string());
        }
        std::fs::write(root.join("received"), received.join(",")).unwrap();
    }
}
