//! Publication of compiler outputs handed off by a wrapper.
//!
//! A C compile through a build script runs nearly serially: cc-rs gets the
//! jobserver tokens rustc leaves over, and it cannot start the next file
//! until the wrapper for the previous one exits. Everything the wrapper does
//! after the object is written (staging, the store put, the durability
//! hand-off, the event log) is therefore wall-clock time on the build's
//! critical path. This module lets the wrapper hand that work to the daemon
//! and exit as soon as the daemon has accepted it.
//!
//! The contract:
//! - The wrapper snapshots its outputs into files it owns under the store's
//!   staging directory, drops its own key lock, and sends
//!   [`PublishCcRequest`]. The daemon takes the key lock itself before it
//!   answers, so a peer computing the same key sees the build as contended
//!   and waits for the commit, as it would for a wrapper that was still
//!   storing.
//! - The daemon answers `ok` only once the job is queued behind that lock.
//!   An atomic receipt resolves lost replies: the daemon renames pending
//!   to accepted before enqueueing; the wrapper can cancel by removing pending.
//!   A refusal before the daemon holds the key falls back to the wrapper.
//!   A cancellation after the daemon has snapshotted and holds the key is
//!   published by the daemon, so a slow snapshot cannot drop the compile.
//!   The cancelled wrapper keeps event ownership; only an accepted receipt
//!   transfers both publication and the event to the daemon.
//! - The daemon owns the handoff files from acceptance on and removes them
//!   once the put has copied them. A daemon that dies with jobs queued loses
//!   those stores, never a build: the compile has already produced its
//!   outputs and returned its exit code.
//! - The compiler never runs in the daemon.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};

use crate::config::Config;
use crate::daemon::{Daemon, Response, UploadJob};
use crate::events::{BuildEvent, EventResult};
use crate::store::{BuildClaim, KeyLock, Store};

/// Jobs waiting for the worker. A small object takes a few milliseconds, but
/// a large C++ unit (Firefox's `Unified_*.cpp`) takes much longer, so a big
/// build can end with the queue full. When it is full the wrapper publishes
/// itself; whatever is queued at shutdown is drained (see
/// [`drain_publications`]).
pub(crate) const PUBLISH_QUEUE_CAPACITY: usize = 256;

/// How long shutdown waits for the publish worker to finish another job
/// before it gives up on the rest of the queue.
pub(crate) const PUBLISH_DRAIN_STALL: Duration = Duration::from_secs(10);

/// How long a wrapper waits for the daemon to accept a hand-off. The daemon's
/// side of it is a file lock and a channel send; anything slower means the
/// daemon is busy and the wrapper is better off doing the work.
pub(crate) const PUBLISH_HANDOFF_TIMEOUT: Duration = Duration::from_millis(25);

/// Name of the directory under the store's staging area that holds files a
/// wrapper handed to the daemon.
pub(crate) const HANDOFF_DIR: &str = "handoff";

/// One output the wrapper snapshotted for the daemon.
pub(crate) use kache_protocol::HandoffFile;

/// A wrapper's request that the daemon store a cc compile it has finished.
pub(crate) use kache_protocol::PublishCcRequest;
/// The rest of a rustc compile's store (`PublishCcRequest::rustc`).
pub(crate) use kache_protocol::{PrestageHint, RustcOutput, RustcPublish, StagedPublish};

/// What the wrapper's staging found (`StorePutResult`), as the request
/// carries it.
fn staged_result(staged: &StagedPublish) -> crate::store::StorePutResult {
    crate::store::StorePutResult {
        output_blobs: staged.output_blobs,
        duplicate_blobs: staged.duplicate_blobs,
        new_blobs: staged.new_blobs,
        // The registration names the entry's files.
        outputs: Vec::new(),
    }
}

/// One file per link, each under the store name and digest the request
/// gives it elsewhere.
fn staged_matches(
    staged: &StagedPublish,
    request: &PublishCcRequest,
    rustc: &RustcPublish,
) -> bool {
    staged.files.len() == request.files.len()
        && staged
            .files
            .iter()
            .zip(&request.files)
            .zip(&rustc.outputs)
            .all(|((file, link), output)| file.name == link.store_name && file.hash == output.hash)
}

/// A preprocess memo as the wrapper captured it: the fingerprints and
/// content hashes of everything the compile read, under the key of its
/// arguments. Each input carries the time it was observed, and the store
/// records its stamp only if the stamp had settled by then.
pub(crate) use kache_protocol::CcMemoHandoff;

/// Convert observed inputs at the application boundary; the wire crate owns no store.
pub(crate) fn memo_input_for_wire(
    input: &crate::cache_key::CcPreprocessMemoInput,
) -> kache_protocol::CcPreprocessMemoInput {
    kache_protocol::CcPreprocessMemoInput {
        name: input.name.clone(),
        fingerprint: kache_protocol::FileFingerprint {
            path: input.fingerprint.path.clone(),
            size: input.fingerprint.size,
            mtime_ns: input.fingerprint.mtime_ns,
            ctime_ns: input.fingerprint.ctime_ns,
            inode: input.fingerprint.inode,
            refs_id: input.fingerprint.refs_id,
        },
        content: input.content.clone(),
        mapped: input.mapped.clone(),
        observed_ns: input.observed_ns,
    }
}

fn memo_input_from_wire(
    input: &kache_protocol::CcPreprocessMemoInput,
) -> crate::cache_key::CcPreprocessMemoInput {
    crate::cache_key::CcPreprocessMemoInput {
        name: input.name.clone(),
        fingerprint: crate::store::file_hash::FileFingerprint {
            path: input.fingerprint.path.clone(),
            size: input.fingerprint.size,
            mtime_ns: input.fingerprint.mtime_ns,
            ctime_ns: input.fingerprint.ctime_ns,
            inode: input.fingerprint.inode,
            refs_id: input.fingerprint.refs_id,
        },
        content: input.content.clone(),
        mapped: input.mapped.clone(),
        observed_ns: input.observed_ns,
    }
}

/// A job the handler accepted: the request plus the key lock it holds, and
/// for a rustc unit the note that its entry is in flight.
pub(crate) struct PublishJob {
    request: PublishCcRequest,
    owns_event: bool,
    _lock: KeyLock,
    _unit: Option<crate::store::UnitInFlight>,
}

/// The daemon's publish queue: a bounded channel drained by one blocking
/// worker with its own store connection, which hands the jobs stored one
/// put at a time to a second thread ([`SideLane`]).
pub(crate) struct PublishQueue {
    tx: std::sync::Mutex<Option<tokio::sync::mpsc::Sender<PublishJob>>>,
    progress: Arc<PublishProgress>,
}

/// Accepted jobs not yet published, and jobs published so far. Shutdown
/// reads them after the daemon itself is gone, so they live apart from it.
#[derive(Default)]
pub(crate) struct PublishProgress {
    pending: std::sync::atomic::AtomicUsize,
    done: std::sync::atomic::AtomicU64,
}

impl PublishProgress {
    pub(crate) fn pending(&self) -> usize {
        self.pending.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn done(&self) -> u64 {
        self.done.load(std::sync::atomic::Ordering::Acquire)
    }

    fn accepted(&self) {
        self.pending
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    /// Take back an [`Self::accepted`] whose job never reached the queue.
    fn withdrawn(&self) {
        self.pending
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }

    fn finished(&self) {
        self.pending
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        self.done.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }
}

impl PublishQueue {
    pub(crate) fn new() -> Self {
        Self {
            tx: std::sync::Mutex::new(None),
            progress: Arc::new(PublishProgress::default()),
        }
    }

    pub(crate) fn progress(&self) -> Arc<PublishProgress> {
        Arc::clone(&self.progress)
    }

    pub(crate) fn set_sender(&self, tx: tokio::sync::mpsc::Sender<PublishJob>) {
        if let Ok(mut slot) = self.tx.lock() {
            *slot = Some(tx);
        }
    }

    fn sender(&self) -> Option<tokio::sync::mpsc::Sender<PublishJob>> {
        self.tx.lock().ok().and_then(|slot| slot.clone())
    }

    /// Drop the sender so the worker drains what is queued and exits.
    pub(crate) fn close(&self) {
        if let Ok(mut slot) = self.tx.lock() {
            slot.take();
        }
    }
}

/// Where a wrapper snapshots outputs it hands to the daemon.
pub(crate) fn handoff_dir(config: &Config) -> PathBuf {
    config.store_dir().join("staging").join(HANDOFF_DIR)
}

/// Whether `path` is one the daemon may ingest: an absolute path under this
/// store's handoff directory, with no `..` to walk out of it.
fn handoff_path_is_owned(config: &Config, path: &Path) -> bool {
    path.is_absolute()
        && path.starts_with(handoff_dir(config))
        && !path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
}

/// Why a hand-off was refused, in the response's error text. The wrapper only
/// needs to know it was refused; the text is for `kache daemon` logs.
fn refused(reason: &str) -> Response {
    Response::err(format!("{REFUSED}{reason}"))
}

const REFUSED: &str = "publish refused: ";

/// The wrapper's budget ran out before the daemon copied its files, so it
/// cancelled, removed them and stores the compile itself. Under load this is
/// routine and only logged at debug level (#1362).
const WITHDRAWN: &str = "the wrapper withdrew the hand-off first";

/// Whether a failed request's `error` is a refusal the wrapper recovers from
/// on its own, so the daemon need not warn about it.
pub(crate) fn refusal_is_routine(error: &str) -> bool {
    error.strip_prefix(REFUSED) == Some(WITHDRAWN)
}

/// The wrapper removes its receipt before the files it sent, so a snapshot
/// that found a file missing while the receipt is also gone lost that race.
fn handoff_withdrawn(request: &PublishCcRequest, error: &anyhow::Error) -> bool {
    receipt_cancelled(error)
        && receipt_paths(request)
            .is_ok_and(|(pending, _)| std::fs::symlink_metadata(pending).is_err())
}

impl Daemon {
    /// Accept a wrapper's hand-off if the key can be claimed and the queue has
    /// room. Claiming happens before the answer: from the wrapper's return
    /// onwards a peer must see the key as contended, not absent.
    pub(crate) async fn handle_publish_cc(self: &Arc<Self>, request: PublishCcRequest) -> Response {
        if request.rustc.is_some() {
            return refused("a rustc compile came as a C/C++ one");
        }
        self.handle_publish(request).await
    }

    /// [`Self::handle_publish_cc`] for a rustc compile
    /// ([`crate::daemon::Request::PublishRustc`]).
    pub(crate) async fn handle_publish_rustc(
        self: &Arc<Self>,
        request: PublishCcRequest,
    ) -> Response {
        let Some(rustc) = &request.rustc else {
            return refused("a rustc hand-off without its rustc fields");
        };
        if rustc.outputs.len() != request.files.len() {
            return refused("a digest is missing for some file");
        }
        if let Some(staged) = &rustc.staged
            && !staged_matches(staged, &request, rustc)
        {
            return refused("the staged files do not match the request's");
        }
        self.handle_publish(request).await
    }

    async fn handle_publish(self: &Arc<Self>, request: PublishCcRequest) -> Response {
        if !crate::cache_key::is_valid_cache_key(&request.cache_key) {
            return refused("invalid cache key");
        }
        if request.files.is_empty() {
            return refused("no files");
        }
        let config = self.config().clone();
        if let Some(file) = request
            .files
            .iter()
            .find(|file| !handoff_path_is_owned(&config, Path::new(&file.path)))
        {
            return refused(&format!("{} is outside the handoff directory", file.path));
        }
        let Some(tx) = self.publish_queue().sender() else {
            return refused("queue closed");
        };
        // Reserve before claiming ownership: once the receipt is accepted,
        // queue insertion must not fail because another handler took its slot.
        let permit = match tx.try_reserve_owned() {
            Ok(permit) => permit,
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => return refused("queue full"),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                return refused("queue closed");
            }
        };
        let key = request.cache_key.clone();
        let daemon = Arc::clone(self);
        let store_dir = config.store_dir();
        // The key's lock is a file of its own, and a key without a meta.json
        // has nothing committed, so a claim asks the daemon's store connection
        // only when a peer may have stored the key meanwhile. Claimed on that
        // shared connection, a burst of hand-offs (hundreds at once) waited
        // for one another and for any other work on it, and one claim slowed
        // by the filesystem kept them all waiting past their wrappers'
        // budgets: those wrappers then waited for the busy index themselves.
        let claim = tokio::task::spawn_blocking(move || {
            let Some(lock) = crate::store::try_lock_key_in(&store_dir, &key)? else {
                return Ok(BuildClaim::Contended);
            };
            if !crate::store::entry_meta_exists_in(&store_dir, &key) {
                return Ok(BuildClaim::Acquired(lock));
            }
            daemon.with_store(|store| store.claim_build_locked(&key, lock))
        })
        .await;
        let lock = match claim {
            Ok(Ok(BuildClaim::Acquired(lock))) => lock,
            Ok(Ok(BuildClaim::Committed(_))) => return refused("already committed"),
            Ok(Ok(BuildClaim::Contended)) => return refused("key contended"),
            Ok(Err(error)) => return refused(&format!("claim failed: {error:#}")),
            Err(error) => return refused(&format!("claim task failed: {error}")),
        };
        let staged = request
            .rustc
            .as_ref()
            .is_some_and(|rustc| rustc.staged.is_some());
        // Counted before the receipt is taken: a wrapper whose answer is
        // late reads the accepted receipt and exits, and from then until the
        // worker logs the job its compile must show as pending.
        let progress = self.publish_queue().progress();
        // Own separate links before acknowledging. A client may time out
        // after acceptance and remove every path it sent us.
        let claimed = tokio::task::spawn_blocking(move || {
            // From here until the worker commits, a lookup that misses the
            // entry waits for it rather than compiling the unit again.
            let mut lock = lock;
            lock.mark_storing();
            // Until then the index does not know the unit either, and a
            // build asking whether the store ever held it would take its
            // miss for certain and compile without looking.
            let unit = request
                .rustc
                .as_ref()
                .and_then(|rustc| rustc.unit.as_deref())
                .and_then(|unit| {
                    crate::store::mark_unit_in_flight_in(
                        &config.store_dir(),
                        &request.crate_name,
                        unit,
                        &request.cache_key,
                    )
                });
            if staged {
                // A staged rustc entry's files are the wrapper's links to
                // its blobs, which nothing but the daemon writes or removes
                // once the receipt is accepted (`finish_handoff`): they are
                // the daemon's from the rename on, with nothing to link or
                // copy before the answer. A wrapper that cancelled first
                // removes them and registers the entry itself.
                progress.accepted();
                return match accept_receipt(&request) {
                    Ok(()) => Ok(Some(PublishJob {
                        request,
                        owns_event: true,
                        _lock: lock,
                        _unit: unit,
                    })),
                    Err(error) => {
                        progress.withdrawn();
                        if receipt_cancelled(&error) {
                            Ok(None)
                        } else {
                            Err(error)
                        }
                    }
                };
            }
            let files = request
                .files
                .iter()
                .map(|file| (PathBuf::from(&file.path), file.store_name.clone()))
                .collect::<Vec<_>>();
            let owned = match snapshot_for_handoff(&config, &files) {
                Ok(owned) => owned,
                Err(error) if handoff_withdrawn(&request, &error) => return Ok(None),
                Err(error) => return Err(error),
            };
            // Rename and client cancellation race on the same pending file.
            // Exactly one wins, even if the socket reply is lost. A missing
            // receipt means the wrapper already gave up. It publishes only if
            // it can take the key back, so keep these snapshots and the claim.
            progress.accepted();
            let owns_event = match accept_receipt(&request) {
                Ok(()) => true,
                Err(error) if receipt_cancelled(&error) => false,
                Err(error) => {
                    progress.withdrawn();
                    remove_handoff_files(&owned);
                    return Err(error);
                }
            };
            remove_handoff_files(&request.files);
            let mut request = request;
            request.files = owned;
            Ok::<_, anyhow::Error>(Some(PublishJob {
                request,
                owns_event,
                _lock: lock,
                _unit: unit,
            }))
        })
        .await;
        let job = match claimed {
            Ok(Ok(Some(job))) => job,
            Ok(Ok(None)) => return refused(WITHDRAWN),
            Ok(Err(error)) => return refused(&format!("snapshot failed: {error:#}")),
            Err(error) => return refused(&format!("snapshot task failed: {error}")),
        };
        permit.send(job);
        Response::ok()
    }
}

/// Wait for the publish worker to drain the queue after [`PublishQueue::close`].
///
/// There is no fixed budget: a large build can end with a full queue of big
/// objects that take minutes to publish, and each job left behind is an
/// entry the next build compiles again. The wait ends when the worker exits,
/// or when it has finished nothing for `stall`, which means it is wedged.
/// Returns how many accepted jobs were left unpublished.
pub(crate) async fn drain_publications(
    mut done: tokio::sync::oneshot::Receiver<()>,
    progress: &PublishProgress,
    stall: Duration,
) -> usize {
    let tick = stall.min(Duration::from_secs(1));
    let mut last_done = progress.done();
    let mut last_change = tokio::time::Instant::now();
    loop {
        // Each pass ends within a tick of the last check, and a check past
        // `stall` returns, so the wait never runs far past the window. A
        // hang would otherwise read as a slow drain.
        debug_assert!(
            last_change.elapsed() < stall * 10 + tick,
            "drain kept waiting past its stall window"
        );
        match tokio::time::timeout(tick, &mut done).await {
            Ok(_) => return progress.pending(),
            Err(_) => {
                let now_done = progress.done();
                if now_done != last_done {
                    // The count only grows; a change that is not growth
                    // would keep the stall clock from ever running out.
                    debug_assert!(now_done > last_done, "publish progress went backwards");
                    last_done = now_done;
                    last_change = tokio::time::Instant::now();
                } else if last_change.elapsed() >= stall {
                    return progress.pending();
                }
            }
        }
    }
}

/// Run [`run_publish_worker`] on a thread of its own. The receiver resolves
/// once the worker has drained the queue and exited, and the caller bounds
/// that wait. A plain thread rather than `spawn_blocking`: a worker wedged in
/// a put must not hold up the runtime's teardown.
pub(crate) fn spawn_publish_worker(
    daemon: Arc<Daemon>,
    rx: tokio::sync::mpsc::Receiver<PublishJob>,
) -> std::io::Result<tokio::sync::oneshot::Receiver<()>> {
    let runtime = tokio::runtime::Handle::current();
    let (done_tx, done) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("kache-publish".to_string())
        .spawn(move || {
            // Uploads are queued through the runtime (see `enqueue_upload`).
            let _runtime = runtime.enter();
            run_publish_worker(daemon, rx);
            let _ = done_tx.send(());
        })?;
    Ok(done)
}

/// Run the publish worker until the queue closes and drains. Blocking, with
/// its own store connection so the daemon's shared store mutex never waits
/// on a put.
pub(crate) fn run_publish_worker(
    daemon: Arc<Daemon>,
    mut rx: tokio::sync::mpsc::Receiver<PublishJob>,
) {
    let config = daemon.config().clone();
    let store = match Store::open(&config) {
        Ok(store) => store,
        Err(error) => {
            tracing::warn!("publish worker could not open the store: {error:#}; hand-offs refused");
            daemon.publish_queue().close();
            // Drain so accepted jobs release their locks and files.
            while let Some(job) = rx.blocking_recv() {
                discard_handoff_files(&job.request);
                daemon.publish_queue().progress.finished();
            }
            return;
        }
    };
    let side = SideLane::spawn(&daemon);
    let mut next = None;
    loop {
        let job = match next.take() {
            Some(job) => job,
            None => match rx.blocking_recv() {
                Some(job) => job,
                None => break,
            },
        };
        if job.is_staged() {
            next = publish_staged_batch(&daemon, &config, &store, &mut rx, job);
            continue;
        }
        let job = match &side {
            Some(side) => side.offer(job),
            None => Some(job),
        };
        if let Some(job) = job {
            publish_one(&daemon, &config, &store, job);
        }
    }
    if let Some(side) = side {
        side.finish();
    }
}

/// Most jobs waiting for the [`SideLane`]; past it the worker publishes a
/// job itself, as before the lane.
const SIDE_QUEUE_CAPACITY: usize = PUBLISH_QUEUE_CAPACITY;

/// The publish worker's second thread, for the jobs stored one put at a
/// time: C/C++ objects and unstaged rustc entries. Each such put waits for
/// the index on its own (the patient put, then its memo row), and on a busy
/// index that took up to 25 s. On the one worker, staged rustc entries sat
/// behind them: on 11-21 it spent 86 s on 27 C/C++ puts while staged entries
/// queued for up to two minutes, the queue filled, and 202 hand-offs were
/// refused into the wrappers' own lock waits. On a thread of its own, with
/// its own store connection, a slow put holds back only the puts behind it;
/// the staged entries keep their one-transaction batches on the worker.
struct SideLane {
    tx: std::sync::mpsc::SyncSender<PublishJob>,
    thread: std::thread::JoinHandle<()>,
}

impl SideLane {
    /// Start the lane once its store is open; `None` (the worker publishes
    /// every job itself) when the thread or the store cannot be had.
    fn spawn(daemon: &Arc<Daemon>) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<PublishJob>(SIDE_QUEUE_CAPACITY);
        let (ready_tx, ready) = std::sync::mpsc::channel();
        // Uploads are queued through the runtime (see `enqueue_upload`).
        let runtime = tokio::runtime::Handle::try_current().ok();
        let daemon = Arc::clone(daemon);
        let thread = std::thread::Builder::new()
            .name("kache-publish-side".to_string())
            .spawn(move || {
                let _runtime = runtime.as_ref().map(tokio::runtime::Handle::enter);
                let config = daemon.config().clone();
                let store = match Store::open(&config) {
                    Ok(store) => store,
                    Err(error) => {
                        tracing::warn!(
                            "publish side lane could not open the store: {error:#}; \
                             the worker publishes every hand-off"
                        );
                        return;
                    }
                };
                let _ = ready_tx.send(());
                while let Ok(job) = rx.recv() {
                    publish_one(&daemon, &config, &store, job);
                }
            })
            .ok()?;
        match ready.recv() {
            Ok(()) => Some(Self { tx, thread }),
            Err(_) => {
                let _ = thread.join();
                None
            }
        }
    }

    /// Hand `job` to the lane, or give it back when the lane is full or gone.
    fn offer(&self, job: PublishJob) -> Option<PublishJob> {
        match self.tx.try_send(job) {
            Ok(()) => None,
            Err(
                std::sync::mpsc::TrySendError::Full(job)
                | std::sync::mpsc::TrySendError::Disconnected(job),
            ) => Some(job),
        }
    }

    /// Let the lane publish what it holds, and wait for it.
    fn finish(self) {
        drop(self.tx);
        let _ = self.thread.join();
    }
}

impl PublishJob {
    /// A rustc entry the wrapper staged itself, registered in batches
    /// ([`publish_staged_batch`]).
    fn is_staged(&self) -> bool {
        self.request
            .rustc
            .as_ref()
            .is_some_and(|rustc| rustc.staged.is_some())
    }
}

/// Store one handed-off compile, log its event, and release what the job
/// held. Store failures are logged and included in events owned by the daemon;
/// none of them can reach a build.
fn publish_one(daemon: &Arc<Daemon>, config: &Config, store: &Store, job: PublishJob) {
    let store_started = std::time::Instant::now();
    let bytes_before = StoreBytes::snapshot();
    let put = put_job(store, &job.request);
    // As after a wrapper's put: a size check after a stored entry, recovery
    // after one refused for lack of space.
    crate::wrapper::after_store(config, store, put.as_ref().err());
    let published = record_put(
        daemon,
        config,
        store,
        job,
        put,
        &bytes_before,
        store_started,
        false,
    );
    // The put has its own copy (staged then published); the snapshots are
    // done. Drop the lock only after the files are gone: a peer that takes
    // the key next must find a committed entry, and nothing of ours left.
    discard_handoff_files(&published.job.request);
    // After the snapshots are gone: removing a link changes the inode's
    // ctime, which a memo row recorded before would no longer match.
    if published.stored
        && let Some(rustc) = &published.job.request.rustc
    {
        seed_rustc_outputs(store, rustc);
    }
    release(daemon, config, published);
}

/// Most staged rustc entries the publish worker registers in one
/// transaction: everything the queue can hold.
pub(crate) const PUBLISH_BATCH_MAX: usize = PUBLISH_QUEUE_CAPACITY;

/// How long one attempt at the index's write lock waits before the worker
/// takes in the hand-offs that queued meanwhile and asks again.
const BATCH_LOCK_POLL: Duration = Duration::from_millis(20);

/// How long a batch waits for the index's write lock before it says so and
/// waits that long once more: a put's wait (four busy timeouts of 5 s).
const BATCH_LOCK_PATIENCE: Duration = Duration::from_secs(20);

/// How long a batch waits for the index's write lock in all before its
/// entries fail: [`BATCH_LOCK_PATIENCE`] twice. The holds that failed whole
/// batches on a busy shared store (one write of 22-34 s on an index the page
/// cache had dropped) ended 2-9 s after the batch gave up at 20 s, and each
/// entry lost there is a compile again later. Peers waiting on a held key
/// wait for its lock far longer than this, and the queue keeps taking
/// hand-offs into the batch meanwhile.
const BATCH_LOCK_GIVE_UP: Duration = Duration::from_secs(40);

/// What a batch the index refused does next, `elapsed` after it began and
/// having `said` already that it waits once more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterBusy {
    /// Ask for the lock again.
    AskAgain,
    /// Say that the batch waits once more, then ask again.
    WaitOnceMore,
    /// Fail the batch's entries.
    GiveUp,
}

fn after_busy(elapsed: Duration, said: bool) -> AfterBusy {
    if elapsed >= BATCH_LOCK_GIVE_UP {
        AfterBusy::GiveUp
    } else if elapsed >= BATCH_LOCK_PATIENCE && !said {
        AfterBusy::WaitOnceMore
    } else {
        AfterBusy::AskAgain
    }
}

/// Register `first` and every staged rustc entry queued behind it in one
/// transaction, log their events and release what the jobs held. Returns a
/// job of another kind it took from the queue, for the caller to publish
/// next.
///
/// Each entry is checked against its links as it is taken in, outside any
/// lock. Then the worker asks for the index's write lock in short waits,
/// taking in what queued between them (up to [`PUBLISH_BATCH_MAX`]), so a
/// burst of hand-offs on a busy index takes the lock once when it frees,
/// not once per entry. An entry whose check or registration fails costs
/// only itself ([`Store::register_handed_off_batch`]).
fn publish_staged_batch(
    daemon: &Arc<Daemon>,
    config: &Config,
    store: &Store,
    rx: &mut tokio::sync::mpsc::Receiver<PublishJob>,
    first: PublishJob,
) -> Option<PublishJob> {
    let started = std::time::Instant::now();
    let mut jobs = Vec::new();
    let mut batch = Vec::new();
    let mut held_back = None;
    take_staged(store, first, &mut jobs, &mut batch);
    // The batch's short tries wait in one place in line for the lock.
    let place = store.hold_index_place();
    let mut said = false;
    let results = loop {
        while held_back.is_none() && jobs.len() < PUBLISH_BATCH_MAX {
            match rx.try_recv() {
                Ok(job) if job.is_staged() => take_staged(store, job, &mut jobs, &mut batch),
                Ok(job) => held_back = Some(job),
                Err(_) => break,
            }
        }
        match store.register_handed_off_batch(batch, BATCH_LOCK_POLL) {
            crate::store::BatchAttempt::Registered(results) => {
                if said {
                    tracing::info!(
                        entries = results.iter().filter(|result| result.is_ok()).count(),
                        waited_ms = started.elapsed().as_millis() as u64,
                        "a batch the index had kept busy registered on its second wait"
                    );
                }
                break results;
            }
            crate::store::BatchAttempt::Busy(back) => match after_busy(started.elapsed(), said) {
                AfterBusy::AskAgain => batch = back,
                AfterBusy::WaitOnceMore => {
                    // Not the failure's words: the logs' readers count
                    // those as entries lost.
                    tracing::info!(
                        entries = back.len(),
                        "the index has been busy for {BATCH_LOCK_PATIENCE:?}; the batch waits \
                         once more"
                    );
                    said = true;
                    batch = back;
                }
                AfterBusy::GiveUp => {
                    break back
                        .iter()
                        .map(|_| {
                            Err(anyhow::anyhow!(
                                "the index stayed busy for {BATCH_LOCK_GIVE_UP:?}"
                            ))
                        })
                        .collect();
                }
            },
        }
    };
    drop(place);
    let registered = results.iter().filter(|result| result.is_ok()).count();
    if registered > 0 {
        crate::wrapper::after_store(config, store, None);
    }
    if let Some(error) = results.iter().find_map(|result| result.as_ref().err()) {
        crate::wrapper::after_store(config, store, Some(error));
    }
    // The wrapper moved the entries' bytes and its events count them.
    let no_bytes = StoreBytes::snapshot();
    let published: Vec<Published> = jobs
        .into_iter()
        .zip(results)
        .map(|((job, taken), put)| {
            let mut published = record_put(daemon, config, store, job, put, &no_bytes, taken, true);
            if published.stored && registered > 1 {
                published.event.daemon_store_batch = registered as u32;
            }
            published
        })
        .collect();
    // As after a single put: the links go before the memo rows and the key
    // locks.
    for published in &published {
        discard_handoff_files(&published.job.request);
    }
    let rows: Vec<crate::store::MemoRow> = published
        .iter()
        .filter(|published| published.stored)
        .filter_map(|published| published.job.request.rustc.as_ref())
        .flat_map(|rustc| &rustc.outputs)
        .filter_map(|output| {
            let path = output.output.as_ref()?;
            store.shared_output_memo_row(Path::new(path), &output.hash, output.redated)
        })
        .collect();
    // Short writes for the whole batch; a busy index leaves the rows it
    // refused to the daemon's next flush rather than holding the keys for
    // them.
    if !rows.is_empty()
        && let Err(left) = store.write_handed_memo_rows(&rows)
    {
        tracing::debug!("memo rows of a batch deferred: {left}");
        daemon.defer_memo_rows(left.rows);
    }
    for published in published {
        release(daemon, config, published);
    }
    held_back
}

/// Check a staged job's links and add it to the batch.
fn take_staged(
    store: &Store,
    job: PublishJob,
    jobs: &mut Vec<(PublishJob, std::time::Instant)>,
    batch: &mut Vec<crate::store::CheckedHandoff>,
) {
    let taken = std::time::Instant::now();
    let request = &job.request;
    let checked = match &request.rustc {
        Some(
            rustc @ RustcPublish {
                staged: Some(staged),
                ..
            },
        ) => {
            let links: Vec<PathBuf> = request
                .files
                .iter()
                .map(|f| PathBuf::from(&f.path))
                .collect();
            store.check_staged_handed_off(
                &request.cache_key,
                &request.crate_name,
                &rustc.crate_types,
                &rustc.features,
                &request.target,
                &rustc.profile,
                &links,
                &staged.files,
                staged_result(staged),
                &request.stdout,
                &request.stderr,
                request.compile_time_ms,
                rustc.unit.as_deref().unwrap_or_default(),
                rustc.registry_package.as_deref(),
                rustc.rustc_version.as_deref(),
            )
        }
        _ => unreachable!("only staged rustc jobs are batched"),
    };
    batch.push(checked);
    jobs.push((job, taken));
}

/// The store a job asks for, as one put.
fn put_job(store: &Store, request: &PublishCcRequest) -> Result<crate::store::StorePutResult> {
    let files: Vec<(PathBuf, String)> = request
        .files
        .iter()
        .map(|file| (PathBuf::from(&file.path), file.store_name.clone()))
        .collect();
    match &request.rustc {
        Some(
            rustc @ RustcPublish {
                staged: Some(staged),
                ..
            },
        ) => {
            let links: Vec<PathBuf> = files.iter().map(|(path, _)| path.clone()).collect();
            store.put_staged_handed_off(
                &request.cache_key,
                &request.crate_name,
                &rustc.crate_types,
                &rustc.features,
                &request.target,
                &rustc.profile,
                &links,
                &staged.files,
                staged_result(staged),
                &request.stdout,
                &request.stderr,
                request.compile_time_ms,
                rustc.rustc_version.as_deref(),
            )
        }
        Some(rustc) => {
            let expected: Vec<String> = rustc.outputs.iter().map(|o| o.hash.clone()).collect();
            store.put_handed_off(
                &request.cache_key,
                &request.crate_name,
                &rustc.crate_types,
                &rustc.features,
                &request.target,
                &rustc.profile,
                &files,
                &expected,
                &request.stdout,
                &request.stderr,
                request.compile_time_ms,
                rustc.rustc_version.as_deref(),
            )
        }
        None => store.put_with_compile_time_independent(
            &request.cache_key,
            &request.crate_name,
            &[],
            &[],
            &request.target,
            "",
            &files,
            &request.stdout,
            &request.stderr,
            request.compile_time_ms,
        ),
    }
}

/// A job whose put is done, with its event filled in; its files and key
/// lock still held.
struct Published {
    job: PublishJob,
    event: BuildEvent,
    stored: bool,
}

/// Fill in a job's event from its put and do what follows a stored entry
/// (the cc memo, the unit and prestage records, the upload). `bytes_before`
/// is the thread's byte counters before the put; `started`, when the worker
/// took the job; `unit_registered`, whether the put registered the unit.
#[allow(clippy::too_many_arguments)]
fn record_put(
    daemon: &Arc<Daemon>,
    config: &Config,
    store: &Store,
    job: PublishJob,
    put: Result<crate::store::StorePutResult>,
    bytes_before: &StoreBytes,
    started: std::time::Instant,
    unit_registered: bool,
) -> Published {
    let request = &job.request;
    let mut event = request.event.clone();
    let stored = put.is_ok();
    match put {
        Ok(put) => {
            event.result = if put.is_full_dup() {
                EventResult::Dup
            } else {
                EventResult::Miss
            };
            event.store_output_blobs = put.output_blobs;
            event.store_duplicate_blobs = put.duplicate_blobs;
            event.store_new_blobs = put.new_blobs;
            event.output_digests = crate::wrapper::output_digests(&put);
            // A staged entry's bytes were moved by the wrapper, whose event
            // already counts them.
            if !job.is_staged() {
                bytes_before.charge(&mut event);
            }
            if let Some(memo) = &request.memo
                && let Err(error) = store.file_hash_cache().put_cc_preprocess_memo_inputs(
                    &memo.memo_key,
                    &memo.preprocessed_hash,
                    &memo
                        .inputs
                        .iter()
                        .map(memo_input_from_wire)
                        .collect::<Vec<_>>(),
                )
            {
                tracing::debug!("daemon could not record the cc memo: {error}");
            }
            if let Some(rustc) = &request.rustc {
                finish_rustc_store(config, store, &request.cache_key, rustc, unit_registered);
            }
            if request.publishes_to_remote && config.remote.is_some() {
                enqueue_upload(daemon, config, request);
            }
        }
        Err(error) => {
            event.store_error = crate::wrapper::store_error_for_event(&error);
            tracing::warn!(
                "daemon could not store the {} entry for {}: {}",
                if request.rustc.is_some() {
                    "rustc"
                } else {
                    "cc"
                },
                request.crate_name,
                event.store_error
            );
        }
    }
    // This work overlaps later compiles. Keep it out of the wrapper's
    // synchronous store phase and report it separately.
    event.daemon_store_ms = started.elapsed().as_millis() as u64;
    event.store_handed_off = true;
    Published { job, event, stored }
}

/// Log a published job's event (unless its wrapper kept the event: a
/// cancelled receipt) and let go of its key, once its files are gone.
fn release(daemon: &Arc<Daemon>, config: &Config, published: Published) {
    if published.job.owns_event {
        crate::wrapper::write_daemon_event(config, &published.event);
    }
    drop(published.job);
    daemon.publish_queue().progress.finished();
}

/// What a wrapper does after a synchronous rustc put, for a stored
/// hand-off: the entry's unit and registry package, unless its registration
/// wrote them, and the prestage records. The outputs' memo rows follow once the snapshots are
/// gone ([`seed_rustc_outputs`]).
fn finish_rustc_store(
    config: &Config,
    store: &Store,
    cache_key: &str,
    rustc: &RustcPublish,
    unit_registered: bool,
) {
    if !unit_registered
        && let Err(error) = store.record_entry_unit(
            cache_key,
            rustc.unit.as_deref().unwrap_or_default(),
            rustc.registry_package.as_deref(),
        )
    {
        tracing::debug!("recording the unit of {cache_key} failed: {error}");
    }
    if rustc.prestage.is_empty() {
        return;
    }
    let Some(meta) = store.stored_meta(cache_key) else {
        return;
    };
    for hint in &rustc.prestage {
        if let Some(file) = meta.files.iter().find(|file| file.name == hint.store_name) {
            crate::prestage::remember(
                &config.cache_dir,
                Path::new(&hint.target_dir),
                Path::new(&hint.dest),
                &file.hash,
                file.size,
            );
        }
    }
}

/// Seed the file-hash memo of a stored hand-off's outputs, as a synchronous
/// put does, but only for an output still sharing its blob's inode
/// (`Store::record_shared_output_hash`): dependents then skip hashing it.
fn seed_rustc_outputs(store: &Store, rustc: &RustcPublish) {
    for output in &rustc.outputs {
        if let Some(path) = &output.output {
            store.record_shared_output_hash(Path::new(path), &output.hash, output.redated);
        }
    }
}

fn discard_handoff_files(request: &PublishCcRequest) {
    remove_handoff_files(&request.files);
}

/// Queue the entry for upload the way the wrapper would have: a durable
/// intent first, then the daemon's own upload pipeline.
fn enqueue_upload(daemon: &Arc<Daemon>, config: &Config, request: &PublishCcRequest) {
    if config.remote_readonly {
        daemon.warn_readonly_upload_skipped();
        return;
    }
    let job = UploadJob {
        key: request.cache_key.clone(),
        entry_dir: config
            .store_dir()
            .join(&request.cache_key)
            .to_string_lossy()
            .into_owned(),
        crate_name: request.crate_name.clone(),
        client_epoch: 0,
        client_version: Some(crate::VERSION.to_owned()),
    };
    let daemon = Arc::clone(daemon);
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let response = handle.block_on(daemon.handle_upload(&job));
        if let Some(error) = response.error {
            tracing::debug!("upload of {} not queued: {error}", request.crate_name);
        }
    }
}

/// Bytes recorded on the publication thread. Remote imports may run on
/// other threads at the same time and must not be charged to this job.
struct StoreBytes {
    reflinked: u64,
    hardlinked: u64,
    copied: u64,
    cross_device: u64,
    permission: u64,
    ineligible: u64,
    other: u64,
}

impl StoreBytes {
    fn snapshot() -> Self {
        let bytes = crate::opcounts::store_thread_bytes();
        Self {
            reflinked: bytes.reflinked,
            hardlinked: bytes.hardlinked,
            copied: bytes.copied,
            cross_device: bytes.copy_cross_device,
            permission: bytes.copy_permission,
            ineligible: bytes.copy_ineligible,
            other: bytes.copy_other,
        }
    }

    fn charge(&self, event: &mut BuildEvent) {
        let now = Self::snapshot();
        event.store_reflinked_bytes = now.reflinked.saturating_sub(self.reflinked);
        event.store_hardlinked_bytes = now.hardlinked.saturating_sub(self.hardlinked);
        event.store_copied_bytes = now.copied.saturating_sub(self.copied);
        event.store_copy_cross_device_bytes = now.cross_device.saturating_sub(self.cross_device);
        event.store_copy_permission_bytes = now.permission.saturating_sub(self.permission);
        event.store_copy_ineligible_bytes = now.ineligible.saturating_sub(self.ineligible);
        event.store_copy_other_bytes = now.other.saturating_sub(self.other);
    }
}

// ── Wrapper side ─────────────────────────────────────────────────

/// Outcome of offering a compile to the daemon.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Handoff {
    /// The daemon holds the key and will publish; the wrapper is done.
    Accepted,
    /// The wrapper publishes itself; `reason` is for the debug log.
    Declined(String),
}

/// Offer `request` to the daemon. Bounded by [`PUBLISH_HANDOFF_TIMEOUT`]:
/// a daemon that is slow to answer is one the wrapper should not wait for.
pub(crate) fn hand_off_cc_publish(config: &Config, request: &PublishCcRequest) -> Handoff {
    hand_off_cc_publish_within(config, request, PUBLISH_HANDOFF_TIMEOUT)
}

/// [`hand_off_cc_publish`] with the wait for the daemon supplied.
pub(crate) fn hand_off_cc_publish_within(
    config: &Config,
    request: &PublishCcRequest,
    budget: Duration,
) -> Handoff {
    let _trace = crate::phase_trace::phase("store_handoff");
    let socket = config.socket_path();
    #[cfg(unix)]
    if !socket.exists() {
        return Handoff::Declined("no daemon socket".to_string());
    }
    let receipt = match HandoffReceipt::new(request) {
        Ok(receipt) => receipt,
        Err(error) => return Handoff::Declined(format!("creating handoff receipt: {error:#}")),
    };
    let reply = send_handoff(&socket, request, budget);
    finish_handoff(&receipt, reply)
}

/// The wrapper owns the receipt directory until it has resolved the socket
/// result. The daemon atomically renames pending to accepted before enqueueing.
/// Removing pending cancels a late handler, so it cannot publish after fallback.
struct HandoffReceipt {
    pending: PathBuf,
    accepted: PathBuf,
}

fn receipt_paths(request: &PublishCcRequest) -> Result<(PathBuf, PathBuf)> {
    let parent = request
        .files
        .first()
        .and_then(|file| Path::new(&file.path).parent())
        .context("handoff has no snapshot directory")?;
    Ok((parent.join("pending"), parent.join("accepted")))
}

impl HandoffReceipt {
    fn new(request: &PublishCcRequest) -> Result<Self> {
        let (pending, accepted) = receipt_paths(request)?;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&pending)?;
        Ok(Self { pending, accepted })
    }
}

impl Drop for HandoffReceipt {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.pending);
        let _ = std::fs::remove_file(&self.accepted);
        if let Some(parent) = self.pending.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

fn accept_receipt(request: &PublishCcRequest) -> Result<()> {
    let (pending, accepted) = receipt_paths(request)?;
    std::fs::rename(pending, accepted).context("handoff cancelled before acceptance")
}

/// The wrapper removes `pending` to cancel. `rename` then fails with
/// [`std::io::ErrorKind::NotFound`]. Every other failure still has a receipt
/// the wrapper may publish from, so the daemon must release the key.
fn receipt_cancelled(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
    })
}

fn finish_handoff(receipt: &HandoffReceipt, reply: Result<String>) -> Handoff {
    match std::fs::remove_file(&receipt.pending) {
        Ok(()) => {
            let reason = match reply {
                Ok(line) => match serde_json::from_str::<Response>(&line) {
                    Ok(response) => response.error.unwrap_or_else(|| {
                        "daemon replied without accepting the receipt".to_string()
                    }),
                    Err(error) => format!("unreadable daemon reply: {error}"),
                },
                Err(error) => format!("{error:#}"),
            };
            Handoff::Declined(reason)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // The daemon won the rename, and owns both publication and event.
            // The socket reply is no longer needed to establish ownership.
            if receipt.accepted.exists() {
                Handoff::Accepted
            } else {
                Handoff::Declined("handoff receipt disappeared".to_string())
            }
        }
        Err(error) => {
            // Cancellation could not be established. Leave this optional put
            // to the daemon instead of racing it with a second publication.
            tracing::debug!("could not cancel cc handoff receipt: {error}");
            Handoff::Accepted
        }
    }
}

/// Bound connection, writes, and reads by the same deadline. The general
/// daemon client only bounds reads and can spend seconds sending a memo to
/// a stalled daemon.
#[cfg(unix)]
fn send_handoff(socket: &Path, request: &PublishCcRequest, budget: Duration) -> Result<String> {
    use interprocess::local_socket::{ConnectOptions, traits::Stream as _};
    use std::io::{Read, Write};
    let deadline = std::time::Instant::now() + budget;
    let remaining = || -> std::io::Result<Duration> {
        deadline
            .checked_duration_since(std::time::Instant::now())
            .filter(|duration| !duration.is_zero())
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::TimedOut, "cc handoff deadline"))
    };
    let mut line = serde_json::to_vec(&publish_request(request))?;
    line.push(b'\n');
    let mut stream = ConnectOptions::new()
        .name(crate::transport::socket_name(socket)?)
        .wait_mode(interprocess::ConnectWaitMode::Timeout(remaining()?))
        .connect_sync()?;
    let mut pending = line.as_slice();
    while !pending.is_empty() {
        peer_may_have_closed(stream.set_send_timeout(Some(remaining()?)))?;
        let written = stream.write(pending)?;
        anyhow::ensure!(written != 0, "daemon closed during handoff write");
        pending = &pending[written..];
    }
    let mut response = Vec::new();
    loop {
        peer_may_have_closed(stream.set_recv_timeout(Some(remaining()?)))?;
        let mut buffer = [0; 1024];
        let read = stream.read(&mut buffer)?;
        anyhow::ensure!(read != 0, "daemon closed before handoff reply");
        response.extend_from_slice(&buffer[..read]);
        anyhow::ensure!(response.len() <= 8192, "oversized handoff reply");
        if response.contains(&b'\n') {
            return Ok(String::from_utf8(response)?);
        }
    }
}

/// A socket timeout that could not be set because the daemon already closed
/// its end. macOS reports that as EINVAL from `setsockopt`; the write or
/// read that follows then reports the close as what it is, instead of the
/// handoff failing with "Invalid argument". The timeouts passed here are
/// never zero, so EINVAL has no other cause.
#[cfg(unix)]
fn peer_may_have_closed(result: std::io::Result<()>) -> std::io::Result<()> {
    match result {
        Err(error) if error.raw_os_error() == Some(libc::EINVAL) => Ok(()),
        other => other,
    }
}

#[cfg(windows)]
use send_handoff_windows as send_handoff;

#[cfg(windows)]
fn send_handoff_windows(
    socket: &Path,
    request: &PublishCcRequest,
    budget: Duration,
) -> Result<String> {
    crate::daemon::send_request_with_timeout(socket, &publish_request(request), budget)
}

/// The request a hand-off travels in: a rustc compile's own, so a daemon
/// that predates it refuses it rather than storing it as a C/C++ object.
fn publish_request(request: &PublishCcRequest) -> crate::daemon::Request {
    if request.rustc.is_some() {
        crate::daemon::Request::PublishRustc(Box::new(request.clone()))
    } else {
        crate::daemon::Request::PublishCc(Box::new(request.clone()))
    }
}

/// Snapshot `files` (each `(source, store_name)`) into the handoff directory
/// so they outlive the wrapper. Returns the daemon-visible list; on any
/// failure the snapshots made so far are removed and the error is returned,
/// leaving the wrapper to publish from its own staging as before.
pub(crate) fn snapshot_for_handoff(
    config: &Config,
    files: &[(PathBuf, String)],
) -> Result<Vec<HandoffFile>> {
    snapshot_into(config, CC_BATCH_PREFIX, files)
}

/// Link the blobs a rustc put staged (`(blob path, store name)`) into a
/// request directory for the daemon, when the index was too busy to register
/// them ([`RustcPublish::staged`]). The links keep each blob's inode for the
/// daemon whatever happens to the blob's path; nothing is copied or hashed.
pub(crate) fn snapshot_staged_blobs(
    config: &Config,
    blobs: &[(PathBuf, String)],
) -> Result<Vec<HandoffFile>> {
    snapshot_into(config, RUSTC_BATCH_PREFIX, blobs)
}

/// Request directories of C/C++ hand-offs, and of the daemon's own links.
const CC_BATCH_PREFIX: &str = "cc-";
/// Request directories of rustc hand-offs.
const RUSTC_BATCH_PREFIX: &str = "rs-";

fn snapshot_into(
    config: &Config,
    prefix: &str,
    files: &[(PathBuf, String)],
) -> Result<Vec<HandoffFile>> {
    let _trace = crate::phase_trace::phase("handoff_snapshot");
    let dir = handoff_dir(config);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating handoff directory {}", dir.display()))?;
    // Each request has its own directory. PID-based names can collide with
    // a previous request still queued in the daemon, or with a reused PID.
    let batch = tempfile::Builder::new().prefix(prefix).tempdir_in(&dir)?;
    // Temp dirs are 0700: in a store shared through a group, another
    // account's staging sweep must be able to clear a leftover one.
    kache_fs::share_in_group_store(batch.path());
    let mut snapshots = Vec::with_capacity(files.len());
    for (index, (source, store_name)) in files.iter().enumerate() {
        let target = batch
            .path()
            .join(format!("{index}-{}", handoff_file_name(store_name)));
        // A link shares the source's inode: C/C++ sources are private
        // staging files, and a rustc blob's bytes are checked against its
        // digest before the daemon registers it (`check_staged_handed_off`).
        if std::fs::hard_link(source, &target).is_err() {
            std::fs::copy(source, &target)
                .with_context(|| format!("snapshotting {} for the daemon", source.display()))?;
        }
        snapshots.push(HandoffFile {
            path: target.to_string_lossy().into_owned(),
            store_name: store_name.clone(),
        });
    }
    let _ = batch.keep();
    Ok(snapshots)
}

/// A store name flattened to one path component.
fn handoff_file_name(store_name: &str) -> String {
    store_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// What [`sweep_orphaned_handoffs`] reclaimed.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HandoffSweep {
    pub(crate) removed: usize,
    pub(crate) bytes_reclaimed: u64,
}

/// Whether a request directory whose newest entry changed at `newest` has
/// outlived every legitimate request.
fn handoff_is_abandoned(
    newest: std::time::SystemTime,
    now: std::time::SystemTime,
    grace: Duration,
) -> bool {
    now.duration_since(newest).is_ok_and(|age| age >= grace)
}

/// The latest mtime of `dir` and its entries, without following links. `None`
/// when anything cannot be read, so an unreadable request is left alone.
fn newest_mtime(dir: &Path) -> Option<(std::time::SystemTime, u64)> {
    let mut newest = std::fs::symlink_metadata(dir).ok()?.modified().ok()?;
    let mut bytes = 0;
    for entry in std::fs::read_dir(dir).ok()? {
        let meta = std::fs::symlink_metadata(entry.ok()?.path()).ok()?;
        newest = newest.max(meta.modified().ok()?);
        bytes += meta.len();
    }
    Some((newest, bytes))
}

/// Remove request directories a crash left under the handoff directory.
///
/// A request directory holds a wrapper's snapshots and receipt until the
/// daemon has published them, which takes milliseconds from a bounded queue.
/// One whose newest entry is older than `grace` belongs to no live request:
/// the daemon that accepted it died, or the wrapper died before handing it
/// over. The store's own staging sweep only looks at files and so never
/// reached these. Only `cc-` and `rs-` directories directly under the handoff directory
/// are considered, a link is never followed, and nothing else in the store is
/// walked.
pub(crate) fn sweep_orphaned_handoffs(config: &Config, grace: Duration) -> HandoffSweep {
    let mut sweep = HandoffSweep::default();
    let Ok(entries) = std::fs::read_dir(handoff_dir(config)) else {
        return sweep;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let is_request = (name.starts_with(CC_BATCH_PREFIX)
            || name.starts_with(RUSTC_BATCH_PREFIX))
            && std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir());
        if !is_request {
            continue;
        }
        let Some((newest, bytes)) = newest_mtime(&path) else {
            continue;
        };
        if handoff_is_abandoned(newest, now, grace) && std::fs::remove_dir_all(&path).is_ok() {
            sweep.removed += 1;
            sweep.bytes_reclaimed += bytes;
        }
    }
    sweep
}

pub(crate) fn remove_handoff_files(files: &[HandoffFile]) {
    for file in files {
        let _ = std::fs::remove_file(&file.path);
        if let Some(parent) = Path::new(&file.path).parent() {
            // Only empty request directories are removed; other snapshots
            // in the batch keep the directory alive until their turn.
            let _ = std::fs::remove_dir(parent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_batch_waits_once_more_then_gives_up() {
        let second = Duration::from_secs(1);
        assert_eq!(after_busy(BATCH_LOCK_PATIENCE - second, false), AfterBusy::AskAgain);
        assert_eq!(after_busy(BATCH_LOCK_PATIENCE, false), AfterBusy::WaitOnceMore);
        assert_eq!(after_busy(BATCH_LOCK_PATIENCE, true), AfterBusy::AskAgain);
        assert_eq!(after_busy(BATCH_LOCK_GIVE_UP - second, true), AfterBusy::AskAgain);
        assert_eq!(after_busy(BATCH_LOCK_GIVE_UP, true), AfterBusy::GiveUp);
        // A wait that never got to say so (one long attempt) still ends.
        assert_eq!(after_busy(BATCH_LOCK_GIVE_UP, false), AfterBusy::GiveUp);
    }

    #[test]
    fn a_request_is_abandoned_exactly_one_grace_after_its_last_change() {
        let now = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let grace = Duration::from_secs(3600);
        assert!(!handoff_is_abandoned(now, now, grace));
        // One millisecond, not one nanosecond: Windows keeps SystemTime in
        // 100 ns steps and would round a nanosecond away.
        assert!(!handoff_is_abandoned(
            now - grace + Duration::from_millis(1),
            now,
            grace
        ));
        assert!(handoff_is_abandoned(now - grace, now, grace));
        // An entry dated after the clock (a skewed filesystem) is kept.
        assert!(!handoff_is_abandoned(
            now + Duration::from_secs(1),
            now,
            grace
        ));
    }

    #[test]
    fn the_handoff_sweep_reclaims_only_old_request_directories() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let root = handoff_dir(&config);
        let request = |name: &str| {
            let path = root.join(name);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("0-foo.o"), b"object").unwrap();
            std::fs::write(path.join("accepted"), b"").unwrap();
            path
        };
        let hours_ago = filetime::FileTime::from_system_time(
            std::time::SystemTime::now() - Duration::from_secs(2 * 3600),
        );
        let age = |path: &Path| {
            for entry in std::fs::read_dir(path).unwrap() {
                filetime::set_file_mtime(entry.unwrap().path(), hours_ago).unwrap();
            }
            filetime::set_file_mtime(path, hours_ago).unwrap();
        };

        let abandoned = request("cc-dead");
        age(&abandoned);
        let live = request("cc-live");
        // Old directory, but one file is new: a request still being written.
        let mixed = request("cc-mixed");
        age(&mixed);
        std::fs::write(mixed.join("1-bar.o"), b"new").unwrap();
        // Not a request directory, however old.
        let other = request("keep-me");
        age(&other);
        let stray = root.join("cc-file");
        std::fs::write(&stray, b"x").unwrap();
        filetime::set_file_mtime(&stray, hours_ago).unwrap();

        let sweep = sweep_orphaned_handoffs(&config, Duration::from_secs(3600));

        assert_eq!(sweep.removed, 1, "{sweep:?}");
        assert_eq!(sweep.bytes_reclaimed, b"object".len() as u64);
        assert!(!abandoned.exists());
        assert!(live.exists());
        assert!(mixed.exists());
        assert!(other.exists());
        assert!(stray.exists());
    }

    #[cfg(unix)]
    #[test]
    fn the_handoff_sweep_never_follows_a_link_out_of_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let root = handoff_dir(&config);
        std::fs::create_dir_all(&root).unwrap();
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("precious"), b"keep").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("cc-link")).unwrap();
        let old = filetime::FileTime::from_unix_time(1_000_000_000, 0);
        filetime::set_symlink_file_times(root.join("cc-link"), old, old).unwrap();

        let sweep = sweep_orphaned_handoffs(&config, Duration::from_secs(3600));

        assert_eq!(sweep.removed, 0);
        assert!(outside.join("precious").exists());
    }

    #[test]
    fn handoff_paths_must_sit_under_the_store_handoff_dir() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let inside = handoff_dir(&config).join("1-0-foo.o");
        assert!(handoff_path_is_owned(&config, &inside));
        assert!(!handoff_path_is_owned(&config, Path::new("foo.o")));
        assert!(!handoff_path_is_owned(
            &config,
            &dir.path().join("elsewhere.o")
        ));
        let escaping = handoff_dir(&config).join("..").join("..").join("index.db");
        assert!(!handoff_path_is_owned(&config, &escaping));
    }

    #[test]
    fn snapshots_land_in_the_handoff_dir_and_are_removed_together_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let good = dir.path().join("a.o");
        std::fs::write(&good, b"object").unwrap();
        let snapshots =
            snapshot_for_handoff(&config, &[(good.clone(), "a.o".to_string())]).unwrap();
        assert_eq!(snapshots.len(), 1);
        let path = Path::new(&snapshots[0].path);
        assert!(handoff_path_is_owned(&config, path));
        assert_eq!(std::fs::read(path).unwrap(), b"object");
        assert!(
            path.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .ends_with("0-a.o")
        );

        let missing = dir.path().join("missing.o");
        let error = snapshot_for_handoff(
            &config,
            &[
                (good.clone(), "a.o".to_string()),
                (missing, "sub/dir/b.o".to_string()),
            ],
        )
        .unwrap_err();
        assert!(error.to_string().contains("missing.o"), "{error:#}");
        let leftovers: Vec<_> = std::fs::read_dir(handoff_dir(&config))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name != path.parent().unwrap().file_name().unwrap())
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        assert_eq!(std::fs::read(path).unwrap(), b"object");
        remove_handoff_files(&snapshots);
        assert!(!path.exists());
    }

    #[test]
    fn store_names_flatten_to_one_component() {
        assert_eq!(handoff_file_name("foo.o"), "foo.o");
        assert_eq!(handoff_file_name("sub/dir/foo.d"), "sub_dir_foo.d");
        assert_eq!(handoff_file_name("../x"), ".._x");
        assert_eq!(handoff_file_name("lib-a_b.o"), "lib-a_b.o");
    }

    fn handoff_request(config: &Config, key: &str, dir: &Path) -> PublishCcRequest {
        let object = dir.join("a.o");
        std::fs::write(&object, b"object bytes").unwrap();
        let files = snapshot_for_handoff(config, &[(object, "a.o".to_string())]).unwrap();
        PublishCcRequest {
            client_epoch: 0,
            client_version: None,
            cache_key: key.to_string(),
            crate_name: "a.c".to_string(),
            target: "x86_64".to_string(),
            files,
            stdout: String::new(),
            stderr: "warning: w\n".to_string(),
            compile_time_ms: 7,
            publishes_to_remote: false,
            event: crate::events::BuildEvent::new_for_test("a.c", EventResult::Miss),
            memo: None,
            rustc: None,
        }
    }

    fn key(label: &str) -> String {
        blake3::hash(label.as_bytes()).to_hex().to_string()
    }

    /// A read-only daemon stores every C/C++ compile handed to it and queues
    /// none for upload. Only a writable client marks its compile for the
    /// remote, so only that skip warns.
    #[test]
    fn a_read_only_daemon_warns_only_about_a_writable_clients_compile() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = crate::test_support::test_config(dir.path().join("cache"));
        config.remote = Some(crate::config::RemoteConfig::test_s3("bucket", "prefix"));
        config.remote_readonly = true;
        config.auto_gc = false;
        let store = Store::open(&config).unwrap();
        for (label, writable_client) in [("read-only client", false), ("writable client", true)] {
            let daemon = Arc::new(Daemon::new(config.clone()));
            let mut request = handoff_request(&config, &key(label), dir.path());
            request.publishes_to_remote = writable_client;
            let cache_key = request.cache_key.clone();
            let BuildClaim::Acquired(lock) = store.claim_build(&cache_key).unwrap() else {
                panic!("fresh key");
            };
            publish_one(
                &daemon,
                &config,
                &store,
                PublishJob {
                    request,
                    owns_event: true,
                    _lock: lock,
                    _unit: None,
                },
            );
            assert!(store.get(&cache_key).unwrap().is_some(), "{label}: stored");
            assert_eq!(
                daemon.readonly_skip_warned_at().is_some(),
                writable_client,
                "{label}"
            );
        }
        let queued = std::fs::read_dir(config.upload_spool_dir()).map_or(0, Iterator::count);
        assert_eq!(queued, 0, "nothing is queued for upload");
    }

    /// The worker stores what the handler accepted: the entry is committed
    /// under the key, the event carries the daemon's store fields, and the
    /// snapshots are gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_accepted_handoff_is_stored_logged_and_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let daemon = Arc::new(Daemon::new(config.clone()));
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        daemon.publish_queue().set_sender(tx);
        let worker = spawn_publish_worker(Arc::clone(&daemon), rx).unwrap();
        let mut request = handoff_request(&config, &key("accepted"), dir.path());
        let _request_receipt = HandoffReceipt::new(&request).unwrap();
        let header = dir.path().join("a.h");
        std::fs::write(&header, b"#define A 1\n").unwrap();
        let fingerprint = crate::cache_key::FileFingerprint::from_path(&header).unwrap();
        let settled = crate::cache_key::CcPreprocessMemoInput {
            name: "a.h".to_string(),
            observed_ns: fingerprint.mtime_ns.max(fingerprint.ctime_ns)
                + crate::cache_key::HASH_SETTLE_NS,
            fingerprint,
            content: "c".repeat(64),
            mapped: "d".repeat(64),
        };
        // From a wrapper that sends no observation time.
        let unobserved = crate::cache_key::CcPreprocessMemoInput {
            name: "b.h".to_string(),
            observed_ns: 0,
            ..settled.clone()
        };
        let memo = CcMemoHandoff {
            memo_key: "m".repeat(64),
            preprocessed_hash: "p".repeat(64),
            inputs: vec![
                memo_input_for_wire(&settled),
                memo_input_for_wire(&unobserved),
            ],
        };
        request.memo = Some(memo.clone());
        request.event.schema = 26;
        request.event.rebuilt_package = Some("native-package".into());
        request.event.rebuilt_fingerprint = Some(request.cache_key.clone());
        request.event.rebuilt_path = Some("/actual/compiler/a.o".into());
        request.event.rebuilt_paths =
            vec!["/actual/compiler/a.o".into(), "/actual/compiler/a.d".into()];
        let snapshot = PathBuf::from(&request.files[0].path);
        let response = daemon.handle_publish_cc(request.clone()).await;
        assert!(response.ok, "{:?}", response.error);
        daemon.publish_queue().close();
        tokio::time::timeout(Duration::from_secs(10), worker)
            .await
            .expect("closing the queue lets the worker drain and exit")
            .unwrap();

        let store = Store::open(&config).unwrap();
        let meta = store
            .get(&request.cache_key)
            .unwrap()
            .expect("entry committed");
        assert_eq!(meta.files.len(), 1);
        assert_eq!(meta.files[0].name, "a.o");
        assert_eq!(meta.stderr, "warning: w\n");
        let recorded = store
            .file_hash_cache()
            .get_cc_preprocess_memo(&memo.memo_key)
            .unwrap()
            .expect("the memo is recorded with the entry");
        assert_eq!(recorded.preprocessed_hash, memo.preprocessed_hash);
        assert_eq!(recorded.inputs.len(), 2);
        assert_eq!(
            recorded.inputs[0],
            crate::cache_key::CcPreprocessMemoInput {
                observed_ns: 0,
                ..settled
            }
        );
        assert_eq!(recorded.inputs[1].content, unobserved.content);
        assert_ne!(
            recorded.inputs[1].fingerprint, unobserved.fingerprint,
            "a stamp with no observation time is not recorded"
        );
        assert!(
            !snapshot.exists(),
            "the daemon removes the snapshot after the put"
        );
        let events = std::fs::read_to_string(config.event_log_path()).unwrap();
        let event: BuildEvent = serde_json::from_str(events.lines().last().unwrap()).unwrap();
        assert!(event.store_handed_off);
        assert_eq!(event.schema, 26);
        assert_eq!(event.rebuilt_package, request.event.rebuilt_package);
        assert_eq!(event.rebuilt_fingerprint, request.event.rebuilt_fingerprint);
        assert_eq!(event.rebuilt_path, request.event.rebuilt_path);
        assert_eq!(event.rebuilt_paths, request.event.rebuilt_paths);
        assert_eq!(event.result, EventResult::Miss);
        assert_eq!(event.store_new_blobs, 1);
        assert_eq!(
            event.output_digests,
            [crate::events::OutputDigest::new(
                "a.o",
                meta.files[0].size,
                &meta.files[0].hash
            )],
            "the daemon's event names the blob its put stored"
        );
        assert!(event.store_error.is_empty());
        // The put's bytes are charged to the event, however they landed.
        assert!(
            event.store_reflinked_bytes + event.store_hardlinked_bytes + event.store_copied_bytes
                > 0,
            "{event:?}"
        );
    }

    /// Run blocking publication fixtures in a child that can be killed and
    /// reaped if persistence outlives an async timeout or runtime teardown.
    /// Return its root inside the child, or None after checking its result.
    fn publish_fixture_child_root(test_name: &str, root_env: &str) -> Option<PathBuf> {
        let Some(root) = std::env::var_os(root_env) else {
            // A stuck publish_one owns a blocking task that runtime teardown
            // cannot cancel. Keep the worker in a process we can kill and reap.
            let dir = tempfile::tempdir().unwrap();
            let log_path = dir.path().join("publisher.log");
            let log = std::fs::File::create(&log_path).unwrap();
            struct FixtureChild(std::process::Child);
            impl Drop for FixtureChild {
                fn drop(&mut self) {
                    if !matches!(self.0.try_wait(), Ok(Some(_))) {
                        let _ = self.0.kill();
                    }
                    let _ = self.0.wait();
                }
            }
            let mut child = FixtureChild(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
                    .env(root_env, dir.path())
                    .current_dir(dir.path())
                    .stdout(log.try_clone().unwrap())
                    .stderr(log)
                    .spawn()
                    .unwrap(),
            );
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            loop {
                match child.0.try_wait() {
                    Ok(Some(status)) => {
                        child.0.wait().unwrap();
                        let log = std::fs::read(&log_path).unwrap();
                        let log = String::from_utf8_lossy(&log);
                        assert!(
                            status.success(),
                            "remote publish fixture failed: {status}\n{log}"
                        );
                        assert_eq!(
                            std::fs::read(dir.path().join("publisher-complete")).unwrap(),
                            b"ok",
                            "the child must finish the upload assertions"
                        );
                        return None;
                    }
                    Ok(None) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    result => {
                        let killed = child.0.kill();
                        let waited = child.0.wait();
                        let log = std::fs::read(&log_path).unwrap_or_default();
                        let log = String::from_utf8_lossy(&log);
                        panic!(
                            "remote publish fixture did not finish: {result:?}; \
                             kill: {killed:?}; wait: {waited:?}\n{log}"
                        );
                    }
                }
            }
        };
        Some(PathBuf::from(root))
    }

    /// Only an entry the wrapper marked for the remote is queued for upload,
    /// even when a remote is configured.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_an_entry_marked_for_the_remote_is_queued_for_upload() {
        let Some(dir) = publish_fixture_child_root(
            "daemon_publish::tests::only_an_entry_marked_for_the_remote_is_queued_for_upload",
            "KACHE_TEST_REMOTE_PUBLISH_ROOT",
        ) else {
            return;
        };
        let mut config = crate::test_support::test_config(dir.join("cache"));
        config.remote = Some(crate::config::RemoteConfig::test_s3("bucket", "artifacts"));
        let daemon = Arc::new(Daemon::new(config.clone()));
        let (upload_tx, mut uploads) = tokio::sync::mpsc::unbounded_channel();
        daemon.set_upload_tx(upload_tx);
        for (label, publishes_to_remote) in [("local-only", false), ("shared", true)] {
            let mut request = handoff_request(&config, &key(label), &dir);
            request.publishes_to_remote = publishes_to_remote;
            let (daemon, config) = (Arc::clone(&daemon), config.clone());
            tokio::task::spawn_blocking(move || {
                let store = Store::open(&config).unwrap();
                let BuildClaim::Acquired(lock) = store.claim_build(&request.cache_key).unwrap()
                else {
                    panic!("fresh key");
                };
                publish_one(
                    &daemon,
                    &config,
                    &store,
                    PublishJob {
                        request,
                        owns_event: true,
                        _lock: lock,
                        _unit: None,
                    },
                );
            })
            .await
            .unwrap();
        }
        let queued = uploads.try_recv().expect("the shared entry is queued");
        assert_eq!(queued.key, key("shared"));
        assert!(uploads.try_recv().is_err(), "the local-only entry is not");
        std::fs::write(dir.join("publisher-complete"), b"ok").unwrap();
    }

    /// The wrapper's side and the daemon's connection handler, over a real
    /// socket: the request reaches the publish queue, the wrapper sees its
    /// receipt accepted, and a wrapper built after the daemon starts its
    /// restart like any other request would.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_handoff_over_the_socket_reaches_the_publish_queue() {
        use interprocess::local_socket::traits::tokio::Listener as _;
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let daemon = Arc::new(Daemon::new(config.clone()));
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        daemon.publish_queue().set_sender(tx);
        let socket = config.socket_path();
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = crate::transport::ListenerOptions::new()
            .name(crate::transport::socket_name(&socket).unwrap())
            .create_tokio()
            .unwrap();
        let lifecycle = Arc::new(kunobi_daemon::Lifecycle::default());
        let server = {
            let (daemon, lifecycle) = (Arc::clone(&daemon), Arc::clone(&lifecycle));
            tokio::spawn(async move {
                let stream = listener.accept().await.unwrap();
                crate::daemon::handle_connection(stream, &daemon, &lifecycle).await
            })
        };
        let mut request = handoff_request(&config, &key("socket"), dir.path());
        request.client_epoch = 0;
        request.client_version = Some("999.0.0".into());
        let outcome = {
            let (config, request) = (config.clone(), request.clone());
            tokio::task::spawn_blocking(move || {
                hand_off_cc_publish_within(&config, &request, Duration::from_secs(10))
            })
            .await
            .unwrap()
        };
        assert_eq!(outcome, Handoff::Accepted);
        let job = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("the accepted job is queued")
            .unwrap();
        assert_eq!(job.request.cache_key, request.cache_key);
        drop(job);
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("the handler ends with the connection")
            .unwrap()
            .unwrap();
        assert!(
            !lifecycle.accepting_calls(),
            "a newer wrapper drains the daemon"
        );
    }

    /// A staged rustc hand-off whose file list disagrees with its links or
    /// digests is refused before the key is taken, and leaves the wrapper to
    /// register the entry itself.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_staged_rustc_handoff_with_mismatched_files_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let daemon = Arc::new(Daemon::new(config.clone()));
        let (tx, _rx) = tokio::sync::mpsc::channel(4);
        daemon.publish_queue().set_sender(tx);
        let store = Store::open(&config).unwrap();
        let hash = blake3::hash(b"object bytes").to_hex().to_string();
        let staged_request = |file_hash: &str, name: &str| {
            let mut request = handoff_request(&config, &key(name), dir.path());
            request.rustc = Some(RustcPublish {
                crate_types: vec!["lib".to_string()],
                features: Vec::new(),
                profile: "dev".to_string(),
                outputs: vec![RustcOutput {
                    hash: hash.clone(),
                    output: None,
                    redated: false,
                }],
                unit: None,
                registry_package: None,
                rustc_version: None,
                prestage: Vec::new(),
                staged: Some(StagedPublish {
                    files: vec![crate::store::CachedFile {
                        name: name.to_string(),
                        size: 12,
                        hash: file_hash.to_string(),
                        executable: false,
                    }],
                    output_blobs: 1,
                    duplicate_blobs: 0,
                    new_blobs: 1,
                }),
            });
            request
        };
        for request in [
            // Another digest than the output's.
            staged_request(&"0".repeat(64), "a.o"),
            // Another store name than the link's.
            staged_request(&hash, "b.o"),
        ] {
            let _receipt = HandoffReceipt::new(&request).unwrap();
            let response = daemon.handle_publish_rustc(request.clone()).await;
            assert!(!response.ok);
            assert!(
                response.error.as_deref().unwrap().contains("do not match"),
                "{:?}",
                response.error
            );
            assert!(matches!(
                store.claim_build(&request.cache_key).unwrap(),
                BuildClaim::Acquired(_)
            ));
        }
    }

    /// A staged rustc entry's files are links the wrapper made to its blobs:
    /// accepted, the job takes those very links, with nothing linked again
    /// before the answer. A wrapper that cancelled first keeps them, and the
    /// key is left for it to take back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_staged_rustc_handoff_takes_the_wrappers_links_as_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let daemon = Arc::new(Daemon::new(config.clone()));
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        daemon.publish_queue().set_sender(tx);
        let store = Store::open(&config).unwrap();
        let hash = blake3::hash(b"object bytes").to_hex().to_string();
        let staged_request = |label: &str| {
            let mut request = handoff_request(&config, &key(label), dir.path());
            request.rustc = Some(RustcPublish {
                crate_types: vec!["lib".to_string()],
                features: Vec::new(),
                profile: "dev".to_string(),
                outputs: vec![RustcOutput {
                    hash: hash.clone(),
                    output: None,
                    redated: false,
                }],
                unit: None,
                registry_package: None,
                rustc_version: None,
                prestage: Vec::new(),
                staged: Some(StagedPublish {
                    files: vec![crate::store::CachedFile {
                        name: "a.o".to_string(),
                        size: 12,
                        hash: hash.clone(),
                        executable: false,
                    }],
                    output_blobs: 1,
                    duplicate_blobs: 0,
                    new_blobs: 1,
                }),
            });
            request
        };

        let request = staged_request("taken");
        let receipt = HandoffReceipt::new(&request).unwrap();
        let response = daemon.handle_publish_rustc(request.clone()).await;
        assert!(response.ok, "{response:?}");
        let job = rx.try_recv().expect("queued");
        assert_eq!(job.request.files, request.files, "the wrapper's own links");
        assert_eq!(
            finish_handoff(&receipt, Ok(String::new())),
            Handoff::Accepted
        );
        drop(receipt);
        assert_eq!(
            std::fs::read(&job.request.files[0].path).unwrap(),
            b"object bytes"
        );
        assert_eq!(
            std::fs::read_dir(handoff_dir(&config)).unwrap().count(),
            1,
            "no second request directory"
        );
        drop(job);

        let request = staged_request("withdrawn");
        let receipt = HandoffReceipt::new(&request).unwrap();
        assert!(matches!(
            finish_handoff(&receipt, Err(anyhow::anyhow!("timed out"))),
            Handoff::Declined(_)
        ));
        let response = daemon.handle_publish_rustc(request.clone()).await;
        assert!(!response.ok);
        assert!(refusal_is_routine(response.error.as_deref().unwrap()));
        assert!(rx.try_recv().is_err(), "nothing queued");
        assert!(Path::new(&request.files[0].path).exists(), "the wrapper's");
        assert!(matches!(
            store.claim_build(&request.cache_key).unwrap(),
            BuildClaim::Acquired(_)
        ));
    }

    /// Refusals never take the key: a full queue, a foreign path, a key a
    /// peer holds, and an invalid key all leave the wrapper to publish.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refusals_leave_the_key_free_and_the_snapshots_alone() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let daemon = Arc::new(Daemon::new(config.clone()));
        let store = Store::open(&config).unwrap();

        // No sender yet: closed.
        let request = handoff_request(&config, &key("closed"), dir.path());
        let _request_receipt = HandoffReceipt::new(&request).unwrap();
        let response = daemon.handle_publish_cc(request.clone()).await;
        assert!(!response.ok);
        assert!(response.error.unwrap().contains("queue closed"));
        assert!(Path::new(&request.files[0].path).exists());
        assert!(matches!(
            store.claim_build(&request.cache_key).unwrap(),
            BuildClaim::Acquired(_)
        ));

        // A queue of one: the second hand-off finds it full.
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        daemon.publish_queue().set_sender(tx);
        let first = handoff_request(&config, &key("first"), dir.path());
        let _first_receipt = HandoffReceipt::new(&first).unwrap();
        assert!(daemon.handle_publish_cc(first.clone()).await.ok);
        let second = handoff_request(&config, &key("second"), dir.path());
        let _second_receipt = HandoffReceipt::new(&second).unwrap();
        let response = daemon.handle_publish_cc(second.clone()).await;
        assert!(!response.ok);
        assert!(response.error.unwrap().contains("queue full"));
        assert!(matches!(
            store.claim_build(&second.cache_key).unwrap(),
            BuildClaim::Acquired(_)
        ));
        // The accepted one holds its key until the worker is done with it.
        assert!(matches!(
            store.claim_build(&first.cache_key).unwrap(),
            BuildClaim::Contended
        ));
        let job = rx.recv().await.unwrap();
        drop(job);
        assert!(matches!(
            store.claim_build(&first.cache_key).unwrap(),
            BuildClaim::Acquired(_)
        ));

        // A key a peer holds.
        let held = handoff_request(&config, &key("held"), dir.path());
        let _held_receipt = HandoffReceipt::new(&held).unwrap();
        let _peer = match store.claim_build(&held.cache_key).unwrap() {
            BuildClaim::Acquired(lock) => lock,
            _ => panic!("fresh key"),
        };
        let response = daemon.handle_publish_cc(held).await;
        assert!(!response.ok);
        assert!(response.error.unwrap().contains("contended"));

        // A file outside the handoff directory.
        let mut foreign = handoff_request(&config, &key("foreign"), dir.path());
        let _foreign_receipt = HandoffReceipt::new(&foreign).unwrap();
        foreign.files[0].path = dir.path().join("a.o").to_string_lossy().into_owned();
        let response = daemon.handle_publish_cc(foreign).await;
        assert!(!response.ok);
        assert!(response.error.unwrap().contains("outside"));

        let mut invalid = handoff_request(&config, &key("invalid"), dir.path());
        let _invalid_receipt = HandoffReceipt::new(&invalid).unwrap();
        invalid.cache_key = "nope".to_string();
        assert!(!daemon.handle_publish_cc(invalid).await.ok);
    }

    /// A C/C++ put that takes long does not hold back the staged rustc
    /// entries queued behind it: they are registered while it still runs.
    /// On 11-21 the one worker spent 86 s on 27 C/C++ puts (each waiting
    /// for a busy index) while staged rustc jobs sat queued for up to two
    /// minutes and the queue filled. Here the C/C++ object is a FIFO, so its
    /// put blocks reading it until the test writes.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_slow_cc_put_does_not_hold_back_staged_rustc_entries() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let daemon = Arc::new(Daemon::new(config.clone()));
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        daemon.publish_queue().set_sender(tx.clone());
        let worker = spawn_publish_worker(Arc::clone(&daemon), rx).unwrap();
        let store = Store::open(&config).unwrap();
        let claim = |key: &str| match store.claim_build(key).unwrap() {
            BuildClaim::Acquired(lock) => lock,
            _ => panic!("fresh key"),
        };

        let fifo = dir.path().join("slow.o");
        let path = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: `path` is a valid NUL-terminated string that outlives the
        // call; mkfifo only reads it.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let mut slow = handoff_request(&config, &key("slow cc"), dir.path());
        remove_handoff_files(&slow.files);
        slow.files = snapshot_for_handoff(&config, &[(fifo.clone(), "a.o".to_string())]).unwrap();
        tx.send(PublishJob {
            _lock: claim(&slow.cache_key),
            request: slow,
            owns_event: true,
            _unit: None,
        })
        .await
        .unwrap();

        let hash = blake3::hash(b"object bytes").to_hex().to_string();
        let mut staged = handoff_request(&config, &key("staged rustc"), dir.path());
        staged.rustc = Some(RustcPublish {
            crate_types: vec!["lib".to_string()],
            features: Vec::new(),
            profile: "dev".to_string(),
            outputs: vec![RustcOutput {
                hash: hash.clone(),
                output: None,
                redated: false,
            }],
            unit: None,
            registry_package: None,
            rustc_version: None,
            prestage: Vec::new(),
            staged: Some(StagedPublish {
                files: vec![crate::store::CachedFile {
                    name: "a.o".to_string(),
                    size: 12,
                    hash,
                    executable: false,
                }],
                output_blobs: 1,
                duplicate_blobs: 0,
                new_blobs: 1,
            }),
        });
        let staged_key = staged.cache_key.clone();
        tx.send(PublishJob {
            _lock: claim(&staged_key),
            request: staged,
            owns_event: true,
            _unit: None,
        })
        .await
        .unwrap();
        drop(tx);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut registered = false;
        while std::time::Instant::now() < deadline {
            if store.get(&staged_key).unwrap().is_some() {
                registered = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let events = |config: &Config| -> Vec<BuildEvent> {
            std::fs::read_to_string(config.event_log_path())
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };
        // The C/C++ job logs its event once its put is done (here, refused:
        // a FIFO is no regular file to keep).
        let cc_still_running = events(&config)
            .iter()
            .all(|event| event.store_error.is_empty());
        // Let the C/C++ put finish either way, so the worker can exit: feed
        // every open of the FIFO (the put may read it more than once) until
        // the worker is done.
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let writer = {
            let (fifo, stop) = (fifo.clone(), Arc::clone(&stop));
            std::thread::spawn(move || {
                use std::io::Write as _;
                use std::os::unix::fs::OpenOptionsExt as _;
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    // Without a reader the open fails at once (ENXIO).
                    if let Ok(mut pipe) = std::fs::OpenOptions::new()
                        .write(true)
                        .custom_flags(libc::O_NONBLOCK)
                        .open(&fifo)
                    {
                        let _ = pipe.write_all(b"object bytes");
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
        };
        assert!(cc_still_running, "the C/C++ put was still blocked");
        assert!(
            registered,
            "the staged rustc entry waited for the C/C++ put ahead of it"
        );
        daemon.publish_queue().close();
        tokio::time::timeout(Duration::from_secs(10), worker)
            .await
            .expect("the worker drains and exits once the C/C++ put can finish")
            .unwrap();
        stop.store(true, std::sync::atomic::Ordering::Release);
        writer.join().unwrap();
        // Both jobs are done, each with its event.
        let events = events(&config);
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(
            events
                .iter()
                .filter(|event| event.store_error.contains("neither a regular file"))
                .count(),
            1,
            "{events:?}"
        );
    }

    /// The progress a queue hands out is the one its jobs update, so the
    /// shutdown drain sees them.
    #[test]
    fn a_queue_hands_out_the_progress_its_jobs_update() {
        let queue = PublishQueue::new();
        let seen = queue.progress();
        queue.progress.accepted();
        assert_eq!(seen.pending(), 1);
        queue.progress.finished();
        assert_eq!((seen.pending(), seen.done()), (0, 1));
    }

    /// A queue that takes longer than any fixed budget to drain is still
    /// drained, as long as the worker keeps finishing jobs.
    #[tokio::test]
    async fn shutdown_waits_for_a_slow_but_moving_worker() {
        let progress = Arc::new(PublishProgress::default());
        for _ in 0..10 {
            progress.accepted();
        }
        let (done_tx, done) = tokio::sync::oneshot::channel();
        let worker = Arc::clone(&progress);
        tokio::spawn(async move {
            // Ten jobs, each slower than half the stall window: the whole
            // queue takes several stall windows, but no single gap does.
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_millis(60)).await;
                worker.finished();
            }
            let _ = done_tx.send(());
        });
        let left = drain_publications(done, &progress, Duration::from_millis(150)).await;
        assert_eq!(left, 0);
        assert_eq!(progress.done(), 10);
    }

    /// A worker that finishes nothing for the stall window is given up on,
    /// and the jobs it never reached are counted.
    #[tokio::test]
    async fn shutdown_gives_up_on_a_wedged_worker_and_counts_what_is_left() {
        let progress = Arc::new(PublishProgress::default());
        for _ in 0..3 {
            progress.accepted();
        }
        progress.finished();
        let (_done_tx, done) = tokio::sync::oneshot::channel::<()>();
        let started = std::time::Instant::now();
        let left = drain_publications(done, &progress, Duration::from_millis(100)).await;
        assert_eq!(left, 2);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// A hand-off the shutdown drain stores is still queued for upload: the
    /// upload queue closes only after the publish worker is done. The worker
    /// here starts only once shutdown has closed the publish queue, as a busy
    /// one reaches its last jobs only during the drain.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_shutdown_drain_queues_what_it_stores_for_upload() {
        let Some(dir) = publish_fixture_child_root(
            "daemon_publish::tests::the_shutdown_drain_queues_what_it_stores_for_upload",
            "KACHE_TEST_SHUTDOWN_PUBLISH_ROOT",
        ) else {
            return;
        };
        let mut config = crate::test_support::test_config(dir.join("cache"));
        config.auto_gc = false;
        config.remote = Some(crate::config::RemoteConfig {
            restore_max_size: kache_config::config::DEFAULT_RESTORE_MAX_SIZE,
            prefix: "artifacts".into(),
            backend: crate::config::RemoteBackendConfig::Filesystem(
                crate::config::FilesystemRemoteConfig {
                    root: dir.join("remote"),
                    atomic_write_dir: dir.join("remote-staging"),
                },
            ),
        });
        let daemon = Arc::new(Daemon::new(config.clone()));
        let (upload_tx, mut uploads) = tokio::sync::mpsc::unbounded_channel();
        daemon.set_upload_tx(upload_tx);
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        daemon.publish_queue().set_sender(tx);
        let mut request = handoff_request(&config, &key("drained"), &dir);
        request.publishes_to_remote = true;
        let _receipt = HandoffReceipt::new(&request).unwrap();
        assert!(daemon.handle_publish_cc(request.clone()).await.ok);

        let runtime = tokio::runtime::Handle::current();
        let (done_tx, done) = tokio::sync::oneshot::channel();
        let (start_tx, start_rx) = std::sync::mpsc::channel();
        let worker_daemon = Arc::clone(&daemon);
        let worker = std::thread::spawn(move || {
            let _runtime = runtime.enter();
            start_rx.recv().expect("shutdown releases the worker");
            run_publish_worker(worker_daemon, rx);
            let _ = done_tx.send(());
        });
        let drain = crate::daemon::drain_publications_then_close_uploads(&daemon, done);
        tokio::pin!(drain);
        // Let shutdown close publication admission before the worker can
        // publish. Poll once so the fixture needs no scheduling delay.
        std::future::poll_fn(|cx| {
            assert!(
                std::future::Future::poll(drain.as_mut(), cx).is_pending(),
                "the drain waits for the worker"
            );
            std::task::Poll::Ready(())
        })
        .await;
        assert!(
            daemon.publish_queue().sender().is_none(),
            "shutdown closes the publish queue"
        );
        start_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(30), drain)
            .await
            .expect("the drain ends once the worker exits");
        worker.join().expect("publish worker panicked");

        let store = Store::open(&config).unwrap();
        assert!(store.get(&request.cache_key).unwrap().is_some(), "stored");
        let queued = uploads
            .try_recv()
            .expect("the entry the drain stored is queued for upload");
        assert_eq!(queued.key, request.cache_key);
        assert!(
            matches!(
                uploads.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
            ),
            "the upload queue is closed after the drain"
        );
        std::fs::write(dir.join("publisher-complete"), b"ok").unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn client_cleanup_after_a_lost_reply_cannot_remove_queued_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let daemon = Arc::new(Daemon::new(config.clone()));
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        daemon.publish_queue().set_sender(tx);
        let request = handoff_request(&config, &key("lost-reply"), dir.path());
        let receipt = HandoffReceipt::new(&request).unwrap();
        assert!(daemon.handle_publish_cc(request.clone()).await.ok);
        assert_eq!(
            finish_handoff(&receipt, Err(anyhow::anyhow!("lost socket reply"))),
            Handoff::Accepted,
        );
        drop(receipt);
        // The reply is lost. The client times out, removes its snapshots,
        // and a subsequent invocation stages different bytes under its PID.
        remove_handoff_files(&request.files);
        let replacement = dir.path().join("replacement.o");
        std::fs::write(&replacement, b"different object").unwrap();
        let later = snapshot_for_handoff(&config, &[(replacement, "a.o".into())]).unwrap();
        let job = rx.recv().await.unwrap();
        assert_ne!(job.request.files, request.files);
        assert_eq!(
            std::fs::read(&job.request.files[0].path).unwrap(),
            b"object bytes"
        );
        let store = Store::open(&config).unwrap();
        publish_one(&daemon, &config, &store, job);
        assert!(store.get(&request.cache_key).unwrap().is_some());
        let events = crate::events::read_events(&config.event_log_path()).unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].store_handed_off);
        assert!(events[0].store_error.is_empty());
        assert_eq!(std::fs::read(&later[0].path).unwrap(), b"different object");
        remove_handoff_files(&later);
        assert_eq!(std::fs::read_dir(handoff_dir(&config)).unwrap().count(), 0);
    }

    /// The wrapper's 25 ms budget ran out and it removed the receipt. The
    /// daemon already holds the key, so it stores the snapshot itself. While
    /// that job is queued the wrapper's reclaim sees the key held; after the
    /// put it sees a commit and does not store a second copy.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelled_handoff_publishes_without_taking_the_wrappers_event() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let daemon = Arc::new(Daemon::new(config.clone()));
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        daemon.publish_queue().set_sender(tx);
        let request = handoff_request(&config, &key("cancelled"), dir.path());
        let receipt = HandoffReceipt::new(&request).unwrap();
        assert_eq!(
            finish_handoff(&receipt, Err(anyhow::anyhow!("timed out"))),
            Handoff::Declined("timed out".to_string()),
        );
        let response = daemon.handle_publish_cc(request.clone()).await;
        assert!(response.ok, "{response:?}");
        let progress = daemon.publish_queue().progress();
        assert_eq!(progress.pending(), 1, "a queued job is pending");
        let job = rx.try_recv().expect("the cancelled hand-off is queued");
        assert_eq!(job.request.cache_key, request.cache_key);
        assert_ne!(job.request.files, request.files);
        assert_eq!(
            std::fs::read(&job.request.files[0].path).unwrap(),
            b"object bytes"
        );
        let store = Store::open(&config).unwrap();
        assert!(matches!(
            store.claim_build(&request.cache_key).unwrap(),
            BuildClaim::Contended
        ));
        publish_one(&daemon, &config, &store, job);
        assert_eq!(progress.pending(), 0);
        assert!(store.get(&request.cache_key).unwrap().is_some());
        assert!(matches!(
            store.claim_build(&request.cache_key).unwrap(),
            BuildClaim::Committed(_)
        ));
        let events = crate::events::read_events(&config.event_log_path()).unwrap();
        assert!(
            events.is_empty(),
            "cancelling the receipt leaves event ownership with the wrapper"
        );
        crate::wrapper::write_event(&config, &request.event);
        let events = crate::events::read_events(&config.event_log_path()).unwrap();
        assert_eq!(events.len(), 1, "the compile is counted once");
        assert!(!events[0].store_handed_off);
        assert!(
            events[0].store_error.is_empty(),
            "{:?}",
            events[0].store_error
        );
        drop(receipt);
        assert_eq!(std::fs::read_dir(handoff_dir(&config)).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_receipt_rename_that_is_not_cancellation_still_frees_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let daemon = Arc::new(Daemon::new(config.clone()));
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        daemon.publish_queue().set_sender(tx);
        let request = handoff_request(&config, &key("rename-denied"), dir.path());
        let receipt = HandoffReceipt::new(&request).unwrap();
        let parent = receipt.pending.parent().unwrap();
        let original = std::fs::metadata(parent).unwrap().permissions();
        let mut readonly = original.clone();
        readonly.set_readonly(true);
        std::fs::set_permissions(parent, readonly).unwrap();
        let response = daemon.handle_publish_cc(request.clone()).await;
        std::fs::set_permissions(parent, original).unwrap();
        assert!(!response.ok, "{response:?}");
        assert!(response.error.unwrap().contains("snapshot failed"));
        assert_eq!(
            daemon.publish_queue().progress().pending(),
            0,
            "a refused hand-off is not left pending"
        );
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        let store = Store::open(&config).unwrap();
        assert!(matches!(
            store.claim_build(&request.cache_key).unwrap(),
            BuildClaim::Acquired(_)
        ));
        drop(receipt);
        remove_handoff_files(&request.files);
    }

    /// A wrapper that withdrew removed its receipt, then its files. Only
    /// that pair is routine; files missing under a live receipt still warn.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn files_gone_after_the_receipt_is_a_routine_withdrawal() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let daemon = Arc::new(Daemon::new(config.clone()));
        let (tx, mut rx) = tokio::sync::mpsc::channel(2);
        daemon.publish_queue().set_sender(tx);
        for withdrawn in [true, false] {
            let request = handoff_request(&config, &key(&format!("gone-{withdrawn}")), dir.path());
            let receipt = HandoffReceipt::new(&request).unwrap();
            if withdrawn {
                std::fs::remove_file(&receipt.pending).unwrap();
            }
            remove_handoff_files(&request.files);
            let error = daemon
                .handle_publish_cc(request.clone())
                .await
                .error
                .unwrap();
            assert_eq!(refusal_is_routine(&error), withdrawn, "{error}");
            assert_eq!(error.contains("snapshot failed"), !withdrawn, "{error}");
            let store = Store::open(&config).unwrap();
            assert!(matches!(
                store.claim_build(&request.cache_key).unwrap(),
                BuildClaim::Acquired(_)
            ));
        }
        assert!(rx.try_recv().is_err());
        assert!(!refusal_is_routine(WITHDRAWN));
        assert!(!refusal_is_routine("publish refused: queue full"));
    }

    #[test]
    fn only_a_missing_receipt_counts_as_cancellation() {
        let cancelled =
            anyhow::Error::from(std::io::Error::new(std::io::ErrorKind::NotFound, "rename"))
                .context("handoff cancelled before acceptance");
        let denied = anyhow::Error::from(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "rename",
        ))
        .context("handoff cancelled before acceptance");
        assert!(receipt_cancelled(&cancelled));
        assert!(!receipt_cancelled(&denied));
        assert!(!receipt_cancelled(&anyhow::Error::msg(
            "handoff cancelled before acceptance"
        )));
    }

    #[test]
    fn cancellation_resolves_refused_invalid_and_unclaimed_replies() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        for (reply, reason) in [
            ("{\"ok\":false,\"error\":\"queue closed\"}", "queue closed"),
            ("not json", "unreadable daemon reply"),
            ("{\"ok\":true}", "without accepting the receipt"),
        ] {
            let request = handoff_request(&config, &key(reply), dir.path());
            let receipt = HandoffReceipt::new(&request).unwrap();
            assert!(
                matches!(finish_handoff(&receipt, Ok(reply.to_string())), Handoff::Declined(message) if message.contains(reason))
            );
            assert!(!receipt.pending.exists());
            assert!(!receipt.accepted.exists());
            assert!(accept_receipt(&request).is_err());
        }
    }

    #[test]
    fn receipt_creation_never_cleans_up_an_existing_owner() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let mut request = handoff_request(&config, &key("receipt-owner"), dir.path());
        let receipt = HandoffReceipt::new(&request).unwrap();
        assert!(HandoffReceipt::new(&request).is_err());
        assert!(receipt.pending.exists());
        accept_receipt(&request).unwrap();
        assert_eq!(
            finish_handoff(&receipt, Ok("{\"ok\":true}".into())),
            Handoff::Accepted
        );
        let accepted = receipt.accepted.clone();
        drop(receipt);
        assert!(!accepted.exists());
        request.files.clear();
        assert!(HandoffReceipt::new(&request).is_err());
    }

    #[test]
    fn vanished_receipt_declines_but_failed_cancellation_does_not_race_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let request = handoff_request(&config, &key("receipt-errors"), dir.path());
        let receipt = HandoffReceipt::new(&request).unwrap();
        std::fs::remove_file(&receipt.pending).unwrap();
        assert_eq!(
            finish_handoff(&receipt, Err(anyhow::anyhow!("socket error"))),
            Handoff::Declined("handoff receipt disappeared".into())
        );
        std::fs::create_dir(&receipt.pending).unwrap();
        assert_eq!(
            finish_handoff(&receipt, Err(anyhow::anyhow!("socket error"))),
            Handoff::Accepted
        );
    }

    #[test]
    fn receipt_protocol_does_not_reach_legacy_publish_handlers() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let request = handoff_request(&config, &key("protocol"), dir.path());
        let value =
            serde_json::to_value(crate::daemon::Request::PublishCc(Box::new(request))).unwrap();
        assert!(value.get("publish_cc_v2").is_some());
        assert!(serde_json::from_value::<crate::daemon::Request>(value.clone()).is_ok());
        let legacy = serde_json::json!({"publish_cc": value["publish_cc_v2"]});
        assert!(serde_json::from_value::<crate::daemon::Request>(legacy).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn handoff_budget_covers_a_daemon_that_never_reads_the_request() {
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let socket = dir.path().join("stalled.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            done_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        });
        let mut request = handoff_request(&config, &key("stalled"), dir.path());
        request.stderr = "x".repeat(1024 * 1024);
        let start = std::time::Instant::now();
        assert!(send_handoff(&socket, &request, Duration::from_millis(500)).is_err());
        let elapsed = start.elapsed();
        // A client that gave up before connecting would leave the server
        // in `accept` for good; a connection of our own releases it.
        let _unblock = std::os::unix::net::UnixStream::connect(&socket);
        done_tx.send(()).unwrap();
        server.join().unwrap();
        assert!(elapsed < Duration::from_secs(2), "handoff took {elapsed:?}");
    }

    #[cfg(unix)]
    #[test]
    fn handoff_waits_for_a_complete_reply_and_rejects_eof() {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        for reply in [b"{\"ok\":true}\n".as_slice(), b""] {
            let socket = dir.path().join("reply.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = String::new();
                std::io::BufReader::new(&stream)
                    .read_line(&mut request)
                    .unwrap();
                assert!(request.contains("publish_cc"));
                stream.write_all(reply).unwrap();
            });
            let request = handoff_request(&config, &key("reply"), dir.path());
            let result = send_handoff(&socket, &request, Duration::from_secs(1));
            if reply.is_empty() {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("before handoff reply")
                );
            } else {
                assert_eq!(result.unwrap(), "{\"ok\":true}\n");
            }
            server.join().unwrap();
            std::fs::remove_file(socket).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_timeout_refused_by_a_closed_peer_leaves_the_close_to_the_next_read() {
        let einval = std::io::Error::from_raw_os_error(libc::EINVAL);
        assert!(peer_may_have_closed(Err(einval)).is_ok());
        let other = std::io::Error::from_raw_os_error(libc::EBADF);
        assert_eq!(
            peer_may_have_closed(Err(other)).unwrap_err().raw_os_error(),
            Some(libc::EBADF)
        );
        assert!(peer_may_have_closed(Ok(())).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn handing_off_without_a_socket_declines_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let config = crate::test_support::test_config(dir.path().join("cache"));
        let request = PublishCcRequest {
            client_epoch: 0,
            client_version: None,
            cache_key: "k".repeat(64),
            crate_name: "a.c".to_string(),
            target: String::new(),
            files: Vec::new(),
            stdout: String::new(),
            stderr: String::new(),
            compile_time_ms: 1,
            publishes_to_remote: false,
            event: crate::events::BuildEvent::new_for_test("a.c", crate::events::EventResult::Miss),
            memo: None,
            rustc: None,
        };
        let started = std::time::Instant::now();
        let outcome = hand_off_cc_publish(&config, &request);
        assert!(matches!(outcome, Handoff::Declined(reason) if reason.contains("socket")));
        assert!(started.elapsed() < Duration::from_millis(100));
    }
}
