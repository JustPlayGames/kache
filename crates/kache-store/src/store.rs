mod compile_time_backfill;

use crate::ArtifactPolicy;
use crate::blob_validation::validate_blob_metadata;
use anyhow::{Context, Result};
pub use kache_format::{CachedFile, EntryMeta};
use rusqlite::{Connection, Error as SqlError, ErrorCode, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::config::{Config, IndexMode};

/// Declarations bundled with a remote entry. Conflicting observations leave
/// this remote identity unusable without overwriting local declarations.
pub struct ImportedPrediction<'a> {
    pub identity: &'a str,
    pub schema: u32,
    pub crate_name: &'a str,
    pub json: &'a str,
}

impl ImportedPrediction<'_> {
    fn record(&self, tx: &rusqlite::Transaction<'_>) -> Result<()> {
        let cache = crate::file_hash::FileHashCache::Borrowed(tx);
        let value = match cache.get_input_prediction(self.identity)? {
            Some((schema, old)) if schema == self.schema => {
                if old == self.json || old == "null" {
                    return Ok(());
                }
                "null"
            }
            _ => self.json,
        };
        cache.put_input_prediction(self.identity, self.schema, Some(self.crate_name), value)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StorePutResult {
    pub output_blobs: u32,
    pub duplicate_blobs: u32,
    pub new_blobs: u32,
    /// Each file of the entry with the digest and size of its blob, in the
    /// entry's order: the digests staging already read, never read again.
    /// They let the event log tell which earlier put stored the same bytes.
    pub outputs: Vec<StoredOutput>,
}

/// One file a put stored: its name in the entry, its size and the digest of
/// its blob.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredOutput {
    pub name: String,
    pub size: u64,
    pub hash: String,
}

/// An entry whose remote bytes and declared artifact hashes were verified in
/// the same pass that extracted them. Construction stays inside the remote
/// transport boundary. Registration rechecks metadata, paths and lengths;
/// durability promotion verifies the bytes before clearing the pending flag.
#[derive(Debug, Clone)]
pub struct VerifiedRestoredEntry {
    pub cache_key: String,
    pub meta: EntryMeta,
}

impl StorePutResult {
    pub fn is_full_dup(&self) -> bool {
        self.output_blobs > 0 && self.duplicate_blobs == self.output_blobs
    }
}

/// Mark a blob read-only so accidental writes can't corrupt the shared,
/// content-addressed copy. Best-effort.
fn set_blob_readonly(blob: &Path) {
    let _ = set_blob_readonly_checked(blob);
}

/// Bound retained descriptors during the optimistic durability pass.
const DURABILITY_MAX_VERIFIED_HANDLES: usize = 64;

#[cfg(test)]
thread_local! {
    static DURABILITY_SYNC_OBSERVATIONS: std::cell::RefCell<Option<Vec<kache_fs::InodeId>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// Runs once, just before a lookup reads an entry's durable flag: the
    /// window in which another build can evict the entry the lookup found.
    static DURABLE_READ_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, windows))]
type DurabilityOpenHook = Box<dyn FnOnce(bool)>;

#[cfg(all(test, windows))]
thread_local! {
    static DURABILITY_OPEN_HOOK: std::cell::RefCell<Option<DurabilityOpenHook>> =
        const { std::cell::RefCell::new(None) };
}

fn sync_durability_file(file: &fs::File) -> std::io::Result<()> {
    #[cfg(test)]
    DURABILITY_SYNC_OBSERVATIONS.with(|observations| -> std::io::Result<()> {
        if let Some(observed) = observations.borrow_mut().as_mut() {
            observed.push(kache_fs::handle_identity(file)?);
        }
        Ok(())
    })?;
    file.sync_all()
}

/// Open a published file for verification and flushing through the same handle.
/// Windows needs write access for FlushFileBuffers, even on read-only blobs.
fn open_published_file(path: &Path) -> std::io::Result<fs::File> {
    #[cfg(not(windows))]
    {
        fs::File::open(path)
    }
    #[cfg(windows)]
    {
        let permissions = fs::metadata(path)?.permissions();
        #[cfg(test)]
        if let Some(hook) = DURABILITY_OPEN_HOOK.with(|slot| slot.borrow_mut().take()) {
            hook(permissions.readonly());
        }
        if permissions.readonly() {
            let mut writable = permissions.clone();
            writable.set_readonly(false);
            fs::set_permissions(path, writable)?;
        }
        let opened = fs::OpenOptions::new().read(true).write(true).open(path);
        if permissions.readonly() {
            match &opened {
                Ok(file) => file.set_permissions(permissions)?,
                Err(_) => {
                    let _ = fs::set_permissions(path, permissions);
                }
            }
        }
        opened
    }
}

fn verify_durability_file(
    path: &Path,
    cached: &CachedFile,
    sync_file: &mut impl FnMut(&fs::File) -> std::io::Result<()>,
    open_file: impl FnOnce(&Path) -> Result<fs::File>,
) -> Result<fs::File> {
    let mut file = open_file(path)?;
    let metadata = file.metadata()?;
    anyhow::ensure!(metadata.is_file(), "pending blob is not a regular file");
    anyhow::ensure!(metadata.len() == cached.size, "pending blob size changed");
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(&mut file)?;
    anyhow::ensure!(
        hasher.finalize().to_hex().as_str() == cached.hash,
        "pending blob content hash mismatch"
    );
    sync_file(&file)?;
    Ok(file)
}

/// What durability promotion keeps of a verified blob of a large entry, whose
/// handles it cannot all keep open: the inode (or file id), the size, the
/// modification time and, on Unix, the change time, taken before the blob's
/// bytes are read. Under the writer lock a blob whose fingerprint moved is
/// verified again; one that still matches is taken as the file verified. A
/// blob replaced since is another inode or, when a freed inode number is
/// reused, one changed later; one rewritten in place has a later modification
/// time. Both only to the timestamp resolution: a write in place within the
/// same tick as the blob's last change is not seen.
#[derive(Debug, PartialEq, Eq)]
struct BlobFingerprint {
    identity: kache_fs::InodeId,
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl BlobFingerprint {
    fn of_path(path: &Path) -> std::io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let identity = kache_fs::file_identity(path)?;
        let metadata = fs::metadata(path)?;
        Ok(Self {
            identity,
            len: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

/// A hardlinked ingest must not publish a writable shared inode.
fn set_blob_readonly_checked(blob: &Path) -> std::io::Result<()> {
    let meta = fs::metadata(blob)?;
    let mut perms = meta.permissions();
    perms.set_readonly(true);
    fs::set_permissions(blob, perms)?;
    // A store shared by several accounts: the group reads what we publish.
    kache_fs::share_in_group_store(blob);
    Ok(())
}

#[cfg(all(test, unix))]
thread_local! {
    /// Test-only ingest override: reproduce, on any filesystem, what a Linux
    /// CoW reflink does to a staged snapshot — independent bytes at the
    /// *umask*, not at the source's mode.
    ///
    /// CI runs on ext4, where `try_reflink` always fails and the `fs::copy`
    /// fallback carries the permission bits over. That is the blind spot #822
    /// shipped through: a mode-losing ingest is simply unobservable there, so
    /// the regression only ever appeared on a developer's btrfs/ZFS box.
    /// Forcing the emulation makes the contract testable everywhere.
    ///
    /// Thread-local rather than a process-wide flag (`link.rs`'s
    /// `WINDOWS_HARDLINK_RESTORE` is the latter, but it is a real feature
    /// switch): `cargo test` runs store tests in parallel, and one test's
    /// emulation must not leak into another's put.
    ///
    /// Unix-only: the tests that construct [`ModeDroppingIngest`] are
    /// `#[cfg(unix)]`, and Windows test builds fail `-D dead-code` otherwise.
    static FORCE_MODE_DROPPING_INGEST: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// Enable [`FORCE_MODE_DROPPING_INGEST`] for the duration of the guard.
#[cfg(all(test, unix))]
struct ModeDroppingIngest;

#[cfg(all(test, unix))]
impl ModeDroppingIngest {
    fn enable() -> Self {
        FORCE_MODE_DROPPING_INGEST.with(|forced| forced.set(true));
        Self
    }
}

#[cfg(all(test, unix))]
impl Drop for ModeDroppingIngest {
    fn drop(&mut self) {
        FORCE_MODE_DROPPING_INGEST.with(|forced| forced.set(false));
    }
}

/// Stage `source` at `tmp` the way a Linux CoW reflink would, reporting whether
/// the emulation was active at all. See [`FORCE_MODE_DROPPING_INGEST`].
#[cfg(all(test, unix))]
fn emulate_cow_reflink_ingest(source: &Path, tmp: &Path) -> Result<bool> {
    if !FORCE_MODE_DROPPING_INGEST.with(std::cell::Cell::get) {
        return Ok(false);
    }
    fs::copy(source, tmp)
        .with_context(|| format!("emulating a reflink ingest of {}", source.display()))?;
    // `try_reflink` on Linux opens the destination with `File::create` before
    // the FICLONE ioctl, so the snapshot lands at `0o666 & !umask` whatever the
    // source was. The exact value varies with the umask; the only property that
    // matters here is that it carries no `+x`.
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(tmp, fs::Permissions::from_mode(0o644))
        .with_context(|| format!("resetting the emulated staging mode on {}", tmp.display()))?;
    Ok(true)
}

#[cfg(not(all(test, unix)))]
#[inline(always)]
fn emulate_cow_reflink_ingest(_source: &Path, _tmp: &Path) -> Result<bool> {
    Ok(false)
}

// ── Hardlink-fallback reason seams (#835) ─────────────────────────────────────
//
// Same pattern as [`FORCE_MODE_DROPPING_INGEST`]: thread-local so parallel
// `cargo test` workers do not leak into each other. Production stubs are
// `None`/`false` so the real `link(2)` runs.

#[cfg(test)]
thread_local! {
    /// When set, the ingest `hard_link` attempt fails with this errno instead
    /// of calling `link(2)`, so the reason counter is observable without bind
    /// mounts.
    static INJECT_STORE_HARDLINK_ERROR: std::cell::Cell<Option<std::io::ErrorKind>> =
        const { std::cell::Cell::new(None) };
    /// When set, the ingest skips the `try_reflink` attempt (pretends CoW is
    /// unavailable) so the hardlink path is exercised even on APFS/btrfs.
    static FORCE_STORE_HARDLINK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Enable [`INJECT_STORE_HARDLINK_ERROR`] for the guard's lifetime.
#[cfg(test)]
pub(crate) struct InjectStoreHardlinkError {
    _private: (),
}

#[cfg(test)]
impl InjectStoreHardlinkError {
    pub(crate) fn enable(kind: std::io::ErrorKind) -> Self {
        INJECT_STORE_HARDLINK_ERROR.with(|slot| slot.set(Some(kind)));
        Self { _private: () }
    }
}

#[cfg(test)]
impl Drop for InjectStoreHardlinkError {
    fn drop(&mut self) {
        INJECT_STORE_HARDLINK_ERROR.with(|slot| slot.set(None));
    }
}

/// Enable [`FORCE_STORE_HARDLINK`] for the guard's lifetime: skip reflink so a
/// same-device `.rlib` put must hardlink, even on CoW filesystems.
#[cfg(test)]
pub(crate) struct ForceStoreHardlink {
    _private: (),
}

#[cfg(test)]
impl ForceStoreHardlink {
    pub(crate) fn enable() -> Self {
        FORCE_STORE_HARDLINK.with(|slot| slot.set(true));
        Self { _private: () }
    }
}

#[cfg(test)]
impl Drop for ForceStoreHardlink {
    fn drop(&mut self) {
        FORCE_STORE_HARDLINK.with(|slot| slot.set(false));
    }
}

#[cfg(test)]
fn injected_store_hardlink_error() -> Option<std::io::ErrorKind> {
    INJECT_STORE_HARDLINK_ERROR.with(|slot| slot.get())
}

#[cfg(not(test))]
#[inline(always)]
fn injected_store_hardlink_error() -> Option<std::io::ErrorKind> {
    None
}

fn force_store_hardlink() -> bool {
    #[cfg(test)]
    {
        FORCE_STORE_HARDLINK.with(|slot| slot.get())
    }
    #[cfg(not(test))]
    {
        false
    }
}

fn should_try_store_reflink(force_hardlink: bool) -> bool {
    !force_hardlink
}

fn allow_store_hardlink(allow_hardlink: bool, is_regular_file: bool) -> bool {
    allow_hardlink && is_regular_file
}

/// Attempt the ingest `link(2)`, honouring the test-only error seam. Returns
/// the io error on failure so callers classify it instead of swallowing it.
fn try_store_hard_link(source: &Path, tmp: &Path) -> std::io::Result<()> {
    if let Some(kind) = injected_store_hardlink_error() {
        return Err(std::io::Error::new(
            kind,
            "injected ingest hardlink failure",
        ));
    }
    fs::hard_link(source, tmp)
}

/// Is `name` exactly a content-blob filename: 64 lowercase hex chars (a
/// blake3 digest)? Used by the orphan sweep so it only ever unlinks files
/// that look like a blob — never an in-progress temp (`.{hash}.{pid}.{n}.tmp`)
/// or any stray file.
fn is_blob_hash_name(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

/// Whether the file at a blob's address holds a blob `size` bytes long. A
/// file of another size does not hold the bytes its name is the digest of:
/// a write cut short by a crash before a deferred flush leaves an empty file
/// under a full blob's name (the 2026-12-05 power loss left 64).
fn blob_in_place(blob: &Path, size: u64) -> bool {
    fs::metadata(blob).is_ok_and(|meta| meta.is_file() && meta.len() == size)
}

/// Make a file at a blob's address that is not its blob ([`blob_in_place`]
/// said no) replaceable by a rename: Windows refuses to rename over a
/// read-only file, Unix does not ask. Best effort; a rename that still
/// fails reports as it would have.
fn replacing_foreign_blob(blob: &Path, size: u64) {
    let Ok(meta) = fs::metadata(blob) else {
        return;
    };
    if !meta.is_file() {
        return;
    }
    tracing::warn!(
        "blob {} is {} bytes, not the {size} its bytes take; replacing it",
        blob.display(),
        meta.len()
    );
    #[cfg(windows)]
    {
        let mut perms = meta.permissions();
        perms.set_readonly(false);
        let _ = fs::set_permissions(blob, perms);
    }
}

/// Best-effort unlink of a blob file (on Windows, clears read-only first).
///
/// Unix unlinks a read-only file as it does any other, and the mode belongs
/// to the inode: a blob that shares one with a build output (a hardlink
/// ingest or restore) would leave that output writable for everyone.
fn unlink_blob(blob: &Path) {
    if blob.exists() {
        #[cfg(windows)]
        if let Ok(meta) = fs::metadata(blob) {
            let mut perms = meta.permissions();
            perms.set_readonly(false);
            let _ = fs::set_permissions(blob, perms);
        }
        if fs::remove_file(blob).is_err() && blob.exists() {
            // Removal can fail transiently on Windows (sharing violation /
            // delete-pending). The surviving blob may share an inode with a
            // live build output (insert/restore hardlinks), so re-arm the
            // read-only guard rather than leaving a writable blob behind.
            set_blob_readonly(blob);
        }
    }
}

/// Where a put's source files come from.
#[derive(Clone, Copy)]
enum PutSources<'a> {
    /// The compiler's own outputs, which may share an inode with their blobs
    /// and are memoised once stored.
    Outputs,
    /// Disposable C/C++ staging files: never hardlinked, never memoised.
    Independent,
    /// Snapshots a wrapper handed off, each with the digest it read from it
    /// before returning ([`ArtifactStore::put_handed_off`]).
    Snapshots(&'a [String]),
}

/// An entry's directory and meta.json bytes, written before a registration
/// takes the index's write lock, so that under the lock only the rename that
/// makes meta.json appear runs. Creating a directory in the store's large
/// directory and a file in it are file system calls that a busy disk can
/// keep for seconds, and every other writer of the index waits for the lock
/// meanwhile.
///
/// meta.json still appears only under the lock (#670): the staged bytes sit
/// under a hidden temporary name. A removal's cleanup that takes the
/// directory before the lock is taken leaves `publish` failing, and the
/// registration writes the file again as it did before. Dropped unpublished,
/// the temp file goes, and the directory too when this created it and it is
/// still empty.
#[derive(Debug)]
struct MetaPrestage {
    meta: Option<crate::atomic::StagedReplace>,
    published: std::cell::Cell<bool>,
    made_dir: Option<PathBuf>,
}

impl MetaPrestage {
    /// Publish the staged meta.json at `meta_path`; `false` when it could
    /// not be (the caller writes it again).
    fn publish(&self, meta_path: &Path) -> bool {
        let Some(meta) = &self.meta else {
            return false;
        };
        match meta.publish(meta_path) {
            Ok(()) => {
                self.published.set(true);
                true
            }
            Err(error) => {
                tracing::debug!(%error, "staged entry metadata went: {}", meta_path.display());
                false
            }
        }
    }
}

impl Drop for MetaPrestage {
    fn drop(&mut self) {
        drop(self.meta.take());
        if !self.published.get()
            && let Some(dir) = &self.made_dir
        {
            // Only an empty directory goes: one that another put filled
            // meanwhile stays.
            let _ = fs::remove_dir(dir);
        }
    }
}

/// An entry whose outputs a put has staged, hashed and published as blobs
/// (its Phase 1), not yet registered in the index.
///
/// Its blobs are published but unreferenced: nothing can look the entry up
/// until it is registered, and an entry that never is leaves only orphan
/// blobs for the orphan sweep. [`ArtifactStore::put_with_compile_time_unless_busy`]
/// returns one when the index's write lock is held elsewhere;
/// [`ArtifactStore::register_staged_put`] registers it, waiting for the lock
/// as a put does.
#[derive(Debug)]
pub struct StagedPut {
    meta: EntryMeta,
    meta_json: String,
    crate_type_str: String,
    num_features: i64,
    total_size: u64,
    content_hash: String,
    /// Per file, the path Phase 2 re-materializes a blob from if a concurrent
    /// removal unlinked it, and whether it may hardlink it.
    sources: Vec<(PathBuf, bool)>,
    result: StorePutResult,
    /// Seed the file-hash memo for the sources once registered: they are the
    /// compiler's own outputs.
    seed_outputs: bool,
    /// Cargo's `-C metadata` unit, registered with the entry; empty when
    /// the caller records it afterwards ([`ArtifactStore::record_entry_unit`]).
    unit: String,
    /// `<name>@<version>` of the registry package, registered with the unit.
    registry_package: Option<String>,
}

impl StagedPut {
    pub fn cache_key(&self) -> &str {
        &self.meta.cache_key
    }

    /// The entry's files, each with the digest of its published blob.
    pub fn files(&self) -> &[CachedFile] {
        &self.meta.files
    }

    /// What Phase 1 found: how many blobs were new and how many existed.
    pub fn result(&self) -> StorePutResult {
        self.result.clone()
    }
}

/// What [`ArtifactStore::put_with_compile_time_unless_busy`] did.
#[derive(Debug)]
pub enum PutAttempt {
    /// The entry is registered, as after a put.
    Stored(StorePutResult),
    /// The index's write lock was held elsewhere past the wait: the outputs
    /// are staged and published, and the entry is not registered yet.
    Busy(Box<StagedPut>),
}

/// A staged entry another process handed over, checked against the links to
/// its blobs ([`ArtifactStore::check_staged_handed_off`]) and waiting to be
/// registered with others in one transaction
/// ([`ArtifactStore::register_handed_off_batch`]).
#[derive(Debug)]
pub struct CheckedHandoff {
    checked: std::result::Result<StagedPut, RefusedHandoff>,
    /// Its meta.json, staged beside the entry before the batch's first try
    /// at the index's write lock and kept while a busy lock sends the batch
    /// back, so a later try writes it no more (see `MetaPrestage`).
    prestaged: Option<MetaPrestage>,
}

#[derive(Debug)]
struct RefusedHandoff {
    error: anyhow::Error,
    /// The digest of a blob whose bytes are no longer that digest, and the
    /// link that showed it: unlinked under the registration's write lock
    /// when no entry references it, so no later put adopts it.
    changed: Option<(String, PathBuf)>,
}

impl CheckedHandoff {
    fn new(checked: std::result::Result<StagedPut, RefusedHandoff>) -> Self {
        Self {
            checked,
            prestaged: None,
        }
    }

    fn refused(error: anyhow::Error) -> Self {
        Self::new(Err(RefusedHandoff {
            error,
            changed: None,
        }))
    }

    /// Whether the entry passed its checks and can be registered.
    pub fn is_ready(&self) -> bool {
        self.checked.is_ok()
    }

    fn with_unit(mut self, unit: &str, registry_package: Option<&str>) -> Self {
        if let Ok(staged) = &mut self.checked {
            staged.unit = unit.to_string();
            staged.registry_package = registry_package.map(str::to_string);
        }
        self
    }
}

/// What [`ArtifactStore::register_handed_off_batch`] did.
#[derive(Debug)]
pub enum BatchAttempt {
    /// One result per entry, in the batch's order: those that passed their
    /// checks were registered together in one transaction, and an entry
    /// that failed (a check, its own registration) registered nothing.
    Registered(Vec<Result<StorePutResult>>),
    /// The index's write lock was held elsewhere past the wait: nothing was
    /// registered, and the batch comes back to be offered again.
    Busy(Vec<CheckedHandoff>),
}

/// How long [`ArtifactStore::register_staged`] waits for the index's write lock.
#[derive(Debug, Clone, Copy)]
enum RegistrationWait {
    /// As every put: the busy timeout, asked for again up to
    /// [`STORE_LOCK_ATTEMPTS`] times.
    Patient,
    /// One attempt with at most this busy timeout.
    AtMost(Duration),
}

/// The fields of an entry's metadata a put takes from its caller.
#[derive(Clone, Copy)]
struct EntryFields<'a> {
    cache_key: &'a str,
    crate_name: &'a str,
    crate_types: &'a [String],
    features: &'a [String],
    target: &'a str,
    profile: &'a str,
    stdout: &'a str,
    stderr: &'a str,
    compile_time_ms: u64,
    rustc_version: Option<&'a str>,
}

thread_local! {
    static WRITABLE_OUTPUTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While held, puts on this thread store the outputs their policy calls
/// [`ArtifactPolicy::rewritable_output`] by copy (or reflink), never by
/// sharing the output's inode with the read-only blob: the output stays the
/// writable file the compiler wrote. For a unit `cargo fix` may compile
/// again without the wrapper: rustc refuses to replace a read-only output.
pub struct WritableOutputsScope {
    previous: bool,
    _thread: std::marker::PhantomData<std::rc::Rc<()>>,
}

impl WritableOutputsScope {
    pub fn enter(writable: bool) -> Self {
        Self {
            previous: WRITABLE_OUTPUTS.with(|slot| slot.replace(writable)),
            _thread: std::marker::PhantomData,
        }
    }
}

impl Drop for WritableOutputsScope {
    fn drop(&mut self) {
        WRITABLE_OUTPUTS.with(|slot| slot.set(self.previous));
    }
}

fn hardlink_eligible<P: ArtifactPolicy>(store_name: &str, executable: bool) -> bool {
    if executable {
        return false;
    }
    if WRITABLE_OUTPUTS.with(std::cell::Cell::get) && P::rewritable_output(store_name) {
        return false;
    }
    #[cfg(windows)]
    if !crate::link::windows_hardlink_enabled() {
        return false;
    }
    P::allow_hardlink(store_name)
}

fn source_hardlink_allowed<P: ArtifactPolicy>(
    allow_source_hardlinks: bool,
    store_name: &str,
    executable: bool,
) -> bool {
    allow_source_hardlinks && hardlink_eligible::<P>(store_name, executable)
}

/// Whether an executable output may share its inode with its blob
/// ([`ArtifactPolicy::allow_executable_hardlink`]). Unix only: NTFS keeps the
/// read-only attribute in the record every link shares, and Windows refuses
/// to delete or replace a read-only file.
fn executable_hardlink_eligible<P: ArtifactPolicy>(
    allow_source_hardlinks: bool,
    store_name: &str,
    executable: bool,
    crate_types: &[String],
) -> bool {
    allow_source_hardlinks
        && executable
        && cfg!(unix)
        && P::allow_executable_hardlink(store_name, crate_types)
}

/// Whether a hit must make sure the blob of `file` still holds its bytes
/// before they are restored: an executable that may have been stored by
/// hardlink ([`executable_hardlink_eligible`]) shares its inode with a build
/// output, which a writer that ignores the read-only bit could rewrite.
fn blob_may_share_an_executable<P: ArtifactPolicy>(
    file: &CachedFile,
    crate_types: &[String],
) -> bool {
    executable_hardlink_eligible::<P>(true, &file.name, file.executable, crate_types)
}

/// How a new blob was staged into the store before publish. Counters are
/// recorded only when this call actually publishes (`atomic_write_and_replace`
/// returns `true`); a concurrent winner already accounted for their ingest,
/// and counting a discarded temp would over-claim zero-copy sharing.
#[derive(Clone, Copy, Debug)]
enum StoreIngest {
    Reflink,
    Hardlink,
    Copy(StoreCopyReason),
}

/// Why an ingest fell back to a copy (#835). `Ineligible` is a policy refusal
/// (kind-ineligible or cc never shares inodes — `allow_hardlink` false, or a
/// symlink source); the rest classify the `link(2)` errno. Recorded alongside
/// `store_copied_bytes` on publish so the report can show *why* zero-copy did
/// not happen. Observability only: the reason never changes what gets linked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StoreCopyReason {
    Ineligible,
    CrossDevice,
    Permission,
    Other,
}

impl StoreCopyReason {
    fn from_io_kind(kind: std::io::ErrorKind) -> Self {
        if kind == std::io::ErrorKind::CrossesDevices {
            StoreCopyReason::CrossDevice
        } else if kind == std::io::ErrorKind::PermissionDenied {
            StoreCopyReason::Permission
        } else {
            StoreCopyReason::Other
        }
    }
}

/// Record the ingest copy-fallback reason alongside `store_copied_bytes`.
/// Pure dispatch so each arm is independently testable (mutant discipline:
// one test per arm, no skip annotations).
fn record_store_copy_reason(reason: StoreCopyReason, bytes: u64) {
    if reason == StoreCopyReason::CrossDevice {
        crate::opcounts::record_store_copy_cross_device(bytes);
    } else if reason == StoreCopyReason::Permission {
        crate::opcounts::record_store_copy_permission(bytes);
    } else if reason == StoreCopyReason::Ineligible {
        crate::opcounts::record_store_copy_ineligible(bytes);
    } else {
        crate::opcounts::record_store_copy_other(bytes);
    }
}

/// Durably materialize `source` into the content-addressed store at `blob`,
/// unless the blob, `size` bytes long, already exists: clone (or copy) to a
/// unique temp, fsync, atomic rename, mark read-only. Idempotent — when the
/// blob is present this is just a `stat`. A file at `blob` of another size is
/// not the blob ([`blob_in_place`]): the rename replaces it. Kept, it was
/// reused by every later store of the same bytes, and those bytes missed
/// for good.
///
/// The temp is created by a CoW reflink first. Where the filesystem has no
/// copy-on-write (ext4 without reflink, tmpfs), `allow_hardlink` — decided
/// per file by [`hardlink_eligible`] — permits a hardlink fallback: the blob
/// then shares an inode with the build's own output, exactly the state a warm
/// restore produces for these kinds, and `set_blob_readonly` below applies to
/// both names. Only when neither zero-copy path is available (or allowed)
/// does the blob become a genuine second physical copy. On APFS / btrfs /
/// XFS-with-reflink the reflink wins and the blob shares physical blocks with
/// the build's output — storing costs ~no extra disk. Whichever path runs is
/// recorded **after a successful publish** (`record_store_reflinked` /
/// `record_store_hardlinked` / `record_store_copied`) so `kache report` can
/// account for disk honestly, mirroring the restore side in `link.rs`.
/// Counters are best-effort under concurrent put/remove: a phase-2
/// rematerialize after a reclaim may count the same logical ingest again.
/// Returns `Ok(true)` when this call published the blob (the caller may then
/// want to verify its digest), `Ok(false)` when it was already present.
#[cfg(test)]
fn materialize_blob(source: &Path, blob: &Path, allow_hardlink: bool) -> Result<bool> {
    let size = fs::metadata(source).map_or(0, |meta| meta.len());
    materialize_blob_with_durability(source, blob, size, allow_hardlink, true)
}

fn materialize_blob_with_durability(
    source: &Path,
    blob: &Path,
    size: u64,
    allow_hardlink: bool,
    durable: bool,
) -> Result<bool> {
    if blob_in_place(blob, size) {
        return Ok(false);
    }
    replacing_foreign_blob(blob, size);
    fs::create_dir_all(blob.parent().unwrap()).context("creating blob shard directory")?;
    let bytes = fs::metadata(source).map(|m| m.len()).unwrap_or(0);
    let ingest = std::cell::Cell::new(StoreIngest::Copy(StoreCopyReason::Other));
    let ro_failed = std::cell::Cell::new(false);

    // CoW reflink first; then a hardlink where the artifact kind allows sharing
    // an inode; only then a real copy. The hardlink is refused for a symlink
    // source: hashing followed the link, but `hard_link` would link the symlink
    // itself, and a blob must never be a pointer into mutable external state.
    //
    // Hardlink RO is applied in `after_fsync` (not in the write step): Windows
    // needs a writable handle to flush (#196). On RO failure we demote to a
    // full copy rather than publishing a writable shared inode.
    //
    // The hardlink error is captured, not swallowed with `.is_ok()`: EXDEV
    // across bind mounts, EPERM, and other errnos are classified into
    // `StoreCopyReason` so the report can show *why* zero-copy did not happen.
    // What gets linked is unchanged — a failure still falls back to a copy.
    let published = match crate::atomic::atomic_write_and_replace_deferrable(
        blob,
        true,
        |tmp| {
            // `FORCE_STORE_HARDLINK` (test-only) skips the reflink attempt so a
            // same-device `.rlib` must hardlink even on CoW filesystems.
            let reflink_ok = should_try_store_reflink(force_store_hardlink())
                && crate::link::try_reflink(source, tmp).is_ok();
            if reflink_ok {
                ingest.set(StoreIngest::Reflink);
            } else if allow_store_hardlink(
                allow_hardlink,
                fs::symlink_metadata(source).is_ok_and(|m| m.file_type().is_file()),
            ) {
                match try_store_hard_link(source, tmp) {
                    Ok(()) => {
                        ingest.set(StoreIngest::Hardlink);
                    }
                    Err(io_err) => {
                        let reason = StoreCopyReason::from_io_kind(io_err.kind());
                        {
                            let io_reason = match reason {
                                StoreCopyReason::CrossDevice => {
                                    crate::link::HardlinkIoReason::CrossDevice
                                }
                                StoreCopyReason::Permission => {
                                    crate::link::HardlinkIoReason::Permission
                                }
                                StoreCopyReason::Other | StoreCopyReason::Ineligible => {
                                    crate::link::HardlinkIoReason::Other
                                }
                            };
                            crate::link::warn_hardlink_fallback_once(
                                source, blob, io_reason, &io_err,
                            );
                        }
                        fs::copy(source, tmp).with_context(|| {
                            format!("copying {} to blob store", source.display())
                        })?;
                        ingest.set(StoreIngest::Copy(reason));
                    }
                }
            } else {
                fs::copy(source, tmp)
                    .with_context(|| format!("copying {} to blob store", source.display()))?;
                ingest.set(StoreIngest::Copy(StoreCopyReason::Ineligible));
            }
            Ok(())
        },
        |tmp| {
            if matches!(ingest.get(), StoreIngest::Hardlink)
                && let Err(e) = set_blob_readonly_checked(tmp)
            {
                tracing::debug!(
                    "read-only guard failed on hardlinked blob temp ({e}); \
                     falling back to copy: {}",
                    source.display()
                );
                ro_failed.set(true);
                anyhow::bail!("read-only guard failed on hardlinked blob temp");
            }
            Ok(())
        },
        durable,
    ) {
        Ok(published) => published,
        Err(_e) if ro_failed.get() => {
            // Temp already cleaned by atomic_write_and_replace_with.
            return materialize_blob_with_durability(source, blob, size, false, durable);
        }
        Err(e) => {
            // Hardlink path may have marked the source RO via the shared temp
            // inode; undo that if we never published a blob that shares it.
            // On Windows, remove_file_robust may also have cleared RO on a
            // shared published blob — re-arm if the blob is present.
            if matches!(ingest.get(), StoreIngest::Hardlink) {
                if blob.is_file() {
                    set_blob_readonly(blob);
                } else {
                    restore_source_writable_if_unshared(source, blob);
                }
            }
            return Err(e);
        }
    };

    if published {
        match ingest.get() {
            StoreIngest::Reflink => crate::opcounts::record_store_reflinked(bytes),
            StoreIngest::Hardlink => crate::opcounts::record_store_hardlinked(bytes),
            StoreIngest::Copy(reason) => {
                crate::opcounts::record_store_copied(bytes);
                record_store_copy_reason(reason, bytes);
            }
        }
        set_blob_readonly(blob);
    } else if matches!(ingest.get(), StoreIngest::Hardlink) {
        // Concurrent winner already published. Our temp was removed; if the
        // published blob does not share the source inode, clear the provisional
        // RO bit we applied before the race was lost. If it does share, re-arm
        // RO in case Windows cleanup cleared the shared attribute.
        if paths_share_inode(source, blob) {
            set_blob_readonly(blob);
        } else {
            restore_source_writable_if_unshared(source, blob);
        }
    }
    Ok(published)
}
/// Process-wide monotonic counter behind staging file names. Paired with the
/// pid it makes every in-flight staging path unique *by construction*: two
/// threads never draw the same nonce, and two live processes never share a
/// pid. That is what lets [`free_staging_path`] hand the ingest a path that
/// does not exist yet — see the warning there.
static STAGE_NONCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Name prefix of a snapshot staged inside a blob shard
/// ([`Store::stage_blob_beside`]). A dot name is never a blob hash, so the
/// orphan sweep and every hash-named lookup pass it by; the staging sweep
/// reclaims a leftover.
const SHARD_STAGE_PREFIX: &str = ".stage-";

/// How many nonces to try before giving up on finding a free staging name.
/// Only stale leftovers from a crashed process whose pid has since been
/// recycled can occupy one, so a handful of attempts is already generous;
/// the bound keeps a pathological staging directory failing fast instead of
/// spinning forever.
const STAGING_NAME_ATTEMPTS: u32 = 16;

/// How long a staging snapshot must sit untouched before a sweep may reclaim
/// it. A snapshot belonging to a put running in another process is
/// indistinguishable from a crash leftover, and unlinking one fails that put
/// at publish time — so the grace has to outlast any plausible in-flight put.
/// Shared by the daemon's GC sweep and `doctor --repair` so neither can
/// undercut the other.
pub const STAGING_SWEEP_GRACE: Duration = Duration::from_secs(3600);

/// How long a key lock file must sit unused before the sweep may unlink it.
/// Every acquisition rewrites the file, so its mtime is the last claim of the
/// key. Holding a key lock spans one compile and `BUILD_LOCK_TIMEOUT` is ten
/// minutes; an hour, the staging and orphan-blob grace, leaves any claim that
/// is still in flight far behind, and a key untouched that long is not being
/// contended. The sweep also takes the lock before unlinking, so the grace
/// only decides how eagerly idle files go, never whether a holder is safe.
pub const KEY_LOCK_SWEEP_GRACE: Duration = Duration::from_secs(3600);

/// Most key lock files one sweep unlinks. Each costs an open, a lock, two
/// stats and an unlink under `gc.lock`, tens of microseconds on Linux and a
/// few hundred on macOS and Windows, so a full batch stays within seconds.
/// A store with 84k stale locks converges in five sweeps.
pub const KEY_LOCK_SWEEP_CAP: usize = 20_000;

/// What one [`Store::sweep_stale_key_locks`] pass saw and did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyLockSweepStats {
    /// `<key>.lock` names found in `store/`.
    pub seen: usize,
    /// Lock files unlinked.
    pub removed: usize,
}

impl KeyLockSweepStats {
    /// Key lock files left in `store/` after the pass.
    pub fn remaining(&self) -> usize {
        self.seen.saturating_sub(self.removed)
    }
}

/// Recover an index key from its on-disk directory name. Only checkout-bound
/// entries have a leading dot in the store.
fn key_of_entry_dir(name: &str) -> Option<&str> {
    if let Some(key) = name.strip_prefix('.') {
        return kache_format::is_checkout_key(key).then_some(key);
    }
    kache_format::is_valid_cache_key(name).then_some(name)
}

fn key_of_lock_name(name: &str) -> Option<&str> {
    key_of_entry_dir(name.strip_suffix(".lock")?)
}

/// Old enough to unlink? A modification time ahead of `now` reads as young.
fn key_lock_is_stale(
    modified: std::time::SystemTime,
    now: std::time::SystemTime,
    min_age: Duration,
) -> bool {
    now.duration_since(modified).is_ok_and(|age| age >= min_age)
}

/// Unlink one key lock file if it is a regular file, stale, and not held.
/// True when the file is gone. Any failure leaves it for a later sweep; on
/// Windows that includes an unlink refused because another handle is open
/// without delete sharing.
///
/// Staleness is judged twice. The listing's mtime keeps the sweep from ever
/// locking a file in recent use, which a claimant would read as contention.
/// The locked handle's mtime catches a claim that came and went in between.
/// `after_open` runs between the open and the lock so tests can stage both
/// that and a path replaced under the handle.
fn remove_stale_lock_file(
    path: &Path,
    min_age: Duration,
    now: std::time::SystemTime,
    after_open: impl FnOnce(),
) -> bool {
    // A directory or symlink with a lock-shaped name is not ours to remove.
    let listed_stale = fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && metadata_is_stale(&meta, now, min_age));
    if !listed_stale {
        return false;
    }
    // No `create`: a name that vanished since the listing stays gone.
    let Ok(file) = fs::OpenOptions::new().read(true).write(true).open(path) else {
        return false;
    };
    after_open();
    if !matches!(StoreLock::try_lock_file(&file), Ok(true)) {
        return false;
    }
    let locked_stale = file
        .metadata()
        .is_ok_and(|meta| metadata_is_stale(&meta, now, min_age));
    // Dropping `file` on any return releases the lock.
    if !(locked_stale && lock_file_is_at_path(&file, path)) {
        return false;
    }
    // Held here, so a storing mark beside it is one a dead holder left.
    let _ = fs::remove_file(storing_mark_path(path));
    fs::remove_file(path).is_ok()
}

/// Unlink up to `cap` lock files in `dir` whose names `is_lock_name`
/// accepts and that sit stale and unheld, by the same rules as the key lock
/// sweep ([`remove_stale_lock_file`]). For lock directories outside
/// `store/` that grow with every distinct key, such as the scheduler's
/// flights. A missing or unreadable directory counts as empty.
pub fn sweep_stale_lock_files(
    dir: &Path,
    is_lock_name: impl Fn(&str) -> bool,
    min_age: Duration,
    cap: usize,
    now: std::time::SystemTime,
) -> KeyLockSweepStats {
    let mut stats = KeyLockSweepStats::default();
    let Ok(names) = fs::read_dir(dir) else {
        return stats;
    };
    for name in names.flatten() {
        let name = name.file_name();
        if !name.to_str().is_some_and(&is_lock_name) {
            continue;
        }
        stats.seen += 1;
        // Past the cap the walk only counts, which costs no stat.
        if stats.removed >= cap {
            continue;
        }
        if remove_stale_lock_file(&dir.join(&name), min_age, now, || {}) {
            stats.removed += 1;
        }
    }
    stats
}

fn metadata_is_stale(meta: &fs::Metadata, now: std::time::SystemTime, min_age: Duration) -> bool {
    meta.modified()
        .is_ok_and(|modified| key_lock_is_stale(modified, now, min_age))
}

/// Pick a staging path that does not exist yet, skipping past any stale
/// leftover, and return it WITHOUT creating it.
///
/// Not creating it is the whole point: `clonefile(2)` (macOS) and `link(2)`
/// (everywhere) both fail with `EEXIST` when their destination already
/// exists, so reserving the name with a placeholder file would make both
/// zero-copy ingests fail and silently demote every put to a full byte copy.
/// Uniqueness comes from pid + [`STAGE_NONCE`] instead of from `create_new`,
/// which is stronger than a placeholder anyway: no live stager can draw this
/// name, so there is nothing to reserve it against.
///
/// Extracted from [`Store::stage_blob_from_source`] so the skip-and-retry
/// branch is unit-testable with injected names.
fn free_staging_path(mut name_for_nonce: impl FnMut(u64) -> PathBuf) -> std::io::Result<PathBuf> {
    for _ in 0..STAGING_NAME_ATTEMPTS {
        let candidate = name_for_nonce(STAGE_NONCE.fetch_add(1, Ordering::Relaxed));
        match fs::symlink_metadata(&candidate) {
            // Occupied by a crash leftover: leave it for the staging sweep
            // and take the next nonce.
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
            // Anything else (unreadable or missing staging directory) is a
            // real fault, not a collision: surface it instead of spinning.
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no free staging name",
    ))
}

/// What occupies a blob's content-addressed path right after a publish
/// rename onto it failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishDest {
    /// A regular file: a concurrent publisher won. Same digest, same bytes.
    File,
    /// Something that is not a regular file (a directory): no race explains it.
    Obstructed,
    /// Nothing readable: absent, or a Windows delete-pending name.
    Vacant,
}

/// Move a staged blob to its content address unless a file is already there.
///
/// A plain rename replaces a blob another put published meanwhile, and with
/// it the inode a durability flush may already have verified and synced
/// (that entry would then be marked durable over unflushed bytes). On Unix
/// the staged file is linked to the address, which fails with
/// `AlreadyExists` when a file is there, and its staging name is removed;
/// a file system without hard links falls back to the rename. Windows'
/// rename refuses to replace a published blob, which is read-only.
fn publish_without_replacing(staged: &Path, blob: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        match fs::hard_link(staged, blob) {
            Ok(()) => {
                let _ = fs::remove_file(staged);
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Err(error),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(error),
            Err(_) => fs::rename(staged, blob),
        }
    }
    #[cfg(not(unix))]
    {
        fs::rename(staged, blob)
    }
}

/// Whether a failed [`publish_without_replacing`] is a race to retry.
///
/// Its `AlreadyExists` says a file held the blob's name when the link ran.
/// Each attempt probes the name right after: a file there is a lost race,
/// settled at once; a name found vacant means a remover unlinked that file
/// between the link and the probe, so the next attempt can publish, and a
/// budget that ends on a vacant name is deferred to the put's locked phase,
/// as a Windows delete-pending name is. Without this the remover's unlink
/// made the put fail with "File exists".
fn is_transient_publish_error(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::AlreadyExists || crate::atomic::is_transient_rename_error(e)
}

fn publish_dest_state(blob: &Path) -> PublishDest {
    match fs::metadata(blob) {
        Ok(meta) if meta.is_file() => PublishDest::File,
        Ok(_) => PublishDest::Obstructed,
        Err(_) => PublishDest::Vacant,
    }
}

/// How a publish rename settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PublishRename {
    /// This call put the blob in place.
    Published,
    /// A concurrent publisher's identical blob is in place.
    LostRace,
    /// Not in place, and no fault found: left to the put's locked phase.
    Deferred,
}

/// Settle one publish rename attempt (#1128).
///
/// A published blob is read-only, and on Windows a rename onto a read-only
/// file fails with ERROR_ACCESS_DENIED, the same code a delete-pending name
/// gives. The error alone cannot tell "a winner is there" from "a removed
/// blob is going away", so the destination decides: a winner settles the
/// publish at once, and only the other states are handed to the retry.
fn publish_attempt_outcome(
    renamed: std::io::Result<()>,
    dest_state: impl FnOnce() -> PublishDest,
) -> std::io::Result<PublishRename> {
    match renamed {
        Ok(()) => Ok(PublishRename::Published),
        Err(_) if dest_state() == PublishDest::File => Ok(PublishRename::LostRace),
        Err(e) => Err(e),
    }
}

/// Settle a publish whose rename kept failing.
///
/// A transient error with the name vacant means the blob was removed after
/// the last attempt found it in the way. That is a race between two healthy
/// operations: the put's locked phase re-materializes the blob where no
/// remover can interleave. Everything else is a real failure.
fn publish_failure_outcome(
    err: std::io::Error,
    transient: bool,
    dest: PublishDest,
) -> Result<PublishRename> {
    match (dest, transient) {
        (PublishDest::File, _) => Ok(PublishRename::LostRace),
        (PublishDest::Vacant, true) => Ok(PublishRename::Deferred),
        _ => Err(err).context("publishing staged blob"),
    }
}

/// Rename a staged blob into place on the shared transient-retry budget,
/// re-reading the destination after every failure. The rename, the probe and
/// the classifier are passed in so each interleaving can be driven in a test;
/// production passes `fs::rename`, [`publish_dest_state`] and
/// `is_transient_rename_error`.
fn publish_rename(
    mut rename: impl FnMut() -> std::io::Result<()>,
    dest_state: impl Fn() -> PublishDest,
    is_transient: impl Fn(&std::io::Error) -> bool,
) -> Result<PublishRename> {
    crate::atomic::retry_transient(
        || publish_attempt_outcome(rename(), &dest_state),
        &is_transient,
    )
    .or_else(|err| {
        let transient = is_transient(&err);
        publish_failure_outcome(err, transient, dest_state())
    })
}

/// Whether `a` and `b` name the same inode (hardlinked). Used after a lost
/// hardlink publish race to decide if the build output still shares the
/// store blob (keep RO) or is an independent file we marked RO by mistake
/// (restore writable).
fn paths_share_inode(a: &Path, b: &Path) -> bool {
    match (kache_fs::file_identity(a), kache_fs::file_identity(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn metadata_is_readonly_regular(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_file() && metadata.permissions().readonly()
}

/// After a hardlink snapshot that was not published, give `source` back the
/// `permissions` it had before the snapshot made it read-only, unless it
/// shares its inode with the published `blob` (read-only is then the shared
/// state, as after a hardlink restore). Discarding the snapshot may have made
/// the shared inode writable for everyone on the way out.
fn restore_source_permissions_if_unshared(
    source: &Path,
    blob: Option<&Path>,
    permissions: &fs::Permissions,
) {
    if blob.is_some_and(|blob| paths_share_inode(source, blob)) {
        return;
    }
    if let Err(error) = fs::set_permissions(source, permissions.clone()) {
        tracing::debug!(
            "could not restore the mode of {} after an unpublished snapshot: {error}",
            source.display()
        );
    }
}

/// After a hardlink ingest that did not publish, clear read-only on `source`
/// unless it still shares an inode with the published `blob` (in which case
/// RO is the correct shared state, as on warm restore).
fn restore_source_writable_if_unshared(source: &Path, blob: &Path) {
    if paths_share_inode(source, blob) {
        return;
    }
    if let Ok(meta) = fs::metadata(source) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            perms.set_readonly(false);
            let _ = fs::set_permissions(source, perms);
        }
    }
}

/// Locate a local entry without opening the store index.
pub fn entry_path_in_store_dir(store_dir: &Path, cache_key: &str) -> PathBuf {
    // Older sync clients look for store/<key> directly. Keep checkout-only
    // entries outside that layout even when binaries share the index.
    if kache_format::is_checkout_key(cache_key) {
        store_dir.join(format!(".{cache_key}"))
    } else {
        store_dir.join(cache_key)
    }
}

pub fn blob_path_in_store_dir(store_dir: &Path, hash: &str) -> PathBuf {
    // Defensive slice: a malformed hash (e.g. from a hand-edited or malicious
    // remote `meta.json`) must not panic. Hash shape is validated at the
    // remote trust boundary (`extract_entry_pack`), so a bad hash never gets
    // stored; this keeps the local path build panic-free even if one slips
    // through (#211).
    let prefix = hash.get(..2).unwrap_or(hash);
    store_dir.join("blobs").join(prefix).join(hash)
}

/// Open the index database read-only. No schema work, no WAL/synchronous
/// pragma churn — `query_only` hard-refuses any accidental write, and the
/// short busy timeout lets a caller skip a figure the index is too busy to
/// answer instead of waiting for it.
/// How long a read-only store's connection waits for a lock.
const READ_ONLY_BUSY_WAIT: Duration = Duration::from_secs(2);

/// [`BlobReach::accessed`]'s question: a search of `idx_entry_blobs_hash`
/// for the blob's rows, the most recently stored first, then of the
/// entries' key for each. Every row comes back, qualifying or not, so the
/// walk can stop at [`BLOB_REACH_BUDGET`] (a row whose entry is gone answers
/// NULL, which is not reached).
const BLOB_REACH_SQL: &str = "SELECT entries.committed = 1
         AND entries.last_accessed >= datetime(?2, 'unixepoch')
     FROM entry_blobs
     LEFT JOIN entries ON entries.cache_key = entry_blobs.cache_key
     WHERE entry_blobs.hash = ?1
     ORDER BY entry_blobs.rowid DESC";

/// How long [`BlobReach::accessed`] walks one blob's rows, the most
/// recently stored first (a blob's rows are written again with each store
/// of an entry holding it). Most blobs belong to a few entries and are
/// answered in well under a millisecond. One that hundreds of thousands
/// share (the empty file's, which every binary's `.rmeta` is) was walked
/// whole, oldest first, about 3.5 million page reads and 12 s under load,
/// while every copy thread of the seeding waited for the connection. A
/// blob not found reached within this time counts as not reached, and its
/// unit is left to the cache. A bound by rows instead (the newest 256)
/// also stopped such walks, but left out blobs whose newest reaching
/// entry was further back, however fast the index answered.
const BLOB_REACH_BUDGET: Duration = Duration::from_millis(250);

/// Answers whether a blob is one of a committed entry stored or hit from a
/// second on ([`Store::blob_reach`]). Its connection is its own, so threads
/// may ask through it while the store serves its owner.
#[derive(Debug)]
pub struct BlobReach {
    db: std::sync::Mutex<Connection>,
    since: i64,
    /// How long one question may walk a blob's rows ([`BLOB_REACH_BUDGET`]).
    budget: Duration,
}

impl BlobReach {
    /// Whether the blob `hash` is one of an entry committed and stored or hit
    /// in the second `since` or later, among the rows read within the
    /// budget.
    pub fn accessed(&self, hash: &str) -> Result<bool> {
        let db = self
            .db
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut statement = db.prepare_cached(BLOB_REACH_SQL)?;
        let mut rows = statement.query(params![hash, self.since])?;
        let deadline = Instant::now() + self.budget;
        while let Some(row) = rows.next()? {
            if row.get::<_, Option<bool>>(0)?.unwrap_or(false) {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                tracing::debug!(
                    "stopped asking whether {hash} was reached after {:?}",
                    self.budget
                );
                return Ok(false);
            }
        }
        Ok(false)
    }
}

/// A read-only store's connection: [`open_index_db_readonly`] with its busy
/// timeout, checked to read. An index that cannot be read fails here, once,
/// not as a miss per unit.
fn open_read_only_connection(db_path: &Path, busy_wait: Duration) -> Result<Connection> {
    let db = open_index_db_readonly(db_path)?;
    db.busy_timeout(busy_wait)?;
    db.query_row("SELECT 1 FROM entries LIMIT 1", [], |_| Ok(()))
        .optional()
        .with_context(|| format!("read-only store: querying {}", db_path.display()))?;
    Ok(db)
}

pub fn open_index_db_readonly(db_path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening index read-only {}", db_path.display()))?;
    db.pragma_update(None, "busy_timeout", "25")?;
    db.pragma_update(None, "query_only", "ON")?;
    Ok(db)
}

/// How long the background `tmutil addexclusion` child may run before being
/// killed. During an active Time Machine backup session, `addexclusion` on a
/// not-yet-excluded directory can block for minutes (kunobi-ninja/kache#588);
/// the exclusion is best-effort housekeeping, not worth a lingering child.
#[cfg(target_os = "macos")]
const TMUTIL_TIMEOUT: Duration = Duration::from_secs(30);

/// Exclude the cache dir from Spotlight indexing and Time Machine backups.
///
/// The Spotlight sentinel is a cheap synchronous file create. The Time Machine
/// exclusion shells out to `tmutil addexclusion`, which can hang for minutes
/// while a backup session is active — and this runs on the daemon's startup
/// path between socket bind and accept loop, so a synchronous call produced a
/// daemon that listened but never answered (kunobi-ninja/kache#588). Instead:
/// skip entirely when the exclusion xattr is already present (the warm case —
/// a syscall, no subprocess), else run `tmutil` on a detached thread with a
/// 30-second timeout so readiness never gates on backupd.
///
/// Returns the background thread's handle so tests can join it; production
/// callers drop it (the thread never outlives its bounded wait by more than
/// the child kill).
#[cfg(target_os = "macos")]
pub fn exclude_from_indexing(dir: &Path) -> Option<std::thread::JoinHandle<()>> {
    // Spotlight: .metadata_never_index sentinel
    let sentinel = dir.join(".metadata_never_index");
    if !sentinel.exists() {
        let _ = fs::File::create(&sentinel);
    }

    if backup_exclusion_xattr_present(dir) {
        return None;
    }
    let dir = dir.display().to_string();
    std::thread::Builder::new()
        .name("kache-tmutil".into())
        .spawn(move || run_tmutil_addexclusion_bounded(&dir))
        .ok()
}

/// Does `dir` already carry Time Machine's exclusion xattr
/// (`com.apple.metadata:com_apple_backup_excludeItem`)? A direct `getxattr`
/// syscall — unlike `tmutil isexcluded`, it cannot block on backupd. Errors
/// (including ENOATTR) read as "not excluded", which only costs a redundant
/// background `tmutil` run.
#[cfg(target_os = "macos")]
fn backup_exclusion_xattr_present(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    let name = c"com.apple.metadata:com_apple_backup_excludeItem";
    // Size-probe call (null buffer): >= 0 means the xattr exists.
    let len =
        unsafe { libc::getxattr(path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0, 0, 0) };
    len >= 0
}

/// Run `tmutil addexclusion <dir>`, killing the child if it outlives
/// [`TMUTIL_TIMEOUT`] (it can wedge behind an active backup session, #588).
/// Best-effort throughout: every failure is debug-logged and swallowed.
#[cfg(target_os = "macos")]
fn run_tmutil_addexclusion_bounded(dir: &str) {
    let child = std::process::Command::new("tmutil")
        .args(["addexclusion", dir])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let Ok(mut child) = child else {
        return;
    };
    let started = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if started.elapsed() >= TMUTIL_TIMEOUT => {
                tracing::debug!(
                    "tmutil addexclusion still running after {}s (active backup?) — killing it; \
                     the exclusion will be retried on the next daemon start",
                    TMUTIL_TIMEOUT.as_secs()
                );
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(250)),
            Err(_) => return,
        }
    }
}

/// Statistics returned by GC operations.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GcStats {
    pub entries_evicted: usize,
    /// Store-namespace bytes whose blob rows went away. Not filesystem
    /// reclamation — clones in `target/` can keep the blocks.
    pub bytes_freed: u64,
    pub blobs_removed: usize,
    pub duration_ms: u64,
    #[serde(default)]
    pub skipped: bool,
    /// Entries eviction selected but could not remove because they were
    /// accessed within [`EVICTION_IDLE_GRACE`] — a live build may be mid-restore
    /// on them (#326, #182) — or have a durable remote-upload intent whose
    /// local payload must survive until that intent is retired.
    ///
    /// Recorded so the CLI can explain "evicted 0" while the store is over its
    /// limit. Without it that reads as "GC is broken", which is what #509 was
    /// filed about and plausibly what turned #497 into a 113 GB bug report.
    #[serde(default)]
    pub entries_pinned: usize,
    /// Entries eviction selected but left in place because unlinking their
    /// last-ref blobs would not free disk (hardlink or CoW clone still live
    /// in a worktree). Distinct from [`Self::entries_pinned`].
    #[serde(default)]
    pub entries_unreclaimable: usize,
    /// Best-effort private bytes actually returned by unlinking store names.
    #[serde(default)]
    pub disk_bytes_reclaimed: u64,
    /// Entries eviction selected but failed to remove: an unreadable
    /// `meta.json` (#276), a SQLite error. Counted rather than only logged, so
    /// a sweep that keeps failing shows up in its own stats instead of only
    /// as warning lines nobody reads.
    #[serde(default)]
    pub entries_failed: usize,
    /// The part of [`Self::entries_failed`] that was SQLite write contention
    /// (`SQLITE_BUSY` / `SQLITE_LOCKED`): the sweep lost the write lock to live
    /// builds, as opposed to finding a damaged entry.
    #[serde(default)]
    pub entries_locked: usize,
    /// Failed evictions caused by upgrading a stale WAL read snapshot to a
    /// writer. These fail immediately and cannot be cured by busy_timeout.
    #[serde(default)]
    pub entries_busy_snapshot: usize,
    /// Recently accessed candidates skipped before loading metadata or
    /// starting a SQLite transaction. Included in entries_pinned.
    #[serde(default)]
    pub entries_recent_prefiltered: usize,
    /// Candidates an automatic sweep kept because the remote delivered them
    /// within [`IMPORT_PIN`] (#1008). Included in entries_pinned.
    #[serde(default)]
    pub entries_import_pinned: usize,
    /// Time spent in the eviction writes themselves, each entry's removal
    /// with its busy waits, summed over the run. Next to `entries_locked` it
    /// shows how much of a sweep went to waiting on builds for the index
    /// write lock.
    #[serde(default)]
    pub evict_write_ms: u64,
    /// The longest one removal of the run held the index's write lock in
    /// one transaction: what a build's store waited for at most behind the
    /// sweep, the busy handler's poll aside.
    #[serde(default)]
    pub evict_lock_max_ms: u64,
    /// The removals' write-lock holds summed: of [`Self::evict_write_ms`],
    /// the part other writers had to wait behind.
    #[serde(default)]
    pub evict_lock_ms: u64,
    /// Bytes a size-driven sweep found held by live files outside the store:
    /// last-reference blobs a target directory still clones or hardlinks.
    /// Evicting them frees nothing, so the sweep leaves them out of the bytes
    /// it has to free (kunobi-ninja/kache#1206).
    #[serde(default)]
    pub bytes_held: u64,
    /// What the run's housekeeping did. `None` for a run that did none, such
    /// as the eviction after an upload.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub housekeeping: Option<HousekeepingStats>,
    /// An automatic size sweep stopped at [`SIZE_SWEEP_WALK_BUDGET`] before
    /// it reached its target: the next automatic sweep goes on, and no
    /// driver backs off for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cut_short: bool,
}

impl GcStats {
    /// Add the counts of `part`, another pass of the same run.
    pub fn add(&mut self, part: &GcStats) {
        self.entries_evicted = self.entries_evicted.saturating_add(part.entries_evicted);
        self.bytes_freed = self.bytes_freed.saturating_add(part.bytes_freed);
        self.blobs_removed = self.blobs_removed.saturating_add(part.blobs_removed);
        self.duration_ms = self.duration_ms.saturating_add(part.duration_ms);
        self.entries_pinned = self.entries_pinned.saturating_add(part.entries_pinned);
        self.entries_unreclaimable = self
            .entries_unreclaimable
            .saturating_add(part.entries_unreclaimable);
        self.disk_bytes_reclaimed = self
            .disk_bytes_reclaimed
            .saturating_add(part.disk_bytes_reclaimed);
        self.entries_failed = self.entries_failed.saturating_add(part.entries_failed);
        self.entries_locked = self.entries_locked.saturating_add(part.entries_locked);
        self.entries_busy_snapshot = self
            .entries_busy_snapshot
            .saturating_add(part.entries_busy_snapshot);
        self.entries_recent_prefiltered = self
            .entries_recent_prefiltered
            .saturating_add(part.entries_recent_prefiltered);
        self.entries_import_pinned = self
            .entries_import_pinned
            .saturating_add(part.entries_import_pinned);
        self.evict_write_ms = self.evict_write_ms.saturating_add(part.evict_write_ms);
        self.evict_lock_max_ms = self.evict_lock_max_ms.max(part.evict_lock_max_ms);
        self.evict_lock_ms = self.evict_lock_ms.saturating_add(part.evict_lock_ms);
        // A measurement of the store, not work done: two sweeps probing the
        // same held bytes must not add up to twice as many.
        self.bytes_held = self.bytes_held.max(part.bytes_held);
        self.skipped |= part.skipped;
        self.cut_short |= part.cut_short;
    }
}

/// Counts from [`Store::sweep_housekeeping`], recorded with the GC run so
/// growth in either structure shows up without a shell on the host.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HousekeepingStats {
    pub key_locks_removed: usize,
    /// Key lock files left in `store/`: live entries, recent claims, and
    /// whatever the per-sweep cap deferred.
    pub key_locks_remaining: usize,
    pub predictions_pruned: usize,
    /// File hash memo rows deleted as not written for a month (#1206).
    pub file_hashes_pruned: usize,
    /// File hash memo rows deleted because their directory is gone.
    #[serde(default)]
    pub file_hashes_gone_pruned: usize,
    /// Whether that prune stopped at its budget, to go on at the next sweep.
    #[serde(default)]
    pub file_hashes_gone_cut_short: bool,
    /// Scheduler flight files (compile and discovery flights) unlinked as
    /// stale. Filled by the caller that sweeps the scheduler's directory.
    #[serde(default)]
    pub flights_removed: usize,
    /// Flight files left after the pass: recent or held ones, and whatever
    /// the per-sweep cap deferred.
    #[serde(default)]
    pub flights_remaining: usize,
    /// Probe memos unlinked as unused for a week. Filled by the caller
    /// that sweeps the memo directories.
    #[serde(default)]
    pub memos_removed: usize,
    /// Memo files left after the pass: recently used ones, and whatever the
    /// per-sweep cap deferred.
    #[serde(default)]
    pub memos_remaining: usize,
}

/// Whether `err` carries SQLite write contention (`SQLITE_BUSY` or
/// `SQLITE_LOCKED`) anywhere in its cause chain. Bad data and I/O errors are
/// not contention; GC counts the two apart.
pub fn is_sqlite_contention(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<SqlError>(),
            Some(SqlError::SqliteFailure(code, _))
                if matches!(code.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
        )
    })
}

/// A store's index connection kept, with its place in line for the write
/// lock ([`ArtifactStore::hold_index_place`]). The place goes first.
pub struct StoreIndexPlace<'a> {
    _place: crate::index_turns::IndexPlace,
    _db: crate::index_pool::IndexGuard<'a>,
}

/// How many times [`Store::begin_entry_registration`] waits out the busy
/// timeout for the write lock before the store fails: about 20 s with the
/// 5 s timeout every store connection sets.
const STORE_LOCK_ATTEMPTS: u32 = 4;

/// How long a writable index connection waits for a lock held elsewhere
/// ([`initialize_db`]).
const INDEX_BUSY_WAIT: Duration = Duration::from_millis(5000);

/// Whether `err` is SQLite's busy or locked answer.
fn is_sqlite_busy(err: &SqlError) -> bool {
    matches!(
        err,
        SqlError::SqliteFailure(code, _)
            if matches!(code.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

/// A write transaction on `db` with the lock taken at once, asked for again
/// up to [`STORE_LOCK_ATTEMPTS`] times while it stays busy past the busy
/// timeout. `doing` names the write in the log.
pub(crate) fn begin_write_waiting<'db>(
    db: &'db rusqlite::Connection,
    doing: &str,
) -> rusqlite::Result<rusqlite::Transaction<'db>> {
    // One wait in line, not a new place at its end for each attempt.
    let _place = crate::index_turns::hold_index_place(db);
    let mut attempt = 1;
    loop {
        match rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate) {
            Err(error) if attempt < STORE_LOCK_ATTEMPTS && is_sqlite_busy(&error) => {
                tracing::debug!(attempt, doing, "index busy; asking again");
                attempt += 1;
            }
            started => return started,
        }
    }
}

pub fn is_sqlite_busy_snapshot(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<SqlError>(),
            Some(SqlError::SqliteFailure(code, _))
                if code.extended_code == rusqlite::ffi::SQLITE_BUSY_SNAPSHOT
        )
    })
}

fn record_eviction_failure(stats: &mut GcStats, error: &anyhow::Error) {
    stats.entries_failed += 1;
    if is_sqlite_contention(error) {
        stats.entries_locked += 1;
        if is_sqlite_busy_snapshot(error) {
            stats.entries_busy_snapshot += 1;
        }
    }
}

/// Where an entry removal moves the names it takes out of the store while it
/// holds the index's write lock, so the files are removed once the lock is
/// free again. Under the lock a rename takes the name out of the store, as an
/// unlink did, so no publisher can adopt a file being removed; the unlink
/// that frees a blob's extents (a filesystem journal commit, longer with
/// online discard) runs outside it. A name that cannot be moved is removed
/// under the lock as before.
pub(crate) struct EvictedTrash {
    dir: PathBuf,
    made: bool,
    taken: Vec<PathBuf>,
}

/// The trash's folder in `store/`: a name no cache key can have, which the
/// entry-directory walks skip.
pub(crate) const EVICTED_TRASH_DIR: &str = "evicted.trash";

impl EvictedTrash {
    pub(crate) fn new(store_dir: &Path) -> Self {
        Self {
            dir: store_dir.join(EVICTED_TRASH_DIR),
            made: false,
            taken: Vec::new(),
        }
    }

    /// Take `path` out of the store's names. True when it is gone from
    /// there (moved, or already absent); false when the caller must remove
    /// it in place.
    pub(crate) fn take(&mut self, path: &Path) -> bool {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        match fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) => return false,
            Ok(_) => {}
        }
        if !self.made {
            if fs::create_dir_all(&self.dir).is_err() {
                return false;
            }
            self.made = true;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let to = self.dir.join(format!(
            "{name}.{}.{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        if fs::rename(path, &to).is_err() {
            return false;
        }
        self.taken.push(to);
        true
    }

    /// Remove what this removal took. A file left behind (Windows may refuse
    /// a delete-pending one) goes at the next sweep's [`Self::empty_leftovers`].
    pub(crate) fn empty(&mut self) {
        for path in self.taken.drain(..) {
            remove_trash_item(&path);
        }
    }

    /// Remove everything in the trash folder. Returns how many items went.
    pub(crate) fn empty_leftovers(&self) -> usize {
        let Ok(items) = fs::read_dir(&self.dir) else {
            return 0;
        };
        items
            .flatten()
            .filter(|item| remove_trash_item(&item.path()))
            .count()
    }
}

/// Remove one trash item. True when it is gone, including when something
/// else removed it first.
fn remove_trash_item(path: &Path) -> bool {
    let result = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {
            #[cfg(windows)]
            if let Ok(files) = fs::read_dir(path) {
                for file in files.flatten() {
                    if let Ok(meta) = fs::metadata(file.path()) {
                        let mut perms = meta.permissions();
                        perms.set_readonly(false);
                        let _ = fs::set_permissions(file.path(), perms);
                    }
                }
            }
            fs::remove_dir_all(path)
        }
        Ok(_meta) => {
            #[cfg(windows)]
            {
                let mut perms = _meta.permissions();
                perms.set_readonly(false);
                let _ = fs::set_permissions(path, perms);
            }
            fs::remove_file(path)
        }
        Err(e) => Err(e),
    };
    match result {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            tracing::warn!(
                "gc: could not remove {} from the trash, left for the next sweep: {e}",
                path.display()
            );
            false
        }
        _ => true,
    }
}

/// Registered blob bytes and blob rows an entry removal released — blobs
/// whose last reference went away, not the entry's logical size
/// (kunobi-ninja/kache#608). Denominated in `blobs` TABLE bytes, the same
/// unit as [`ArtifactStore::physical_size`], so eviction's running budget stays
/// consistent with its trigger; the file unlink itself is best-effort
/// (Windows can defer it), so this is not a guarantee about the disk.
#[derive(Debug, Clone, Copy, Default)]
pub struct RemovalReclaim {
    pub freed_bytes: u64,
    pub blobs_unlinked: usize,
    pub disk_bytes_reclaimed: u64,
    /// The longest the removal held the index's write lock in one of its
    /// two transactions, from the lock taken to the commit.
    pub lock_held: Duration,
    /// Both transactions' holds together.
    pub lock_held_total: Duration,
}

/// What a removal read at `meta.json` before taking the write lock. Under the
/// lock the removal goes ahead only while the file still reads the same, so a
/// republication in between rolls it back (#670).
enum MetaAtRemoval {
    /// The bytes read, parseable or not.
    Content(String),
    /// Settled missing while the entry's row was present.
    Absent,
}

/// One pass of `remove_entry_guarded_with_hooks`: either a settled outcome,
/// or the instruction to run again because a republication replaced the
/// generation this pass was waiting on.
enum RemovalAttempt {
    Done(Option<RemovalReclaim>),
    Republished,
    /// Last-ref blobs are still cloned outside the store; eviction must not
    /// drop the entry (kunobi-ninja/kache#725).
    Unreclaimable,
}

/// Outcome of removing an entry while holding its compile lock.
#[derive(Debug)]
pub enum GuardedRemoval {
    Reclaimed(RemovalReclaim),
    Skipped,
    Unreclaimable,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TrackedTargetRoot {
    pub path: PathBuf,
    pub workspace_root: PathBuf,
    pub first_seen: i64,
    pub last_seen: i64,
    pub identity: crate::filesystem::PathIdentity,
    /// The `rustc -vV` that last built into it, when kache recorded one.
    pub rustc: Option<String>,
    /// Found through Git, but never observed in a build through kache.
    pub discovered: bool,
}

/// A shadow policy's would-evict set for one size-driven sweep
/// (kunobi-ninja/kache#594): the keys it would remove for the same byte
/// budget the live policy is sweeping toward.
struct ShadowSelection {
    policy: &'static str,
    victims: std::collections::HashSet<String>,
}

/// What a size sweep's probe found live files outside the store holding, as
/// bytes of last-reference blobs per entry.
#[derive(Debug, Default)]
struct HeldByLiveFiles {
    /// Every last reference the entry holds is retained outside: removing it
    /// frees nothing, and the removal is refused.
    refused: std::collections::HashMap<String, u64>,
    /// The entry also holds the last reference to a blob nothing else keeps,
    /// so removing it frees those bytes and goes ahead.
    partly: std::collections::HashMap<String, u64>,
}

impl HeldByLiveFiles {
    fn total(&self) -> u64 {
        self.refused.values().chain(self.partly.values()).sum()
    }

    /// Take in what a later probe found for entries this one did not cover.
    fn extend(&mut self, other: HeldByLiveFiles) {
        self.refused.extend(other.refused);
        self.partly.extend(other.partly);
    }
}

/// What [`ArtifactStore::held_by_live_file`] found for one entry: the bytes
/// of its last-reference blobs a live file outside the store holds, and
/// whether every last reference it holds is so retained (its removal would
/// be refused) or it also owns a blob nothing else keeps.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct HeldByLiveFile {
    bytes: u64,
    refused: bool,
}

/// The shadow's victims the live sweep left in the store, minus those any
/// policy would have kept: a durable upload's backing entry, a recent
/// access or import, or blobs a live file still holds. Those are kept by
/// the sweep, not by the ranking, so a flipped policy would keep them too.
fn shadow_only_victims<'a>(
    shadow: &ShadowSelection,
    evicted: &std::collections::HashSet<&str>,
    by_key: &std::collections::HashMap<&str, &'a crate::eviction::EntryFeatures>,
    durable_upload_keys: &std::collections::HashSet<String>,
    held: &std::collections::HashMap<String, u64>,
) -> Vec<&'a crate::eviction::EntryFeatures> {
    let mut victims: Vec<_> = shadow
        .victims
        .iter()
        .filter(|key| !evicted.contains(key.as_str()))
        .filter(|key| !durable_upload_keys.contains(*key) && !held.contains_key(*key))
        .filter_map(|key| by_key.get(key.as_str()).copied())
        .filter(|features| !features.recently_accessed && !features.recently_imported)
        .collect();
    victims.sort_by(|a, b| a.key.cmp(&b.key));
    victims
}

/// Post-eviction demand, split by whether the shadow policy agreed with the
/// live one about each evicted entry (kunobi-ninja/kache#594).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShadowDemandSplit {
    /// Evicted entries the shadow policy would also have evicted.
    pub agreed: usize,
    /// …of which were later asked for again.
    pub agreed_demanded: usize,
    /// Evicted entries the shadow policy would have KEPT.
    pub shadow_kept: usize,
    /// …of which were later asked for again — the shadow's saves, had it
    /// been live.
    pub shadow_kept_demanded: usize,
}

/// Evictions one policy made, and the compile time later spent rebuilding
/// the ones the build asked for again (kunobi-ninja/kache#594).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PolicyCost {
    pub evicted: u64,
    /// Logical bytes of the evicted entries.
    pub bytes: u64,
    pub demanded_compile_time_ms: u64,
}

/// The live policy against the shadow ([`crate::eviction::SHADOW_POLICY`])
/// over the same sweeps:
/// see [`Store::shadow_counterfactual`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShadowCounterfactual {
    pub live: PolicyCost,
    pub shadow: PolicyCost,
}

/// Statistics returned by [`ArtifactStore::sweep_orphan_blobs`].
#[derive(Debug, Clone, Copy, Default)]
pub struct OrphanSweepStats {
    /// Blob-shaped files inspected on disk.
    pub scanned: usize,
    /// Orphan blobs (no `blobs` row) unlinked.
    pub removed: usize,
    /// Bytes reclaimed by the sweep.
    pub bytes_reclaimed: u64,
}

/// Difference between the derived SQLite blob index and committed entry
/// metadata, which is the store's authoritative reference graph (#819).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlobIndexDrift {
    /// `entry_blobs` rows that are missing, stale, or have the wrong count.
    pub entry_mappings: usize,
    /// `blobs` rows that are missing, stale, or have the wrong size/refcount.
    pub blobs: usize,
}

impl BlobIndexDrift {
    pub fn total(self) -> usize {
        self.entry_mappings + self.blobs
    }
}

#[derive(Default)]
struct AuthoritativeBlobIndex {
    entry_mappings: std::collections::BTreeMap<(String, String), i64>,
    blobs: std::collections::BTreeMap<String, (i64, i64)>,
}

/// The local content-addressed store.
pub struct ArtifactStore<P: ArtifactPolicy> {
    policy: std::marker::PhantomData<P>,
    config: Config,
    options: StoreOptions,
    /// Through [`Self::db`]: its own connection, or one it shares with the
    /// process's other stores, statement by statement ([`crate::index_pool`]).
    db: crate::index_pool::IndexConn,
    /// Write slice and pause for eviction sweeps: [`EVICTION_WRITE_SLICE`]
    /// and [`EVICTION_WRITE_PAUSE`] outside tests.
    eviction_pacing: (Duration, Duration),
    /// [`RANKING_FRESH_FOR`], shorter in tests.
    ranking_fresh_for: Duration,
    /// [`SIZE_SWEEP_WALK_BUDGET`], shorter in tests.
    size_sweep_walk_budget: Duration,
    /// Opened by [`Self::open_read_only`]: lookups and restores only.
    read_only: bool,
    /// Where [`Self::get`] sends a hit's access stamp instead of writing it
    /// ([`Self::send_hit_stamps_to`]).
    hit_stamps: Option<HitStampSink>,
    /// Where an input prediction read sends the row's daily use stamp
    /// instead of writing it ([`Self::send_prediction_touches_to`]).
    prediction_touches: Option<PredictionTouchSink>,
    /// Entries whose access stamp someone holds and has not written yet
    /// ([`Self::pin_entries_with`]); eviction keeps them like freshly
    /// stamped ones.
    pending_pins: Option<PendingPins>,
    /// Where memo rows go that this store's index was too busy to take
    /// ([`Self::send_busy_memo_rows_to`]).
    busy_memo_rows: Option<MemoRowSink>,
    /// How long this connection waits for a lock held elsewhere: what a call
    /// that waits with a timeout of its own gives back afterwards.
    busy_wait: std::cell::Cell<Duration>,
}

/// A file-hash memo row: `hash` is the content of the file at exactly
/// `fingerprint`. `redated` marks a [`FILE_HASH_RULE_REDATED`] row.
///
/// [`FILE_HASH_RULE_REDATED`]: crate::file_hash::FILE_HASH_RULE_REDATED
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoRow {
    pub fingerprint: crate::file_hash::FileFingerprint,
    pub hash: String,
    pub redated: bool,
}

/// Takes memo rows the index was too busy to take, and returns `true` when it
/// will write them ([`ArtifactStore::write_handed_memo_rows`]). `false` drops
/// them, as a busy index did before there was anywhere to send them.
pub type MemoRowSink = Box<dyn Fn(&[MemoRow]) -> bool + Send + Sync>;

/// The rows worth persisting of `verified` and `redated` ones: a smaller
/// file is hashed again faster than its row is read.
fn memo_rows(
    verified: &[(crate::file_hash::FileFingerprint, &str)],
    redated: &[(crate::file_hash::FileFingerprint, &str)],
) -> Vec<MemoRow> {
    verified
        .iter()
        .map(|row| (row, false))
        .chain(redated.iter().map(|row| (row, true)))
        .filter(|((fingerprint, _), _)| {
            fingerprint.size >= crate::file_hash::MIN_PERSISTED_HASH_BYTES
        })
        .map(|((fingerprint, hash), redated)| MemoRow {
            fingerprint: fingerprint.clone(),
            hash: (*hash).to_string(),
            redated,
        })
        .collect()
}

/// How long a store with a [`MemoRowSink`] waits for the index's write lock
/// before it hands its memo rows over: a restore that waited the full
/// [`MEMO_ROW_WAIT`] stalled its hit for that long and often lost the rows
/// all the same. When the sink does not take them (no daemon runs), the
/// store waits the full time after all.
const MEMO_ROW_HANDOFF_WAIT: Duration = Duration::from_millis(5);

/// How long a store without a sink waits before it drops its memo rows.
const MEMO_ROW_WAIT: Duration = Duration::from_millis(100);

/// The longest one bookkeeping transaction of many rows (memo rows, the
/// tombstone prune) holds the index's write lock before it commits and lets
/// the stores waiting for the lock in.
pub const WRITE_LOCK_HOLD: Duration = Duration::from_millis(100);

/// How long such a writer leaves the lock free between two of its
/// transactions: longer than the publish worker's 20 ms attempts and the
/// longest sleep of SQLite's busy handler below that (10 ms), so a store
/// already waiting gets in before the next transaction starts.
pub const WRITE_LOCK_YIELD: Duration = Duration::from_millis(25);

/// The rows of a memo write a busy index refused, after `written` rows that
/// it committed before the refusal.
#[derive(Debug)]
pub struct MemoRowsLeft {
    /// Rows committed before the refusal.
    pub written: usize,
    /// The rows not written, in their order.
    pub rows: Vec<MemoRow>,
    /// Why the index refused them.
    pub error: rusqlite::Error,
}

impl std::fmt::Display for MemoRowsLeft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} memo rows not written ({} written): {}",
            self.rows.len(),
            self.written,
            self.error
        )
    }
}

impl std::error::Error for MemoRowsLeft {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// What a write of many stamps left undone when the index refused it: the
/// first `written` are committed, the rest are not
/// ([`ArtifactStore::stamp_hits`], [`ArtifactStore::stamp_input_predictions`]).
#[derive(Debug)]
pub struct RowsLeft {
    /// Stamps committed before the refusal, from the front.
    pub written: usize,
    /// Why the index refused the rest.
    pub error: anyhow::Error,
}

impl std::fmt::Display for RowsLeft {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} written before: {:#}", self.written, self.error)
    }
}

impl std::error::Error for RowsLeft {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.error.as_ref())
    }
}

/// Note that a daemon took bookkeeping rows (memo rows, a target root,
/// prediction rows) a busy index refused. It holds for the current
/// invocation scope (`InvocationLinkScope`), else for the process.
pub fn note_bookkeeping_handed_off() {
    crate::link::note_bookkeeping_handed_off();
}

/// How long this invocation's next bookkeeping write waits for the index's
/// write lock: `wait`, or none once a daemon took rows a busy index refused
/// ([`note_bookkeeping_handed_off`]). A wrapper's memo rows, target root and
/// prediction rows each waited for the lock in turn (165 ms a unit in a
/// burst of misses on an index held 7 s of every 8.5 s), though the daemon
/// takes whatever they cannot write. Once it has taken some, each later
/// write only tries the lock and hands its rows on when another process
/// holds it. Without a daemon nothing is ever handed off, and every write
/// waits as before.
pub fn bookkeeping_wait(wait: Duration) -> Duration {
    if crate::link::bookkeeping_handed_off() {
        Duration::ZERO
    } else {
        wait
    }
}

/// Takes a hit's access stamp off the hit path: called with the entry's key
/// when [`ArtifactStore::get`] would stamp it, and returns `true` when it has
/// taken the stamp and will write it ([`ArtifactStore::stamp_hits`]), so the
/// hit writes nothing. `false` makes the hit stamp the index itself.
pub type HitStampSink = Box<dyn Fn(&str) -> bool + Send + Sync>;

/// Takes an input prediction row's daily use stamp off the read path: called
/// with the row's identity and the time of the read when
/// [`crate::file_hash::FileHashCache::get_input_prediction`] would refresh its
/// `last_used`, and returns `true` when it has taken the stamp and will write
/// it ([`ArtifactStore::stamp_input_predictions`]), so the read writes
/// nothing. `false` makes the read stamp the row itself.
pub type PredictionTouchSink = Box<dyn Fn(&str, i64) -> bool + Send + Sync>;

/// Says whether an entry's access stamp is taken but not yet written: such an
/// entry may be mid-restore, so eviction must keep it
/// ([`ArtifactStore::pin_entries_with`]).
pub type PendingPins = std::sync::Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// How recently an entry must have been accessed for eviction to treat it as
/// "pinned by a live build" and skip it (kunobi-ninja/kache#326, #182).
///
/// A cache hit bumps `last_accessed` immediately before the wrapper hardlinks
/// the entry's blobs into the build, so any entry touched within this window may
/// be **mid-restore**. The window only has to outlast a single restore
/// (hardlink/reflink/read — milliseconds; once linked, the target file owns its
/// own inode and is immune to a later blob unlink), so 2 minutes is generous
/// headroom on a slow disk while staying far below any sensible cache lifetime.
pub const EVICTION_IDLE_GRACE: Duration = Duration::from_secs(120);

/// How long an automatic sweep keeps an entry the remote delivered, used or
/// not (kunobi-ninja/kache#1008). A CI job imports a warm set, then runs
/// several cargo commands; an upload between them used to evict whatever the
/// job had not touched for [`EVICTION_IDLE_GRACE`], and the next command
/// downloaded it again or missed. Six hours covers the longest GitHub-hosted
/// job, and bounds how long a long-lived daemon keeps imports nobody used.
pub const IMPORT_PIN: Duration = Duration::from_secs(6 * 3600);

/// Who started a sweep. Automatic sweeps (after an upload, on a size hint,
/// the daemon's timer, the detached worker) keep recent imports; a sweep the
/// user asked for does not, so `kache gc` can always get back under budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SweepOrigin {
    Automatic,
    Requested,
}

impl SweepOrigin {
    /// Seconds within which an import is kept, or `None` when imports get
    /// no protection beyond [`EVICTION_IDLE_GRACE`].
    fn import_pin_secs(self) -> Option<i64> {
        match self {
            SweepOrigin::Automatic => Some(IMPORT_PIN.as_secs() as i64),
            SweepOrigin::Requested => None,
        }
    }
}

/// A hit re-stamps `last_accessed` only when the previous stamp is at least
/// this old: well inside [`EVICTION_IDLE_GRACE`], so a restore in flight is
/// still pinned, and rare enough that concurrent hits stop contending for
/// the index's write lock.
pub const HIT_STAMP_INTERVAL: Duration = Duration::from_secs(30);

/// Longest a hit waits for the index to stamp its access time
/// ([`Store::get`]).
pub const HIT_STAMP_BUSY_WAIT: Duration = Duration::from_millis(100);

/// How long a registered incremental directory's row counts as fresh, so the
/// units of a build do not rewrite it ([`Store::remember_incremental_dir`]).
pub const INCREMENTAL_DIR_REFRESH: Duration = Duration::from_secs(300);

/// Write-lock time an eviction sweep may spend on removals before it pauses.
///
/// SQLite's write lock is not fair. A build's `put` that finds it taken
/// sleeps in the busy handler, polling at most every 100 ms, while a sweep
/// takes the lock again microseconds after each commit. Without pauses, a
/// build's `put` waited for most of the sweep.
pub const EVICTION_WRITE_SLICE: Duration = Duration::from_millis(50);

/// How long an eviction sweep stands off the write lock after each
/// [`EVICTION_WRITE_SLICE`], or after it lost the lock to another writer.
/// Longer than the busy handler's 100 ms poll interval, so every waiting
/// writer polls at least once while the lock is free.
pub const EVICTION_WRITE_PAUSE: Duration = Duration::from_millis(150);

/// How long a sweep on a low disk walks one ranking of the store before it
/// ranks again. Entries written after the ranking are not in it, and on a
/// disk builds fill at 3 GiB a minute those are the ones worth evicting;
/// ranking again takes 11-73 s of a 12 GB index.
pub const RANKING_FRESH_FOR: Duration = Duration::from_secs(300);

/// How long an automatic size sweep walks its ranking, removing entries,
/// before it stops and leaves the rest to the next automatic sweep (the
/// wrapper's check comes every five minutes while builds run). Without it
/// one sweep held `gc.lock` for as long as its rows took: the first sweep
/// after an upgrade walks every row of a dead key version, which on one
/// store was some 276k rows. The ranking before the walk is not counted.
/// A disk short of space keeps the sweep going.
///
/// Long enough for one sweep to matter: each sweep also ranks the whole store
/// (1-4 minutes on a busy machine, 2026-10-31), and a walk of 30 s removed
/// 3-15 GB, about what builds added before the next one, so sweeps never
/// reached the target and ran back to back. Nothing of a build's waits on
/// `gc.lock`; removals pace their index writes either way.
pub const SIZE_SWEEP_WALK_BUDGET: Duration = Duration::from_secs(180);

/// Paces an eviction sweep's writes so build processes waiting on the index
/// write lock get it between slices.
#[derive(Debug)]
struct EvictionWritePacer {
    slice: Duration,
    pause: Duration,
    held: Duration,
}

impl EvictionWritePacer {
    fn new(slice: Duration, pause: Duration) -> Self {
        Self {
            slice,
            pause,
            held: Duration::ZERO,
        }
    }

    /// Record a removal that wrote to the index. Returns the pause to take
    /// once the sweep has spent a full slice writing.
    fn after_write(&mut self, took: Duration) -> Option<Duration> {
        self.held += took;
        if self.held < self.slice {
            return None;
        }
        self.held = Duration::ZERO;
        Some(self.pause)
    }

    /// Another writer holds the lock: stand off for a full pause.
    fn after_contention(&mut self) -> Duration {
        self.held = Duration::ZERO;
        self.pause
    }
}

/// Maximum entries visited by one legacy metadata backfill pass.
/// Compile costs also have a one-second soft budget and are fetched in small
/// pages. Blob-reference recovery shares the entry limit. The daemon runs GC
/// on a separate connection, so metadata reads do not hold its Store mutex.
const COMPILE_TIME_BACKFILL_BATCH: i64 = 10_000;

/// Deletes the blobs of one entry whose refcount dropped to zero. A batch
/// import runs it once per entry while it holds the index write lock, so it
/// must find the entry's blobs through indexes, never by scanning `blobs`.
const DELETE_ENTRY_UNREFERENCED_BLOBS: &str = "DELETE FROM blobs
     WHERE refcount <= 0 AND hash IN (
         SELECT hash FROM entry_blobs WHERE cache_key = ?1
     )";

/// How long a post-eviction demand record is kept (kunobi-ninja/kache#594).
///
/// A tombstone earns its keep by answering "was this key wanted again soon
/// after we dropped it". Two weeks comfortably covers the branch-switch and
/// dependency-bump cycles that make a key go permanently dead, after which the
/// row is only consuming space. One row is ~100 bytes, so even a store
/// evicting tens of thousands of entries a fortnight stays in the low
/// megabytes.
pub const TOMBSTONE_RETENTION_DAYS: u64 = 14;

/// How long one transaction of the tombstone prune deletes rows before it
/// commits: it holds the index's write lock this long, plus one row and the
/// commit.
const PRUNE_LOCK_HOLD: Duration = Duration::from_millis(100);

/// How long the tombstone prune leaves the write lock free before each of
/// its transactions: a little longer than the longest sleep (100 ms) of
/// SQLite's default busy handler between tries, the poll interval of a
/// writer that has already waited a while.
const PRUNE_LOCK_GAP: Duration = Duration::from_millis(110);

/// Default maximum wait for another process to publish a key it is building.
pub const BUILD_LOCK_TIMEOUT: Duration = Duration::from_secs(600);
const BUILD_LOCK_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// How long a waiter sleeps before its next `try_lock`: 1 ms, doubling up to
/// [`BUILD_LOCK_POLL_INTERVAL`]. A fixed 100 ms poll cost every waiter half
/// of that on each hand-off; in a six-job cold cell that was 350 s of sleep
/// per cell, more than the compiles being waited for.
pub fn lock_poll_interval(attempt: u32) -> Duration {
    Duration::from_millis(1u64 << attempt.min(7)).min(BUILD_LOCK_POLL_INTERVAL)
}

/// Cross-process advisory lock held through an open file handle.
///
/// Lock files persist after release. Unlinking an advisory lock file can split
/// contenders across the unlinked inode and a newly-created inode, allowing
/// two processes to both believe they hold the same lock. Only
/// [`Store::sweep_stale_key_locks`] unlinks one, and only while holding it;
/// every acquisition then checks that the path still names the file it
/// locked, and starts over when it does not.
pub struct StoreLock {
    file: fs::File,
    path: PathBuf,
    /// The storing mark this holder wrote ([`StoreLock::mark_storing`]),
    /// removed before the lock is released.
    storing: Option<PathBuf>,
    /// The note this holder left beside the lock ([`StoreLock::mark_note`]),
    /// removed before the lock is released.
    note: Option<PathBuf>,
    /// Taken with the pid write ([`StoreLock::try_acquire_unmarked`] is
    /// not): only such a lock clears a dead holder's mark and note, so only
    /// such a lock may leave one.
    marked: bool,
}

/// Lock guard for a cache key. Dropping it releases the OS lock.
pub type KeyLock = StoreLock;

/// [`ArtifactStore::try_lock`] in the store directory `store_dir`, without
/// opening its index: the key's lock is a file of its own.
pub fn try_lock_key_in(store_dir: &Path, cache_key: &str) -> Result<Option<KeyLock>> {
    StoreLock::try_acquire(&entry_path_in_store_dir(store_dir, cache_key).with_extension("lock"))
}

/// The storing mark beside a lock file: `<key>.storing` beside
/// `<key>.lock`, holding the process id of the holder that stores the
/// key's entry ([`StoreLock::mark_storing`]). A file of its own because
/// Windows refuses other processes a read of a locked file's bytes.
fn storing_mark_path(lock_path: &Path) -> PathBuf {
    lock_path.with_extension("storing")
}

/// The note beside a lock file ([`StoreLock::mark_note`]): a file of its own
/// for the same reason as the storing mark.
fn note_path(lock_path: &Path) -> PathBuf {
    lock_path.with_extension("note")
}

/// Whether a holder of `cache_key`'s lock in `store_dir` is storing its
/// entry right now: a wrapper registering the compile it just ran, or the
/// daemon finishing a hand-off it accepted. Such an entry is committed
/// within moments, so a lookup that missed it is better off waiting for the
/// commit ([`ArtifactStore::wait_for_committed_with_timeout`]) than
/// compiling the unit again.
///
/// The mark is a hint, never ownership: no mark, a mark whose process has
/// exited, or a lock nobody holds (taken here and dropped at once, which
/// also removes the stale mark) answers `false`, and a mark that outlives
/// its holder otherwise (a reused process id) costs at most one bounded
/// wait. A key with no mark answers `false` without creating a lock file.
pub fn key_store_in_flight(store_dir: &Path, cache_key: &str) -> bool {
    let path = entry_path_in_store_dir(store_dir, cache_key).with_extension("lock");
    let Ok(content) = fs::read_to_string(storing_mark_path(&path)) else {
        return false;
    };
    // A mark caught between its creation and its write names nobody yet:
    // its holder is alive and storing.
    if let Ok(pid) = content.trim().parse::<u32>()
        && !process_is_alive(pid)
    {
        return false;
    }
    matches!(StoreLock::try_acquire(&path), Ok(None))
}

/// Whether process `pid` still runs, where the platform can tell; `true`
/// when it cannot (the caller's wait is bounded).
#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return true;
    };
    if pid <= 0 {
        return true;
    }
    // Signal 0 checks existence and permission only; EPERM means it runs
    // under another user.
    let signalled = unsafe { libc::kill(pid, 0) } == 0;
    signalled || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Whether process `pid` still runs, where the platform can tell; `true`
/// when it cannot (the caller's wait is bounded).
#[cfg(windows)]
fn process_is_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, GetLastError};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // GetExitCodeProcess's code for a process that has not exited.
    const STILL_ACTIVE: u32 = 259;
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // No such process; anything else (access denied) means it exists.
        return unsafe { GetLastError() } != ERROR_INVALID_PARAMETER;
    }
    let mut code = 0u32;
    let queried = unsafe { GetExitCodeProcess(handle, &mut code) } != 0;
    unsafe { CloseHandle(handle) };
    !queried || code == STILL_ACTIVE
}

#[cfg(not(any(unix, windows)))]
fn process_is_alive(_pid: u32) -> bool {
    true
}

/// Where the daemon notes the rustc units whose entries it is storing.
const UNITS_IN_FLIGHT_DIR: &str = "units-in-flight";

/// How old a unit's in-flight note may be and still count: a hand-off is
/// committed or failed within its batch's patience (seconds), so an older
/// note is one a daemon that died left behind.
const UNIT_IN_FLIGHT_FRESH: Duration = Duration::from_secs(600);

/// A note that a rustc unit's entry is being stored under `cache_key`
/// ([`unit_in_flight_in`]). Dropping it removes the note.
pub struct UnitInFlight {
    path: PathBuf,
}

impl Drop for UnitInFlight {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        if let Some(unit_dir) = self.path.parent() {
            // Fails while another key of the unit is in flight, as it should.
            let _ = fs::remove_dir(unit_dir);
        }
    }
}

/// A unit's directory of in-flight notes, for names Cargo gives a crate and
/// its `-C metadata` (nothing that could leave the directory).
fn unit_in_flight_dir(store_dir: &Path, crate_name: &str, unit: &str) -> Option<PathBuf> {
    let plain = |name: &str| {
        !name.is_empty()
            && name.len() <= 128
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    };
    (plain(crate_name) && plain(unit)).then(|| {
        store_dir
            .join(UNITS_IN_FLIGHT_DIR)
            .join(format!("{crate_name}@{unit}"))
    })
}

/// Note that the entry of `crate_name`'s unit `unit` is being stored under
/// `cache_key` until the returned guard is dropped. The index learns a unit
/// only when its entry is committed, so a build that asks meanwhile whether
/// the store has ever held the unit would hear no, take its miss for
/// certain and compile without looking for the entry
/// ([`unit_in_flight_in`]). Best effort: `None` when the note cannot be
/// written.
pub fn mark_unit_in_flight_in(
    store_dir: &Path,
    crate_name: &str,
    unit: &str,
    cache_key: &str,
) -> Option<UnitInFlight> {
    let dir = unit_in_flight_dir(store_dir, crate_name, unit)?;
    if !cache_key.bytes().all(|byte| byte.is_ascii_hexdigit()) || cache_key.is_empty() {
        return None;
    }
    fs::create_dir_all(&dir).ok()?;
    let path = dir.join(cache_key);
    fs::write(&path, b"").ok()?;
    Some(UnitInFlight { path })
}

/// Whether an entry of `crate_name`'s unit `unit` is being stored right now
/// ([`mark_unit_in_flight_in`]), by a note younger than
/// [`UNIT_IN_FLIGHT_FRESH`].
pub fn unit_in_flight_in(store_dir: &Path, crate_name: &str, unit: &str) -> bool {
    let Some(dir) = unit_in_flight_dir(store_dir, crate_name, unit) else {
        return false;
    };
    let Ok(notes) = fs::read_dir(dir) else {
        return false;
    };
    notes.filter_map(Result::ok).any(|note| {
        note.metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age < UNIT_IN_FLIGHT_FRESH)
    })
}

/// Whether the store directory `store_dir` holds a `meta.json` for
/// `cache_key`. Without one nothing is committed under the key, whatever
/// the index says ([`ArtifactStore::contains`]); with one, only the index
/// can tell.
pub fn entry_meta_exists_in(store_dir: &Path, cache_key: &str) -> bool {
    entry_path_in_store_dir(store_dir, cache_key)
        .join("meta.json")
        .exists()
}

/// Lock guard for store-wide GC. Dropping it releases the OS lock.
pub type GcLock = StoreLock;

/// How often one acquisition reopens a lock file that was unlinked under it.
/// Each retry needs the sweep to unlink the same path again, and a file this
/// process just created is younger than [`KEY_LOCK_SWEEP_GRACE`], so the
/// second open already settles; the bound only keeps a broken filesystem
/// from spinning.
const LOCK_OPEN_ATTEMPTS: u32 = 4;

/// Does `path` still name the file `handle` refers to?
///
/// No: the path is gone or names another file, so the next contender will
/// lock something else and this handle excludes nobody. A handle with no
/// identity to compare (a platform without one) counts as current; the sweep
/// never unlinks there, see [`lock_file_is_at_path`].
fn lock_is_current(
    handle: std::io::Result<kache_fs::InodeId>,
    at_path: std::io::Result<kache_fs::InodeId>,
) -> bool {
    match (handle, at_path) {
        (Ok(handle), Ok(at_path)) => handle == at_path,
        (Ok(_), Err(_)) => false,
        (Err(_), _) => true,
    }
}

/// The sweep's stricter form: both identities known and equal.
fn lock_file_is_at_path(file: &fs::File, path: &Path) -> bool {
    match (
        kache_fs::handle_identity(file),
        kache_fs::file_identity(path),
    ) {
        (Ok(handle), Ok(at_path)) => handle == at_path,
        _ => false,
    }
}

impl StoreLock {
    fn open(path: &Path) -> Result<fs::File> {
        let parent = path
            .parent()
            .ok_or_else(|| anyhow::anyhow!("lock file has no parent: {}", path.display()))?;
        fs::create_dir_all(parent)?;
        Ok(fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?)
    }

    fn finish(mut file: fs::File, path: &Path, mark: bool) -> Result<Self> {
        // The pid is diagnostic (ownership is the OS lock's), but the write
        // also refreshes the mtime the key-lock and flight sweeps age by.
        if mark {
            use std::io::{Seek, SeekFrom, Write};
            file.set_len(0)?;
            file.seek(SeekFrom::Start(0))?;
            write!(file, "{}", std::process::id())?;
        }
        // A storing mark or note found while holding the lock is one a
        // holder that died left behind ([`StoreLock::mark_storing`],
        // [`StoreLock::mark_note`]). An unmarked lock never carries either,
        // so it skips the two unlinks (two path lookups per slot per scan).
        if mark {
            let _ = fs::remove_file(storing_mark_path(path));
            let _ = fs::remove_file(note_path(path));
        }
        Ok(Self {
            file,
            path: path.to_path_buf(),
            storing: None,
            note: None,
            marked: mark,
        })
    }

    /// Leave `note` beside the lock for peers that find it held
    /// ([`StoreLock::held_note`]): what this holder is doing, in a word or a
    /// digest. It goes when the lock is released; one a holder killed
    /// meanwhile left is removed by the next holder as it takes the lock.
    /// Best effort: a note that cannot be written reads as none.
    pub fn mark_note(&mut self, note: &str) {
        debug_assert!(
            self.marked,
            "an unmarked lock never clears a dead holder's note, so it must not leave one"
        );
        if !self.marked {
            return;
        }
        let path = note_path(&self.path);
        let tmp = path.with_extension(format!("note.{}", std::process::id()));
        if fs::write(&tmp, note).is_ok() && fs::rename(&tmp, &path).is_ok() {
            self.note = Some(path);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }

    /// The note the holder of the lock at `path` left
    /// ([`StoreLock::mark_note`]). Read while the lock is held, it is the
    /// current holder's, or none yet: a new holder removes its predecessor's
    /// before it writes its own.
    pub fn held_note(path: &Path) -> Option<String> {
        fs::read_to_string(note_path(path))
            .ok()
            .filter(|note| !note.is_empty())
    }

    /// Say beside the lock file that its holder now stores the key's entry,
    /// so a lookup that misses the entry meanwhile waits for it instead of
    /// compiling ([`key_store_in_flight`]). The mark goes when the lock is
    /// released, on every path out of the store, success or failure; a
    /// holder killed meanwhile leaves one that names an exited process.
    /// Best effort: a mark that cannot be written only costs that wait.
    pub fn mark_storing(&mut self) {
        debug_assert!(
            self.marked,
            "an unmarked lock never clears a dead holder's mark, so it must not leave one"
        );
        if !self.marked {
            return;
        }
        let mark = storing_mark_path(&self.path);
        if fs::write(&mark, std::process::id().to_string()).is_ok() {
            self.storing = Some(mark);
        }
    }

    /// Open, lock, then confirm the locked file is the one at `path`.
    ///
    /// `lock` returns false when the file is held elsewhere. `after_open`
    /// runs between the open and the lock, where an unlink by the sweep does
    /// its damage; production passes a no-op and tests stage the race there.
    /// With `mark`, the holder's pid is written into the file.
    fn acquire_current(
        path: &Path,
        mut lock: impl FnMut(&fs::File) -> Result<bool>,
        mut after_open: impl FnMut(),
        mark: bool,
    ) -> Result<Option<Self>> {
        for _ in 0..LOCK_OPEN_ATTEMPTS {
            let file = Self::open(path)?;
            after_open();
            if !lock(&file)? {
                return Ok(None);
            }
            if lock_is_current(
                kache_fs::handle_identity(&file),
                kache_fs::file_identity(path),
            ) {
                return Ok(Some(Self::finish(file, path, mark)?));
            }
            // Closing the handle releases the lock on the unlinked file.
        }
        anyhow::bail!(
            "lock file {} was replaced {LOCK_OPEN_ATTEMPTS} times while acquiring it",
            path.display()
        )
    }

    fn try_lock_file(file: &fs::File) -> Result<bool> {
        match file.try_lock() {
            Ok(()) => Ok(true),
            Err(std::fs::TryLockError::WouldBlock) => Ok(false),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    /// Wait for the OS lock and verify that its file still occupies `path`.
    /// Dropping the guard releases the lock; the marker file stays in place.
    pub fn acquire(path: &Path) -> Result<Self> {
        let lock = Self::acquire_current(
            path,
            |file| {
                file.lock()?;
                Ok(true)
            },
            || {},
            true,
        )?;
        lock.ok_or_else(|| anyhow::anyhow!("blocking lock on {} reported busy", path.display()))
    }

    pub fn try_acquire(path: &Path) -> Result<Option<Self>> {
        Self::acquire_current(path, Self::try_lock_file, || {}, true)
    }

    /// [`StoreLock::try_acquire`] without writing the holder's pid, which
    /// costs a filesystem transaction on every acquire. Use it for the
    /// scheduler's permit and recovery slots, taken on every compile. Not for
    /// a lock file a sweep ages by mtime: the pid write is what refreshes it.
    /// Nor for one that may carry a storing mark or a note: an unmarked lock
    /// neither clears a dead holder's nor leaves its own ([`Self::mark_storing`]
    /// and [`Self::mark_note`] do nothing on it; a debug build panics).
    pub fn try_acquire_unmarked(path: &Path) -> Result<Option<Self>> {
        Self::acquire_current(path, Self::try_lock_file, || {}, false)
    }

    fn wait_until_available(
        path: &Path,
        timeout: Duration,
        mut check: impl FnMut() -> Result<()>,
    ) -> Result<bool> {
        let start = std::time::Instant::now();
        let mut attempt = 0;
        loop {
            check()?;
            if let Some(lock) = Self::try_acquire(path)? {
                drop(lock);
                return Ok(true);
            }
            if start.elapsed() >= timeout {
                return Ok(false);
            }
            std::thread::sleep(
                lock_poll_interval(attempt).min(timeout.saturating_sub(start.elapsed())),
            );
            attempt += 1;
        }
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        // Before the unlock: the next holder never sees this holder's mark.
        if let Some(mark) = self.storing.take() {
            let _ = fs::remove_file(mark);
        }
        if let Some(note) = self.note.take() {
            let _ = fs::remove_file(note);
        }
        let _ = self.file.unlock();
    }
}

/// Result of claiming responsibility for a cache miss.
pub enum BuildClaim {
    /// This process owns the key and may compile it.
    Acquired(KeyLock),
    /// A peer committed the key after the caller's cache lookup.
    Committed(Box<EntryMeta>),
    /// Another process currently owns the key.
    Contended,
}

/// How aggressively a local cache hit re-hashes its blobs against their content
/// address before serving them, to catch silent on-disk corruption / bit rot /
/// a memo collision before it reaches the compiler as a wrong artifact
/// (kunobi-ninja/kache#332).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerifyRestores {
    /// Never re-hash (size check only). Default — verifying every hit costs an
    /// extra full read per blob.
    Off,
    /// Re-hash a deterministic 1-in-N fraction of hits, for cheap always-on
    /// background coverage that amortizes the cost across many restores.
    Sampled,
    /// Re-hash every blob on every hit.
    Always,
}

/// Policy owned by a store handle, independent of later process changes.
#[derive(Clone, Debug)]
pub struct StoreOptions {
    pub verify_restores: VerifyRestores,
    pub max_diagnostics_bytes: Option<usize>,
}

impl StoreOptions {
    /// Parse the invoking client's selectors without reading process state.
    pub fn from_env(var: impl Fn(&str) -> Option<String>) -> Self {
        Self {
            verify_restores: parse_verify_restores(var("KACHE_VERIFY_RESTORES").as_deref()),
            max_diagnostics_bytes: parse_max_diagnostics_bytes(
                var("KACHE_MAX_DIAGNOSTICS_BYTES").as_deref(),
            ),
        }
    }
}

/// One in this many hits is verified under [`VerifyRestores::Sampled`] (~6%).
const VERIFY_SAMPLE_RATE: u64 = 16;

/// Rolling counter that drives `Sampled` selection. Process-global so coverage
/// accrues over time (temporal sampling) rather than always (not) checking the
/// same entries.
static VERIFY_SAMPLE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Legacy process selector for `KACHE_VERIFY_RESTORES`. Store handles capture
/// their verification policy at open. The old boolean `1`/`true` maps to
/// `Always`, unset/`0`/`false`/`off` to `Off`.
pub fn verify_restores_mode() -> VerifyRestores {
    parse_verify_restores(std::env::var("KACHE_VERIFY_RESTORES").ok().as_deref())
}

/// Pure mapping from the env value to a mode (split out so it can be unit-tested
/// without touching process env).
fn parse_verify_restores(value: Option<&str>) -> VerifyRestores {
    match value {
        Some(v) if v.eq_ignore_ascii_case("sampled") => VerifyRestores::Sampled,
        Some(v)
            if v.eq_ignore_ascii_case("always") || v == "1" || v.eq_ignore_ascii_case("true") =>
        {
            VerifyRestores::Always
        }
        _ => VerifyRestores::Off,
    }
}

/// Whether THIS hit should be content-verified, given the configured mode.
/// `Sampled` advances the rolling counter so ~1/[`VERIFY_SAMPLE_RATE`] of hits
/// verify.
fn should_verify_this_restore(mode: VerifyRestores) -> bool {
    match mode {
        VerifyRestores::Off => false,
        VerifyRestores::Always => true,
        VerifyRestores::Sampled => VERIFY_SAMPLE_COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(VERIFY_SAMPLE_RATE),
    }
}

/// Optional cap (bytes) on the compiler diagnostics stored in an entry, from
/// `KACHE_MAX_DIAGNOSTICS_BYTES`. `None` (default) stores them in full — a cache
/// hit replays exactly what the compile emitted, so warning gates behave
/// identically on a hit vs a miss (kunobi-ninja/kache#336). The cap is an opt-in
/// safety valve against a pathological stream (e.g. a noisy proc-macro) bloating
/// `meta.json`, accepting reduced fidelity only above the chosen size.
fn parse_max_diagnostics_bytes(value: Option<&str>) -> Option<usize> {
    value
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
}

/// Truncate diagnostics to `max` bytes (at a UTF-8 char boundary) with a marker
/// noting how much was dropped. Returns the input unchanged when under the cap
/// or uncapped (kunobi-ninja/kache#336).
fn cap_diagnostics(s: &str, max: Option<usize>) -> String {
    match max {
        Some(limit) if s.len() > limit => {
            let mut end = limit;
            while end > 0 && !s.is_char_boundary(end) {
                end -= 1;
            }
            let omitted = s.len() - end;
            format!(
                "{}\n[kache: diagnostics truncated, {omitted} bytes omitted (#336)]\n",
                &s[..end]
            )
        }
        _ => s.to_string(),
    }
}

fn zero_byte_is_valid_output<P: ArtifactPolicy>(store_name: &str, crate_types: &[String]) -> bool {
    P::allow_empty(store_name, crate_types)
}

/// Length-prefix a field before folding it into a hasher, so adjacent fields
/// cannot be transposed without changing the digest.
fn fold_field(h: &mut blake3::Hasher, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

fn emit_kinds_for_files<P: ArtifactPolicy>(files: &[CachedFile]) -> Vec<String> {
    let mut kinds: Vec<String> = files
        .iter()
        .filter_map(|f| P::emit_kind(&f.name))
        .map(str::to_string)
        .collect();
    kinds.sort();
    kinds.dedup();
    kinds
}

/// Compute a LOCAL content-dedup hash for an entry (the `content_hash` column,
/// used only by `evict_duplicate_entries`; never crosses the remote wire).
///
/// Folds a deterministically sorted list of `(relative name, content hash, size,
/// exec-bit)`, each field length-prefixed. The previous version folded only the
/// bare blob hashes and truncated to 16 hex, so two distinct entries differing
/// only by a name↔hash transposition or by which file carried the exec-bit could
/// collide — and dedup-by-content would then keep the wrong survivor
/// (kunobi-ninja/kache#324). Returns the full blake3 hex.
fn compute_content_hash(files: &[CachedFile]) -> String {
    let mut sorted: Vec<&CachedFile> = files.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.hash.cmp(&b.hash)));
    let mut h = blake3::Hasher::new();
    for f in &sorted {
        fold_field(&mut h, f.name.as_bytes());
        fold_field(&mut h, f.hash.as_bytes());
        fold_field(&mut h, &f.size.to_le_bytes());
        fold_field(&mut h, &[u8::from(f.executable)]);
    }
    h.finalize().to_hex().to_string()
}

const STORE_OPEN_MAX_ATTEMPTS: u32 = 6;
const STORE_OPEN_RETRY_DELAYS_MS: [u64; 5] = [25, 50, 100, 200, 250];

fn sqlite_open_retry_delay(attempt: u32) -> Duration {
    let idx = attempt.saturating_sub(1) as usize;
    Duration::from_millis(*STORE_OPEN_RETRY_DELAYS_MS.get(idx).unwrap_or(&250))
}

fn is_retryable_sqlite_open_error(err: &SqlError) -> bool {
    match err {
        SqlError::SqliteFailure(code, _) => matches!(
            code.code,
            ErrorCode::CannotOpen
                | ErrorCode::DatabaseBusy
                | ErrorCode::DatabaseLocked
                | ErrorCode::SystemIoFailure
        ),
        _ => false,
    }
}

fn initialize_db(db: &Connection, mode: IndexMode) -> rusqlite::Result<()> {
    // A new index starts incremental, so that its free pages go back to the
    // disk in short steps and never need a VACUUM (`index_compaction`). The
    // mode holds only if set before the file's first page is written: on an
    // empty file the pragma writes it itself, in a write transaction that a
    // second process creating the file at once may find busy (the open
    // retries). Only an empty file is asked: on another an incremental index
    // would have its header written again.
    let pages: i64 = db.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    if pages == 0 {
        db.execute_batch("PRAGMA auto_vacuum = INCREMENTAL")?;
    }
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.pragma_update(None, "synchronous", mode.resolve().pragma_value())?;
    // Let concurrent writers retry for up to 5 s instead of failing immediately
    // with SQLITE_BUSY -- critical when 300+ wrapper processes hit the DB in parallel.
    db.busy_timeout(INDEX_BUSY_WAIT)?;

    // Every statement below is a no-op on a current index, yet each one still
    // opens a write transaction, so every wrapper process queued behind
    // whichever miss was storing (hundreds of milliseconds per hit in a
    // contended cell). The generation stamped after the DDL says the schema
    // is current; bump [`INDEX_SCHEMA_GENERATION`] whenever a statement is
    // added or changed below. It cannot vouch for the memo rule columns
    // ([`crate::file_hash::has_rule_columns`]), so those are checked too.
    // Both checks only read.
    //
    // A higher generation is a newer release's stamp. Its schema holds every
    // statement below (they only ever add), so this release skips them as on
    // a current index, and never stamps its own generation over the newer
    // one: a build-script launcher keeps running the kache that installed it
    // until the script is rebuilt, so two releases open one store for a
    // while, and a downward stamp makes the newer one run its DDL again.
    let generation: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if generation >= INDEX_SCHEMA_GENERATION
        && crate::file_hash::has_rule_columns(db)?
        && crate::cc_memo::has_shadowing_column(db)?
        && crate::cc_memo::has_header_macros_table(db)?
        && has_registry_package_column(db)?
        && has_remote_put_at_column(db)?
    {
        return Ok(());
    }

    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS entries (
            cache_key TEXT PRIMARY KEY,
            crate_name TEXT NOT NULL,
            size INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL DEFAULT (datetime('now')),
            last_accessed TEXT NOT NULL DEFAULT (datetime('now')),
            hit_count INTEGER NOT NULL DEFAULT 0,
            committed INTEGER NOT NULL DEFAULT 0
        );",
    )?;

    // Migrations (idempotent -- ignore "duplicate column" errors)
    let _ = db.execute_batch("ALTER TABLE entries ADD COLUMN crate_type TEXT NOT NULL DEFAULT ''");
    let _ = db.execute_batch("ALTER TABLE entries ADD COLUMN profile TEXT NOT NULL DEFAULT ''");
    let _ =
        db.execute_batch("ALTER TABLE entries ADD COLUMN num_features INTEGER NOT NULL DEFAULT 0");
    let _ = db.execute_batch("ALTER TABLE entries ADD COLUMN content_hash TEXT");
    // Whether the entry's blobs and metadata were fsynced (deferred
    // durability). Rows from before the column were always flushed on put.
    let _ = db.execute_batch("ALTER TABLE entries ADD COLUMN durable INTEGER NOT NULL DEFAULT 1");
    db.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_entries_durability_pending
         ON entries(created_at, cache_key)
         WHERE committed = 1 AND durable = 0;",
    )?;
    // What a miss on this entry would cost to rebuild (kunobi-ninja/kache#594).
    // Recorded in every entry's meta.json since long before this column, so
    // pre-existing rows are backfilled by `backfill_compile_times` rather than
    // being stuck at the 0 default. Eviction cannot see meta.json, so without
    // this column the cache has no way to weigh what it is about to destroy.
    let _ = db
        .execute_batch("ALTER TABLE entries ADD COLUMN compile_time_ms INTEGER NOT NULL DEFAULT 0");
    compile_time_backfill::ensure_schema(db)?;
    // Cache-key recipe version for targeted reclamation after a key bump
    // (kunobi-ninja/kache#750). Legacy rows are `0` = unknown and remain usable
    // until the user explicitly requests a stale-schema sweep.
    let _ =
        db.execute_batch("ALTER TABLE entries ADD COLUMN key_schema INTEGER NOT NULL DEFAULT 0");

    compiler_gc::ensure_schema(db)?;

    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS blobs (
            hash     TEXT PRIMARY KEY,
            size     INTEGER NOT NULL,
            refcount INTEGER NOT NULL DEFAULT 1
        );",
    )?;

    // Which blobs each entry references (kunobi-ninja/kache#608). The mapping
    // otherwise lives only in per-entry meta.json files, which eviction cannot
    // afford to read for every candidate on every sweep. `refs` counts
    // references per *file*, not per unique hash (an entry listing the same
    // hash twice holds two of the blob's refcounts — see `adopt`/`remove`),
    // so "this entry holds the blob's last references" is `refs = refcount`.
    // Equality deliberately fails closed if refcounts and mappings ever drift
    // (e.g. the same-key republication races of #670): a drifted blob is
    // simply not counted reclaimable, never over-promised.
    // Pre-existing rows are backfilled by `backfill_entry_blobs` from the GC
    // sweep; ranking treats a not-yet-backfilled entry as it did before #608.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS entry_blobs (
            cache_key TEXT NOT NULL,
            hash      TEXT NOT NULL,
            refs      INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY (cache_key, hash)
        );
        CREATE INDEX IF NOT EXISTS idx_entry_blobs_hash ON entry_blobs(hash);",
    )?;
    // Answers "has this store ever held this unit" in one probe; a cold
    // compile uses it to skip the dep-info pre-pass (see
    // `FileHashCache::has_entry_for_unit`). `unit_id` is Cargo's `-C metadata`
    // hash, recorded after the put by the rustc wrapper; a row without one
    // stands for every unit of its crate name.
    let _ = db.execute_batch("ALTER TABLE entries ADD COLUMN unit_id TEXT NOT NULL DEFAULT ''");
    // `<name>@<version>` of the registry package a Rust entry was compiled
    // from, recorded with `unit_id`; NULL for anything else. Size-pressure
    // eviction takes entries no tracked checkout's lockfile lists first.
    let _ = db.execute_batch("ALTER TABLE entries ADD COLUMN registry_package TEXT");
    // When the remote delivered this entry, in unix seconds; NULL for an
    // entry this machine built. Automatic eviction keeps recent imports
    // (kunobi-ninja/kache#1008, see [`IMPORT_PIN`]).
    let _ = db.execute_batch("ALTER TABLE entries ADD COLUMN imported_at INTEGER");
    // When the remote's copy of this entry was last uploaded or renewed, in
    // unix seconds, as this store last saw it; NULL when it never looked.
    // A local hit asks the daemon to look again once it is older than
    // `remote_refresh_age_secs` ([`Store::remote_refresh_due`]).
    let _ = db.execute_batch("ALTER TABLE entries ADD COLUMN remote_put_at INTEGER");
    db.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_entries_crate_name ON entries(crate_name);
         CREATE INDEX IF NOT EXISTS idx_entries_crate_unit ON entries(crate_name, unit_id);",
    )?;

    // Post-eviction demand tracking (kunobi-ninja/kache#594).
    //
    // The question a cache eviction policy must answer is "will this key be
    // requested again", and a snapshot of the live store cannot answer it: the
    // entries it evicted are exactly the ones missing from it. So record what
    // was evicted, with the features the decision was made on, and mark the
    // row if a later lookup asks for that key. `demanded_at` NULL means "not
    // (yet) asked for since eviction".
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS eviction_tombstones (
            cache_key       TEXT PRIMARY KEY,
            evicted_at      TEXT NOT NULL DEFAULT (datetime('now')),
            policy          TEXT NOT NULL DEFAULT '',
            size            INTEGER NOT NULL DEFAULT 0,
            hit_count       INTEGER NOT NULL DEFAULT 0,
            idle_hours      REAL NOT NULL DEFAULT 0,
            compile_time_ms INTEGER NOT NULL DEFAULT 0,
            demanded_at     TEXT
        );",
    )?;
    // Shadow-policy verdict per eviction (kunobi-ninja/kache#594): which
    // candidate policy shadowed the sweep, and whether it agreed this entry
    // should go. NULL on rows from sweeps without a shadow. Idempotent
    // migrations, same pattern as the entries columns above.
    let _ = db.execute_batch("ALTER TABLE eviction_tombstones ADD COLUMN shadow_policy TEXT");
    let _ =
        db.execute_batch("ALTER TABLE eviction_tombstones ADD COLUMN shadow_would_evict INTEGER");
    // The other side of the shadow comparison (kunobi-ninja/kache#594): the
    // entries the shadow would have evicted that the live policy kept. Only
    // the first such sweep per key is kept, since that is when the shadow
    // would have removed it. Whether the build used one afterwards is read
    // later from `entries.hit_count` (or its tombstone), so the hit path
    // gains no write.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS shadow_victims (
            cache_key       TEXT PRIMARY KEY,
            swept_at        TEXT NOT NULL DEFAULT (datetime('now')),
            shadow_policy   TEXT NOT NULL,
            size            INTEGER NOT NULL DEFAULT 0,
            hit_count       INTEGER NOT NULL DEFAULT 0,
            compile_time_ms INTEGER NOT NULL DEFAULT 0
        );",
    )?;

    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS incremental_dirs (
            path      TEXT PRIMARY KEY,
            last_seen TEXT NOT NULL DEFAULT (datetime('now'))
        );",
    )?;

    // Machine-local build-output provenance (kunobi-ninja/kache#725). These
    // absolute paths stay in the local SQLite index and are never exported to
    // remote manifests or artifact metadata.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS target_roots (
            path           TEXT PRIMARY KEY,
            workspace_root TEXT NOT NULL,
            first_seen     INTEGER NOT NULL DEFAULT (unixepoch()),
            last_seen      INTEGER NOT NULL DEFAULT (unixepoch()),
            device         TEXT NOT NULL,
            inode          TEXT NOT NULL,
            rustc          TEXT,
            discovered     INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_target_roots_last_seen
            ON target_roots(last_seen);",
    )?;
    // The `rustc -vV` a target was last built by, so a new checkout's build
    // can be seeded only from targets its own compiler built.
    let _ = db.execute_batch("ALTER TABLE target_roots ADD COLUMN rustc TEXT");
    let _ = db
        .execute_batch("ALTER TABLE target_roots ADD COLUMN discovered INTEGER NOT NULL DEFAULT 0");

    crate::file_hash::ensure_file_hash_cache_schema(db)?;
    // Each ALTER above ignores its error, a busy index's as well as a
    // duplicate column's. Without the column this open stamps the generation
    // before it, so the next open runs the DDL again instead of trusting 17.
    let generation = if !has_registry_package_column(db)? {
        INDEX_SCHEMA_GENERATION - 2
    } else if !has_remote_put_at_column(db)? {
        INDEX_SCHEMA_GENERATION - 1
    } else {
        INDEX_SCHEMA_GENERATION
    };
    stamp_index_schema_generation(db, generation)
}

/// Whether `entries.registry_package` (generation 17) exists. An older
/// release stamps its own generation back and a failed ALTER leaves it out,
/// so the open checks the column as well as the number.
fn has_registry_package_column(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('entries')
                        WHERE name = 'registry_package')",
        [],
        |row| row.get(0),
    )
}

/// Whether `entries.remote_put_at` (generation 18) exists, checked for the
/// same reason as [`has_registry_package_column`].
fn has_remote_put_at_column(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('entries')
                        WHERE name = 'remote_put_at')",
        [],
        |row| row.get(0),
    )
}

/// Stamp `generation` ([`INDEX_SCHEMA_GENERATION`] once every statement took)
/// after the DDL, unless the index already carries it or a higher one.
///
/// The generation read at the top of [`initialize_db`] can be stale by now: a
/// newer release may have run its own DDL and stamped its number while ours
/// ran. So the stamp reads the generation again with the write lock held
/// (`BEGIN IMMEDIATE`) until it commits, and writes only when that number is
/// lower than ours. On a current index nothing is written, so the WAL does
/// not grow.
fn stamp_index_schema_generation(db: &Connection, generation: i64) -> rusqlite::Result<()> {
    let tx = rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate)?;
    let stamped: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if stamped < generation {
        tx.pragma_update(None, "user_version", generation)?;
    }
    tx.commit()
}

/// The `user_version` an index carries once every statement of
/// [`initialize_db`] has run. Bump it with any schema change.
///
/// 3: the boolean env-use memo became the versioned `source_env_dep_uses`.
/// 4: `idx_entries_crate_name`, the crate-presence probe behind deferred
///    discovery (#1117 added the index without bumping the generation, so an
///    index from before it never gained the index and the probe scanned).
/// 5: `entries.unit_id` and `idx_entries_crate_unit`, so the probe can tell
///    two units of one crate name apart (every build script is one name).
/// 6: `entries.imported_at`, so automatic eviction can keep what the remote
///    delivered for the job still running (#1008).
/// 7: `target_roots.rustc`, the compiler a tracked target was built by.
/// 8: `target_roots.discovered`, separating Git discovery from build activity.
/// 9: `file_hashes.rule` (`file_hash::FILE_HASH_RULE`), and for the C/C++
///    memo `cc_memo_inputs.proof`, `cc_mapped_hashes.rule` and
///    `cc_asm_scans.rule` (`cc_memo::CC_MEMO_RULE`). Adding them empties
///    those tables. The columns decide that, not this number, which an
///    older release stamps back each time it opens the index; nothing such
///    a release records is served. An index can carry 9 and still lack a
///    column (`file_hash::has_rule_columns`), so the open checks them too.
/// 10: persistent compile-cost backfill state and its pending-work index.
/// 11: `cc_header_scans` (#1638 added the table without a bump, so an index
///    already at 10 never gained it, and every C/C++ preprocess memo read,
///    which joins it, failed there).
/// 12: replace incompatible `record_json` prediction memos with the current
///    payload schema. Compiled cache entries are retained.
/// 13: `entries.rustc_version`, for explicit compiler-version cleanup.
/// 14: partial index for pending durability counts and ordered flush batches.
/// 15: `cc_preprocess_memos.shadowing`. An older release stamps 14 back, so
///    the open also checks for the column.
/// 16: `cc_header_macros`, checked for the same reason.
/// 17: `entries.registry_package`, for lockfile-aware eviction order;
///    checked for the same reason.
/// 18: `entries.remote_put_at`, when the remote's copy was last seen
///    uploaded, for refreshes on a hit; checked for the same reason.
///
/// A release that finds a higher number leaves it (and skips the DDL): the
/// stamp only ever goes up. Releases before this rule stamp their own number
/// back, so a newer one runs its DDL once more after such an open.
const INDEX_SCHEMA_GENERATION: i64 = 18;

/// Idle hours from which an entry no tracked lockfile lists counts as
/// outdated for size-pressure eviction (fork rule over kunobi-ninja/kache#2107).
///
/// A tracked target does not always name the workspace whose lockfile its
/// build read: on the build machine (2026-11-29) a checkout's
/// `target/lore-server` was tracked under `vendor/lore-storage`, which
/// resolves to the checkout's own `Cargo.lock`, and 146 of lore-server's
/// registry versions are only in `vendor/lore-server/Cargo.lock`; a
/// `vendor/gpui-base` build shares the checkout's target with 110 versions of
/// its own. Such entries would go first in every sweep. An entry used within
/// a day is in use whatever the lockfiles say, so only colder ones go first.
pub const OUTDATED_MIN_IDLE_HOURS: f64 = 24.0;

/// The registry packages tracked checkouts' lockfiles list
/// ([`ArtifactStore::live_registry_packages`]).
#[derive(Debug, Clone, Default)]
pub struct LiveRegistryPackages {
    /// Every `<name>@<version>` listed; `None` when it cannot be told.
    pub packages: Option<std::collections::HashSet<String>>,
    /// Distinct lockfiles read.
    pub lockfiles: usize,
    /// Time spent finding and reading them.
    pub elapsed: Duration,
    /// Why the set is unknown, for the sweep's log line.
    pub off: Option<String>,
    /// Candidates that carry a package, judged or not
    /// ([`ArtifactStore::eviction_candidates_ranking_outdated`]).
    pub entries_with_package: usize,
}

/// One line per size-pressure ranking: how many entries go first as
/// outdated and from what, or why none do.
fn log_outdated_ranking(
    candidates: &[crate::eviction::EntryFeatures],
    live: &LiveRegistryPackages,
) {
    let ms = live.elapsed.as_millis();
    let with_package = live.entries_with_package;
    if let Some(reason) = &live.off {
        tracing::info!(
            "gc: outdated ranking off ({reason}) after {ms} ms; {with_package} entries carry a \
             registry package"
        );
        return;
    }
    let (count, bytes) = candidates
        .iter()
        .filter(|entry| entry.outdated)
        .fold((0usize, 0i64), |(count, bytes), entry| {
            (count + 1, bytes.saturating_add(entry.size))
        });
    tracing::info!(
        "gc: {count} outdated entries ({:.1} GiB) ranked first; live set of {} packages from {} \
         lockfiles in {ms} ms; {with_package} entries carry a registry package",
        bytes as f64 / (1u64 << 30) as f64,
        live.packages.as_ref().map_or(0, |packages| packages.len()),
        live.lockfiles,
    );
}

/// Each `<name>@<version>` a `Cargo.lock` lists; `None` when it does not
/// parse or lists nothing.
fn locked_packages(lockfile: &str) -> Option<Vec<String>> {
    let lock = lockfile.parse::<toml::Table>().ok()?;
    let packages: Vec<String> = lock
        .get("package")?
        .as_array()?
        .iter()
        .filter_map(|package| {
            let name = package.get("name")?.as_str()?;
            let version = package.get("version")?.as_str()?;
            Some(format!("{name}@{version}"))
        })
        .collect();
    (!packages.is_empty()).then_some(packages)
}

/// What [`ArtifactStore::adopt_legacy_entry`] did for one entry.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Adoption {
    /// The entry's files, each re-hashed against its content address.
    pub files: usize,
    pub bytes: u64,
    pub verify: Duration,
    /// The new row, its blob references and its meta.json, or the hand-off
    /// of them ([`Registered::Deferred`]).
    pub register: Duration,
    pub outcome: AdoptionOutcome,
    /// The verified legacy entry's metadata, under the new key and version:
    /// what to restore from, whether or not its row is written yet. `None`
    /// when nothing was verified (another process held or had the key).
    pub meta: Option<EntryMeta>,
}

/// How an adoption ended ([`Adoption::outcome`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum AdoptionOutcome {
    /// This process verified and registered the entry.
    #[default]
    Adopted,
    /// Another process adopted or stored the key first: nothing was done.
    ByPeer,
    /// Another process holds the key's build lock (adopting or compiling
    /// it): nothing was hashed, and the caller's claim waits for it.
    Contended,
    /// Verified, and handed to a registrar that writes the row later
    /// ([`Registered::Deferred`]): restore from [`Adoption::meta`].
    Deferred,
}

/// One verified adoption to register ([`ArtifactStore::register_adoptions`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionRequest {
    pub legacy_key: String,
    pub legacy_version: u32,
    pub cache_key: String,
    pub crate_name: String,
}

/// What [`ArtifactStore::register_adoptions`] did with one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registered {
    Adopted,
    /// The key was committed already (a peer adopted or stored it).
    ByPeer,
    /// The legacy row, its meta.json or a blob is gone or does not bind.
    Refused,
    /// Handed to a registrar (the daemon's) that writes it later and holds
    /// the key's build lock, marked storing, until then (lane KACHE-W23):
    /// nobody waits for the index on the build's critical path.
    Deferred,
}

/// Idle hours added to an entry of an earlier key version when it is ranked
/// for eviction (lane KACHE-W20 prototype), whose hit count is ranked as 0
/// (lane KACHE-W25: the size score divides hits by idleness, so hits alone
/// could still outrank a live entry): every policy ranks by idleness, so an
/// entry no key bridge adopted goes before any entry of this version, and
/// an upgrade never keeps two generations side by side over the cap. An
/// adopted entry's legacy row shares its blobs: removing it frees the row.
const STALE_KEY_SCHEMA_IDLE_HOURS: f64 = 1.0e6;

/// SQL over an `entries` row: an earlier key version than its own
/// component's ([`kache_format::KeyComponent`]) stored it, so no key of this
/// release reaches it except through a key bridge. `0` (unrecorded) is not
/// stale here: only `kache gc --stale-schema` takes those.
fn stale_key_schema_sql() -> String {
    format!(
        "(key_schema > 0 AND key_schema < {})",
        kache_format::KeyComponent::key_version_sql()
    )
}

/// The hit path's read of a row: seconds since its last stamp, and whether
/// it is stale ([`stale_key_schema_sql`]).
static HIT_AGE_AND_STALE_SQL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
    format!(
        "SELECT strftime('%s', 'now') - strftime('%s', last_accessed), {} FROM entries \
         WHERE cache_key = ?1",
        stale_key_schema_sql()
    )
});

/// Before `cache_key` gives back `releases` (per blob, the references its
/// release is about to subtract), raise the refcount of each blob that
/// release could take to zero to at least the references every other
/// mapping holds on it plus the release's own. Returns how many it raised.
///
/// A mapping can exist for references nobody counted (an older backfill
/// mapped legacy entries before their migration). Subtracting from a count
/// that only covers the other owners would take one of theirs, and the blob
/// would be reclaimed while they still need it. Flooring first can only
/// retain too much, which the blob-index reconcile corrects.
///
/// The floor compares against what this release subtracts, not against the
/// mapping: a removal subtracts one per file its meta.json lists, which a
/// drifted mapping may count differently. A count above the release stays
/// above zero, and only a blob row at zero is deleted and unlinked, so such
/// a blob is left as it is and summing its mappings is skipped: for a blob
/// most entries share (the empty file: 503k mappings on one store) that sum
/// cost about 0.2 s under the write lock on every removal. Whichever later
/// release could take the count to zero floors it then, against the
/// mappings left at that time.
fn floor_blob_refs_before_release<'a>(
    conn: &rusqlite::Connection,
    cache_key: &str,
    releases: impl IntoIterator<Item = (&'a str, i64)>,
) -> rusqlite::Result<usize> {
    let mut raised = 0;
    for (hash, release) in releases {
        let refcount: Option<i64> = conn
            .prepare_cached("SELECT refcount FROM blobs WHERE hash = ?1")?
            .query_row(params![hash], |row| row.get(0))
            .optional()?;
        // No row: nothing to subtract from and nothing to unlink.
        let Some(refcount) = refcount.filter(|&refcount| refcount <= release) else {
            continue;
        };
        let others: i64 = conn
            .prepare_cached(
                "SELECT COALESCE(SUM(refs), 0) FROM entry_blobs \
                 WHERE hash = ?1 AND cache_key <> ?2",
            )?
            .query_row(params![hash, cache_key], |row| row.get(0))?;
        let floor = others.saturating_add(release);
        if refcount < floor {
            conn.prepare_cached("UPDATE blobs SET refcount = ?2 WHERE hash = ?1")?
                .execute(params![hash, floor])?;
            raised += 1;
        }
    }
    Ok(raised)
}

/// Give back every blob reference `cache_key`'s current mapping holds, then
/// drop the mapping. Blob rows released to zero are deleted so they do not
/// read as index drift; their files stay for the orphan sweep, or for the
/// caller's own re-reference. The floor below already keeps the subtraction
/// at or above zero; `MAX(0, ..)` stays as a second guard.
///
/// The mapping is the only record of what a generation holds once its
/// meta.json has been replaced, so dropping it without this release strands
/// the refcounts: no entry owns them and no eviction can reach them.
///
/// Call it before taking the new generation's references. A mapping can
/// name a blob that has no row (nothing was ever counted for it); released
/// afterwards, that mapping would consume the reference just taken and
/// delete the new generation's row.
/// Unlink the blob `blob` (digest `hash`) when it is still the inode of
/// `snapshot` and no entry references it. Its bytes are no longer `hash`,
/// and a put of `hash` would otherwise adopt the file as it stands. `conn`
/// holds the index's write lock, under which every blob unlink happens.
fn discard_changed_blob(conn: &rusqlite::Connection, blob: &Path, hash: &str, snapshot: &Path) {
    let (Ok(blob_identity), Ok(snapshot_identity)) = (
        kache_fs::file_identity(blob),
        kache_fs::file_identity(snapshot),
    ) else {
        return;
    };
    if blob_identity != snapshot_identity {
        return;
    }
    let referenced = conn
        .query_row("SELECT 1 FROM blobs WHERE hash = ?1", [hash], |_| Ok(()))
        .optional();
    if matches!(referenced, Ok(None)) {
        unlink_blob(blob);
    }
}

fn release_entry_blob_refs(conn: &rusqlite::Connection, cache_key: &str) -> rusqlite::Result<()> {
    // What the subtraction below takes: this key's mapped references.
    let releases = conn
        .prepare_cached("SELECT hash, refs FROM entry_blobs WHERE cache_key = ?1")?
        .query_map(params![cache_key], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    floor_blob_refs_before_release(
        conn,
        cache_key,
        releases.iter().map(|(hash, refs)| (hash.as_str(), *refs)),
    )?;
    conn.execute(
        "UPDATE blobs
         SET refcount = MAX(0, refcount - COALESCE((
             SELECT refs FROM entry_blobs
             WHERE cache_key = ?1 AND hash = blobs.hash
         ), 0))
         WHERE hash IN (
             SELECT hash FROM entry_blobs WHERE cache_key = ?1
         )",
        params![cache_key],
    )?;
    conn.execute(DELETE_ENTRY_UNREFERENCED_BLOBS, params![cache_key])?;
    conn.execute(
        "DELETE FROM entry_blobs WHERE cache_key = ?1",
        params![cache_key],
    )?;
    Ok(())
}

/// Whether any file `meta` lists still sits in the entry directory rather
/// than in the blob store.
fn has_unmigrated_artifacts(entry_dir: &Path, meta: &EntryMeta) -> bool {
    meta.files.iter().any(|f| entry_dir.join(&f.name).exists())
}

/// Replace `cache_key`'s rows in `entry_blobs` with one row per unique hash
/// in `files`, `refs` counting per-file references (kunobi-ninja/kache#608).
/// Must run inside the caller's registration transaction so the mapping
/// commits atomically with the entry row and the blob refcounts it mirrors.
///
/// A publisher that may be replacing a generation calls
/// [`release_entry_blob_refs`] first, before it takes its own references.
fn record_entry_blobs(
    conn: &rusqlite::Connection,
    cache_key: &str,
    files: &[CachedFile],
) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM entry_blobs WHERE cache_key = ?1",
        params![cache_key],
    )?;
    for file in files {
        conn.execute(
            "INSERT INTO entry_blobs (cache_key, hash, refs) VALUES (?1, ?2, 1)
             ON CONFLICT(cache_key, hash) DO UPDATE SET refs = refs + 1",
            params![cache_key, file.hash],
        )?;
    }
    Ok(())
}

/// WAL pages ([`defer_wal_checkpoints`]) a compiler wrapper's connection lets
/// the log grow to before it checkpoints it itself: 256 MiB of 4 KiB pages.
/// The daemon checkpoints every 2 s, but readers can keep the log from being
/// reset for a minute, and a burst of builds wrote past 64 MiB between two
/// checkpoints on the build machine: with that threshold every commit then
/// checkpointed and fsynced again, in wrappers (374 times in 30 minutes). A
/// larger log costs nothing until something copies it.
pub const DEFERRED_AUTOCHECKPOINT_PAGES: i64 = 65_536;

static DEFER_WAL_CHECKPOINTS: AtomicBool = AtomicBool::new(false);

/// Leave this process's routine WAL checkpoints to the daemon.
///
/// SQLite checkpoints the log in whichever connection's commit takes it past
/// `wal_autocheckpoint` pages (1,000 by default), inside that commit: the
/// committing process copies the pages into the index and fsyncs it before
/// its statement returns. A compiler wrapper commits a hit's access stamp, its
/// memo rows and a miss's entry, so on a shared store about every
/// thousandth page written made some wrapper wait for the filesystem's
/// journal, 0.3-2 s on a busy disk, while Cargo waited for that unit.
/// Connections a process opens after this call checkpoint only once the log
/// reaches [`DEFERRED_AUTOCHECKPOINT_PAGES`]; the daemon checkpoints it
/// passively every few seconds ([`ArtifactStore::checkpoint_wal`]), so without
/// a daemon the log is still bounded.
pub fn defer_wal_checkpoints() {
    DEFER_WAL_CHECKPOINTS.store(true, Ordering::Relaxed);
}

pub fn open_index_db(db_path: &Path) -> Result<Connection> {
    open_index_db_reporting_recovery(db_path, IndexMode::default()).map(|(db, _)| db)
}

/// Like [`open_index_db`], but also reports whether the index had to be
/// recreated from scratch.
///
/// [`ArtifactStore::open`] needs to know: a freshly quarantined index has no rows, while
/// the blobs and every entry's `meta.json` are still on disk, so it can rebuild
/// the rows instead of silently presenting a cold cache (#415). Callers that
/// only need a connection use the wrapper above.
pub fn open_index_db_reporting_recovery(
    db_path: &Path,
    mode: IndexMode,
) -> Result<(Connection, bool)> {
    match try_open_index_db(db_path, mode) {
        Ok(db) => Ok((db, false)),
        // The index is a derived, rebuildable cache — the blobs plus each
        // entry's meta.json are the source of truth — so a corrupt index must
        // not brick every command (the #412 report: macOS + Linux writing one
        // WAL index on a shared home dir left it SQLITE_CORRUPT, and every
        // command then hard-failed). Recover under a lock (#415).
        Err(err) if is_corruption_error(&err) => recover_corrupt_index(db_path, mode, &err),
        Err(err) => Err(err.into()),
    }
}

/// Recover a corrupt index: quarantine the unusable files and recreate a fresh,
/// empty index so stats/report/compiles degrade gracefully instead of bricking
/// every command.
///
/// Returns `(connection, recovered)`. `recovered == true` tells [`ArtifactStore::open`]
/// the row set was lost and should be rebuilt from the entry `meta.json` files
/// still on disk, so the user does not silently drop to a cold cache (#415).
///
/// Serialized by a cross-process lock so two processes that both observed the
/// corrupt DB cannot clobber each other — without it, one could heal and write
/// entries while the other then renames that healthy DB aside (re-emptying it
/// and orphaning the just-written blobs). Under the lock we re-check first: a
/// peer may have already healed it, in which case we simply open the fresh DB
/// and report `false`, because that peer owns the rebuild.
fn recover_corrupt_index(
    db_path: &Path,
    mode: IndexMode,
    err: &SqlError,
) -> Result<(Connection, bool)> {
    // OS file lock, released automatically when the handle drops / the process
    // exits. Best-effort: on any lock failure we proceed unlocked, still guarded
    // by the re-check below.
    let _lock = acquire_index_recovery_lock(db_path);

    // Re-check under the lock: a peer may have healed it while we waited.
    match try_open_index_db(db_path, mode) {
        Ok(db) => return Ok((db, false)),
        Err(e) if is_corruption_error(&e) => {} // still corrupt: we heal it
        Err(e) => return Err(e.into()),
    }

    let quarantined = quarantine_corrupt_index(db_path)
        .with_context(|| format!("quarantining corrupt index {}", db_path.display()))?;
    tracing::warn!(
        path = %db_path.display(),
        quarantined = %quarantined.display(),
        "index database is corrupt ({err}); quarantined it and recreated an empty index. \
         Rebuilding the entry rows from the store; run `kache doctor` to inspect."
    );
    let db = try_open_index_db(db_path, mode)
        .map_err(anyhow::Error::from)
        .with_context(|| {
            format!(
                "recreating index database after quarantine {}",
                db_path.display()
            )
        })?;
    Ok((db, true))
}

/// Best-effort blocking lock that serializes index recovery across processes.
/// Returns the locked file handle (the lock lives as long as it is held); on any
/// error returns `None` and the caller proceeds unlocked.
fn acquire_index_recovery_lock(db_path: &Path) -> Option<fs::File> {
    let lock_path = index_sidecar_path(db_path, ".recovery-lock");
    let file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .ok()?;
    file.lock().ok()?;
    Some(file)
}

/// Open the index DB, retrying only *transient* open failures. Returns the raw
/// [`SqlError`] so [`open_index_db`] can distinguish corruption (which it
/// self-heals) from a genuine failure.
fn try_open_index_db(db_path: &Path, mode: IndexMode) -> std::result::Result<Connection, SqlError> {
    let mut last_error: Option<SqlError> = None;

    for attempt in 1..=STORE_OPEN_MAX_ATTEMPTS {
        match Connection::open(db_path).and_then(|mut db| {
            initialize_db(&db, mode)?;
            // Waiters for the write lock take turns in the order they came.
            let turn = crate::index_turns::install(&db, db_path, INDEX_BUSY_WAIT);
            // Each long hold of the write lock gets a line saying who held
            // it; each statement's end passes a turn that is over on.
            crate::lock_hold::watch(&mut db, turn)?;
            if DEFER_WAL_CHECKPOINTS.load(Ordering::Relaxed) {
                db.pragma_update(None, "wal_autocheckpoint", DEFERRED_AUTOCHECKPOINT_PAGES)?;
            }
            Ok(db)
        }) {
            Ok(db) => {
                share_index_files(db_path);
                return Ok(db);
            }
            Err(err)
                if attempt < STORE_OPEN_MAX_ATTEMPTS && is_retryable_sqlite_open_error(&err) =>
            {
                let delay = sqlite_open_retry_delay(attempt);
                tracing::debug!(
                    path = %db_path.display(),
                    attempt,
                    ?delay,
                    "retrying transient SQLite open failure: {err}"
                );
                last_error = Some(err);
                std::thread::sleep(delay);
            }
            Err(err) => {
                last_error = Some(err);
                break;
            }
        }
    }

    Err(last_error.expect("try_open_index_db must record an error before returning"))
}

/// In a store several accounts share through a group, let the group write
/// the index: SQLite creates it, its WAL and its SHM with mode 0644.
fn share_index_files(db_path: &Path) {
    let Some(gid) = db_path.parent().and_then(kache_fs::group_store_gid) else {
        return;
    };
    kache_fs::share_with_group(db_path, gid);
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = db_path.as_os_str().to_owned();
        sidecar.push(suffix);
        kache_fs::share_with_group(Path::new(&sidecar), gid);
    }
}

/// Ask the operating system why the index cannot be opened. SQLite reports
/// `SQLITE_CANTOPEN` for "Permission denied", "Too many open files" and
/// others alike, and its error carries no errno (#1698).
///
/// Checks the index and its `-wal` and `-shm` sidecars, in that order, and
/// describes the first one that is unusable. A missing file is fine: SQLite
/// can create it. This runs after the failed open, so a condition that has
/// cleared by then reports nothing.
///
/// It never opens any of the three files. On Unix, closing any descriptor for
/// a file drops every `fcntl` lock the process holds on that file. The daemon
/// keeps the index open while it opens more connections to it, so an open and
/// close here would release the locks of those connections and let another
/// process write in the middle of their transactions. `stat` and `access`
/// answer the same questions without a descriptor. When the files look fine,
/// [`index_dir_open_os_error`] checks whether the process can open anything.
#[cfg(unix)]
fn index_open_os_error(db_path: &Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;

    for suffix in ["", "-wal", "-shm"] {
        let mut path = db_path.as_os_str().to_os_string();
        path.push(suffix);
        let path = PathBuf::from(path);
        let metadata = match fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Some(format!("opening {} read/write: {error}", path.display())),
        };
        if !metadata.is_file() {
            return Some(format!(
                "opening {} read/write: not a regular file",
                path.display()
            ));
        }
        // `metadata` has already refused a path with a NUL byte, and such a
        // file cannot exist.
        let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            continue;
        };
        // One call per mode. The first refusal ends the search, so the errno
        // read below belongs to it.
        let refused = [libc::R_OK, libc::W_OK]
            .into_iter()
            // SAFETY: `c_path` is a NUL-terminated string that outlives the call.
            .any(|mode| unsafe { libc::access(c_path.as_ptr(), mode) } != 0);
        if refused {
            let error = std::io::Error::last_os_error();
            return Some(format!("opening {} read/write: {error}", path.display()));
        }
    }
    index_dir_open_os_error(db_path.parent().filter(|dir| !dir.as_os_str().is_empty())?)
}

/// Whether the process can open the directory that holds the index. This is
/// how the Unix probe notices "Too many open files" without opening the index:
/// SQLite takes no lock on the directory, so closing it again is harmless.
/// SQLite does not need to read the directory: it opens it only to sync it,
/// and ignores a failure there. So a directory that can be searched and not
/// read is named here even when it is not the cause.
#[cfg(unix)]
fn index_dir_open_os_error(dir: &Path) -> Option<String> {
    match fs::File::open(dir) {
        Ok(_) => None,
        Err(error) => Some(format!("opening {}: {error}", dir.display())),
    }
}

/// Ask the operating system why the index cannot be opened. SQLite reports
/// `SQLITE_CANTOPEN` for many different causes and its error carries no
/// errno (#1698).
///
/// Opens the index and its `-wal` and `-shm` sidecars read/write, in that
/// order, and describes the first failure. Never creates, truncates or writes
/// a file. A missing file is fine: SQLite can create it. This runs after the
/// failed open, so a condition that has cleared by then reports nothing.
///
/// Opening is safe here, unlike on Unix: a Windows lock belongs to the handle
/// that took it, and closing another handle to the same file leaves it alone.
/// Tests build it on every platform, so the Linux mutation run covers it.
#[cfg(any(test, not(unix)))]
fn index_open_os_error_by_opening(db_path: &Path) -> Option<String> {
    for suffix in ["", "-wal", "-shm"] {
        let mut path = db_path.as_os_str().to_os_string();
        path.push(suffix);
        let path = PathBuf::from(path);
        match fs::OpenOptions::new().read(true).write(true).open(&path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Some(format!("opening {} read/write: {error}", path.display())),
        }
    }
    None
}

/// Context for a failed index open: the path, plus what this platform's
/// probe finds, if anything.
fn index_open_failure_context(db_path: &Path) -> String {
    let context = format!("opening index database {}", db_path.display());
    #[cfg(unix)]
    let found = index_open_os_error(db_path);
    #[cfg(not(unix))]
    let found = index_open_os_error_by_opening(db_path);
    match found {
        Some(os_error) => format!("{context} (a direct check reports: {os_error})"),
        None => context,
    }
}

/// Whether a SQLite error means the database file itself is unusable
/// (`SQLITE_CORRUPT` / `SQLITE_NOTADB`) — the rebuildable-index case
/// [`open_index_db`] self-heals, as opposed to a transient open failure.
fn is_corruption_error(err: &SqlError) -> bool {
    matches!(
        err,
        SqlError::SqliteFailure(code, _)
            if matches!(code.code, ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
    )
}

/// Move a corrupt index and its WAL/SHM sidecars aside (to
/// `<name>.corrupt-<millis>-<pid>`) so a fresh index can be created in place.
/// The corrupt files are kept, not deleted, for forensics. The pid suffix keeps
/// concurrent self-healers from colliding on the same quarantine name.
fn quarantine_corrupt_index(db_path: &Path) -> Result<PathBuf> {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let file_name = db_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("index.db");
    let quarantine = db_path.with_file_name(format!(
        "{file_name}.corrupt-{millis}-{}",
        std::process::id()
    ));
    fs::rename(db_path, &quarantine)
        .with_context(|| format!("renaming corrupt index {} aside", db_path.display()))?;
    // Best-effort: move the WAL/SHM sidecars too so the fresh DB starts clean.
    for ext in ["-wal", "-shm"] {
        let from = index_sidecar_path(db_path, ext);
        if from.exists() {
            let _ = fs::rename(&from, index_sidecar_path(&quarantine, ext));
        }
    }
    Ok(quarantine)
}

/// One retained corrupt index file, including WAL/SHM sidecars.
#[derive(Debug, PartialEq, Eq)]
pub struct QuarantinedIndexFile {
    pub path: PathBuf,
    pub bytes: u64,
}

/// List forensic copies without opening or modifying the index. Ordinary GC
/// leaves these copies intact; an explicit full cache clear removes them.
pub fn quarantined_index_files(db_path: &Path) -> Result<Vec<QuarantinedIndexFile>> {
    let parent = db_path.parent().context("index path has no parent")?;
    let prefix = format!(
        "{}.corrupt-",
        db_path
            .file_name()
            .and_then(|n| n.to_str())
            .context("invalid index filename")?
    );
    let entries = match fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|n| n.strip_prefix(&prefix)) else {
            continue;
        };
        if !is_quarantine_suffix(suffix) {
            continue;
        }
        // Do not follow links or delete similarly named directories.
        let metadata = fs::symlink_metadata(entry.path())?;
        if metadata.is_file() {
            files.push(QuarantinedIndexFile {
                path: entry.path(),
                bytes: metadata.len(),
            });
        }
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

/// Another explicit cleaner may unlink a listed copy before we reach it.
/// Missing copies are already cleaned; other failures must reach the caller.
fn remove_quarantined_index_files(files: &[QuarantinedIndexFile]) -> Result<()> {
    for file in files {
        match fs::remove_file(&file.path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn is_quarantine_suffix(suffix: &str) -> bool {
    let suffix = suffix
        .strip_suffix("-wal")
        .or_else(|| suffix.strip_suffix("-shm"))
        .unwrap_or(suffix);
    let Some((millis, pid)) = suffix.split_once('-') else {
        return false;
    };
    [millis, pid]
        .into_iter()
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// The path of a SQLite sidecar (`-wal` / `-shm`): the suffix is appended to the
/// whole DB filename, not its extension.
fn index_sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut name = db_path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(suffix);
    db_path.with_file_name(name)
}

/// Outcome of [`ArtifactStore::rebuild_index_from_store`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RebuildStats {
    /// Entries whose rows were reconstructed from `meta.json`.
    pub entries_rebuilt: usize,
    /// Entry dirs that could not be registered: unreadable or unparseable
    /// `meta.json`, a missing or wrong-sized blob, or a row that already existed.
    pub entries_skipped: usize,
    /// Blob references registered (one per `meta.files` element, not per
    /// unique hash).
    pub blobs_registered: usize,
}

/// One prior build of a crate on this machine, from the local store's index
/// (kunobi-ninja/kache#617). Replaces a bare `(key, crate, dir)` tuple so the
/// planner can rank by rebuild cost and size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrateHistoryEntry {
    pub cache_key: String,
    pub crate_name: String,
    pub entry_dir: PathBuf,
    /// `None` when the index has no value: these columns default to 0 for rows
    /// predating their migrations, and a 0 read as a real measurement would
    /// rank an un-backfilled entry as worthless.
    pub compile_time_ms: Option<u64>,
    pub size_bytes: Option<u64>,
}

/// A non-positive SQLite column value means "not recorded", not "zero".
fn positive_or_none(value: i64) -> Option<u64> {
    (value > 0).then_some(value as u64)
}

impl<P: ArtifactPolicy> crate::file_hash::IndexSource for ArtifactStore<P> {
    fn index(&self) -> crate::index_pool::IndexGuard<'_> {
        self.db()
    }

    fn hand_prediction_touch(&self, identity: &str, now: i64) -> bool {
        self.prediction_touches
            .as_ref()
            .is_some_and(|sink| sink(identity, now))
    }
}

impl<P: ArtifactPolicy> ArtifactStore<P> {
    pub fn open(config: impl Into<Config>) -> Result<Self> {
        Self::open_with_options(
            config,
            StoreOptions::from_env(|name| std::env::var(name).ok()),
        )
    }

    pub fn open_with_options(config: impl Into<Config>, options: StoreOptions) -> Result<Self> {
        let config = config.into();
        fs::create_dir_all(&config.cache_dir)
            .with_context(|| format!("creating cache directory {}", config.cache_dir.display()))?;
        let store_dir = config.store_dir();
        fs::create_dir_all(&store_dir)
            .with_context(|| format!("creating store directory {}", store_dir.display()))?;

        let db_path = config.index_db_path();
        let pool = crate::index_pool::Pool::of(
            &db_path,
            false,
            config.index_mode.resolve().pragma_value(),
        );
        let (db, recovered) = match pool.as_ref().and_then(crate::index_pool::Pool::take) {
            Some(pooled) => {
                crate::index_turns::set_index_busy_wait(&pooled.db, INDEX_BUSY_WAIT)?;
                (pooled, false)
            }
            None => {
                let (db, recovered) = open_index_db_reporting_recovery(&db_path, config.index_mode)
                    .with_context(|| index_open_failure_context(&db_path))?;
                if recovered && let Some(pool) = &pool {
                    pool.forget();
                }
                (
                    crate::index_pool::Pooled::opened(db, &db_path, pool.is_some()),
                    recovered,
                )
            }
        };

        let store = Self {
            policy: std::marker::PhantomData,
            config: config.clone(),
            options,
            db: crate::index_pool::IndexConn::new(db, pool),
            eviction_pacing: (EVICTION_WRITE_SLICE, EVICTION_WRITE_PAUSE),
            ranking_fresh_for: RANKING_FRESH_FOR,
            size_sweep_walk_budget: SIZE_SWEEP_WALK_BUDGET,
            read_only: false,
            hit_stamps: None,
            prediction_touches: None,
            pending_pins: None,
            busy_memo_rows: None,
            busy_wait: std::cell::Cell::new(INDEX_BUSY_WAIT),
        };

        // A quarantined index comes back empty, but the blobs and every entry's
        // meta.json are still on disk, so the row set is reconstructible. Without
        // this the user silently drops from a warm cache to a cold one and
        // recompiles (or re-downloads) everything the old index knew about (#415).
        //
        // Best-effort: a rebuild failure must not turn a recovered-but-empty
        // index back into a hard open failure, which is the exact brick-every-
        // command behaviour recovery exists to prevent.
        if recovered {
            match store.rebuild_index_from_store() {
                Ok(stats) if stats.entries_rebuilt > 0 || stats.entries_skipped > 0 => {
                    tracing::warn!(
                        rebuilt = stats.entries_rebuilt,
                        skipped = stats.entries_skipped,
                        blobs = stats.blobs_registered,
                        "rebuilt the index from the store after corruption"
                    );
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(
                    "could not rebuild the index from the store after corruption: {e:#}"
                ),
            }
        }

        Ok(store)
    }

    /// Open another process's store for lookups and restores on a read-only
    /// mount, such as a CI container given the host's store through a `:ro`
    /// volume. The mount must enforce filesystem protection: SQLite can create
    /// WAL side files on a writable mount even with a read-only connection.
    ///
    /// A WAL-mode index needs existing `index.db-wal` and `index.db-shm` files.
    /// Missing files are refused before opening, but this check cannot prevent
    /// their owner from removing them concurrently. Do not use SQLite's
    /// immutable mode here: it would hide later commits in the live WAL.
    ///
    /// [`Self::get`] stamps no hit and evicts or migrates nothing. A damaged
    /// or legacy entry is a miss. Mutators return an error, or do nothing for
    /// best-effort maintenance and memo writes.
    pub fn open_read_only(config: impl Into<Config>) -> Result<Self> {
        Self::open_read_only_with_options(
            config,
            StoreOptions::from_env(|name| std::env::var(name).ok()),
        )
    }

    pub fn open_read_only_with_options(
        config: impl Into<Config>,
        options: StoreOptions,
    ) -> Result<Self> {
        Self::open_read_only_index(config.into(), options, false)
    }

    /// Open an additional reader alongside this process's live WAL store.
    /// Require the WAL files before opening and leave all access to the
    /// index itself to SQLite, which manages the process's POSIX locks.
    pub fn open_live_read_only(config: impl Into<Config>) -> Result<Self> {
        Self::open_read_only_index(
            config.into(),
            StoreOptions::from_env(|name| std::env::var(name).ok()),
            true,
        )
    }

    fn open_read_only_index(config: Config, options: StoreOptions, live_wal: bool) -> Result<Self> {
        let db_path = config.index_db_path();
        let missing_side = ["-wal", "-shm"].into_iter().find_map(|suffix| {
            let side = index_sidecar_path(&db_path, suffix);
            (!side.is_file()).then_some(side)
        });
        anyhow::ensure!(
            db_path.is_file(),
            "read-only store: no index at {}",
            db_path.display()
        );
        if let Some(side) = missing_side {
            // Closing even a read-only descriptor outside SQLite can drop
            // this process's locks. Only an external store can be probed to
            // see whether it uses rollback journaling.
            let needs_side_files = if live_wal {
                true
            } else {
                let mut header = [0u8; 20];
                use std::io::Read;
                let mut file = fs::File::open(&db_path).with_context(|| {
                    format!("read-only store: no index at {}", db_path.display())
                })?;
                file.read_exact(&mut header).with_context(|| {
                    format!(
                        "read-only store: reading the header of {}",
                        db_path.display()
                    )
                })?;
                // Byte 18 of the SQLite header is the write version: 2 is WAL.
                header[18] == 2
            };
            if needs_side_files {
                anyhow::bail!(
                    "read-only store: {} is in WAL mode and {} is missing (removed, or last \
                     closed by a Kache that did not keep it); a read-only open would create \
                     it",
                    db_path.display(),
                    side.display()
                );
            }
        }
        let busy_wait = READ_ONLY_BUSY_WAIT;
        let pool = crate::index_pool::Pool::of(&db_path, true, "");
        let db = match pool.as_ref().and_then(crate::index_pool::Pool::take) {
            Some(pooled) => {
                pooled.db.busy_timeout(busy_wait)?;
                pooled
            }
            None => {
                let db = open_read_only_connection(&db_path, busy_wait)?;
                crate::index_pool::Pooled::opened(db, &db_path, pool.is_some())
            }
        };
        Ok(Self {
            policy: std::marker::PhantomData,
            config,
            options,
            db: crate::index_pool::IndexConn::new(db, pool),
            eviction_pacing: (EVICTION_WRITE_SLICE, EVICTION_WRITE_PAUSE),
            ranking_fresh_for: RANKING_FRESH_FOR,
            size_sweep_walk_budget: SIZE_SWEEP_WALK_BUDGET,
            read_only: true,
            hit_stamps: None,
            prediction_touches: None,
            pending_pins: None,
            busy_memo_rows: None,
            busy_wait: std::cell::Cell::new(busy_wait),
        })
    }

    /// The index connection, for one statement or transaction. A pooled
    /// store ([`crate::index_pool`]) takes one here when it holds none: an
    /// idle one, else a new one. A new one that cannot be opened is an empty
    /// in-memory database, on which every statement fails as on an
    /// unreadable index, and is never pooled.
    fn db(&self) -> crate::index_pool::IndexGuard<'_> {
        self.db.get(self.busy_wait.get(), |key| {
            let opened = if key.read_only {
                open_read_only_connection(&key.path, READ_ONLY_BUSY_WAIT)
            } else {
                try_open_index_db(&key.path, self.config.index_mode).map_err(anyhow::Error::from)
            };
            match opened {
                Ok(db) => crate::index_pool::Pooled::opened(db, &key.path, true),
                Err(error) => {
                    tracing::warn!(
                        "reopening the index {} after a park failed: {error:#}",
                        key.path.display()
                    );
                    crate::index_pool::Pooled::unusable()
                }
            }
        })
    }

    /// Whether this store was opened by [`Self::open_read_only`].
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn refuse_write(&self, what: &str) -> Result<()> {
        if self.read_only {
            anyhow::bail!(
                "read-only store {}: refusing to {what}",
                self.config.cache_dir.display()
            );
        }
        Ok(())
    }

    /// [`Self::get`] on a read-only store: the same checks. What the read-write
    /// path would repair (evict a damaged entry, migrate a legacy one) is a
    /// miss, and no hit is stamped.
    fn get_read_only(&self, cache_key: &str) -> Result<Option<EntryMeta>> {
        if !self.contains(cache_key) {
            return Ok(None);
        }
        let entry_dir = self.entry_dir(cache_key);
        // The owner may evict the entry between the two reads: a miss.
        let Ok(content) = fs::read_to_string(entry_dir.join("meta.json")) else {
            return Ok(None);
        };
        let Ok(meta) = serde_json::from_str::<EntryMeta>(&content) else {
            return Ok(None);
        };
        if meta.files.iter().any(|f| entry_dir.join(&f.name).exists()) {
            return Ok(None);
        }
        let verify_content = !self.entry_is_durable(cache_key)
            || should_verify_this_restore(self.options.verify_restores);
        for cached_file in &meta.files {
            let blob = self.blob_path(&cached_file.hash);
            if validate_blob_metadata(&blob, cached_file.size).is_err() {
                return Ok(None);
            }
            if verify_content
                && !matches!(crate::file_hash::hash_file(&blob), Ok(ref h) if *h == cached_file.hash)
            {
                return Ok(None);
            }
            if !verify_content
                && blob_may_share_an_executable::<P>(cached_file, &meta.crate_types)
                && !self.shared_blob_holds(&blob, &cached_file.hash)
            {
                return Ok(None);
            }
        }
        Ok(Some(meta))
    }

    /// Whether `blob`, which may share its inode with a build output
    /// ([`ArtifactPolicy::allow_executable_hardlink`]), still holds `hash`'s
    /// bytes. A writer that ignores the read-only bit changes the inode's
    /// ctime, which nothing can set back, so the file-hash memo's row for the
    /// blob's exact fingerprint vouches for it without a read. Otherwise the
    /// blob is read; when it matches and its fingerprint had settled and did
    /// not move during the read, the row is written for the next hit (with a
    /// short wait: a busy index only costs that hit the read again).
    fn shared_blob_holds(&self, blob: &Path, hash: &str) -> bool {
        let observed = crate::file_hash::wall_clock_ns();
        let Ok(before) = crate::file_hash::FileFingerprint::from_path(blob) else {
            return false;
        };
        if self.file_hash_at(&before).as_deref() == Some(hash) {
            return true;
        }
        if !matches!(crate::file_hash::hash_file(blob), Ok(ref actual) if actual == hash) {
            return false;
        }
        if crate::file_hash::stamp_is_settled(&before, observed)
            && crate::file_hash::FileFingerprint::from_path(blob).is_ok_and(|after| after == before)
        {
            self.record_verified_file_hashes(&[(before, hash)]);
        }
        true
    }

    /// Persistent-cache lookup for one file's content hash — DB read only, no
    /// blake3. Lets the daemon's `HashFiles` path release the store lock before
    /// the expensive file read (#281). See [`crate::file_hash::FileHashLookup`].
    pub fn file_hash_lookup(&self, path: &Path) -> crate::file_hash::FileHashLookup {
        self.file_hash_cache().lookup_cached(path)
    }

    /// [`Self::file_hash_lookup`] that also takes a row whose stamp differs
    /// only by the ctime when the file is this store's blob of the row's hash
    /// ([`crate::memo_blob_proof`]). For content hashes of files a key reads.
    pub fn lookup_proving_blob(&self, path: &Path) -> crate::file_hash::FileHashLookup {
        self.file_hash_cache()
            .lookup_cached_proving_blob(path, &self.config.store_dir())
    }

    /// Record a freshly-computed file content hash (the miss arm of
    /// [`Self::file_hash_lookup`]); best-effort.
    pub fn file_hash_record(&self, fingerprint: &crate::file_hash::FileFingerprint, hash: &str) {
        if self.read_only {
            return;
        }
        self.file_hash_cache().record_cached(fingerprint, hash);
    }

    /// Associate an already-known content hash with the exact fingerprint the
    /// caller observed it at, avoiding a redundant read when the file becomes a
    /// compiler input (kunobi-ninja/kache#540). Unlike
    /// [`Self::record_known_file_hash`] this never re-stats the path, so a file
    /// overwritten between observation and this call cannot inherit the old
    /// content's hash.
    pub fn record_verified_file_hash(
        &self,
        fingerprint: &crate::file_hash::FileFingerprint,
        hash: &str,
    ) {
        if self.read_only {
            return;
        }
        self.file_hash_cache().record_verified(fingerprint, hash);
    }

    /// [`Self::record_verified_file_hash`] for every restored file of one
    /// hit, in one transaction with a short wait: the rows only save a later
    /// hash, so a busy index (a miss's store transaction elsewhere) does not
    /// stall the hit for them. They go to the [`MemoRowSink`] instead, or
    /// are dropped without one.
    pub fn record_verified_file_hashes(
        &self,
        restored: &[(crate::file_hash::FileFingerprint, &str)],
    ) {
        self.record_restored_file_hashes(restored, &[]);
    }

    /// [`Self::record_verified_file_hashes`] for outputs whose mtime was just
    /// set to the time Cargo re-dates them to after the unit
    /// ([`crate::file_hash::FILE_HASH_RULE_REDATED`]).
    pub fn record_redated_file_hashes(
        &self,
        redated: &[(crate::file_hash::FileFingerprint, &str)],
    ) {
        self.record_restored_file_hashes(&[], redated);
    }

    /// Both of the above for one hit, in one transaction: each takes the
    /// index's write lock, which a burst of hits and stores queues on.
    pub fn record_restored_file_hashes(
        &self,
        verified: &[(crate::file_hash::FileFingerprint, &str)],
        redated: &[(crate::file_hash::FileFingerprint, &str)],
    ) {
        if self.read_only {
            return;
        }
        let rows = memo_rows(verified, redated);
        if rows.is_empty() {
            return;
        }
        let wait = if self.busy_memo_rows.is_some() {
            bookkeeping_wait(MEMO_ROW_HANDOFF_WAIT)
        } else {
            MEMO_ROW_WAIT
        };
        let Err(mut left) = self.write_memo_rows(&rows, wait) else {
            return;
        };
        if self.hand_busy_memo_rows(&left.rows) {
            tracing::debug!(
                rows = left.rows.len(),
                "memo rows handed off (index busy): {}",
                left.error
            );
            return;
        }
        // Nowhere took them: wait as long as a store without a sink would.
        if wait < MEMO_ROW_WAIT {
            match self.write_memo_rows(&left.rows, MEMO_ROW_WAIT) {
                Ok(()) => return,
                Err(again) => left = again,
            }
        }
        tracing::debug!(
            rows = left.rows.len(),
            "memo rows not written (index busy): {}",
            left.error
        );
    }

    /// [`Self::record_verified_file_hashes`] for rows the caller's caller is
    /// waiting on: handed to the [`MemoRowSink`] first, whatever the index,
    /// and written here only when nothing takes them. A seeding memoises
    /// what it placed while Cargo waits for its target-info probe; on a busy
    /// journal that commit alone took 0.3-0.6 s, which the daemon's next
    /// flush pays instead.
    pub fn hand_off_verified_file_hashes(
        &self,
        verified: &[(crate::file_hash::FileFingerprint, &str)],
    ) {
        if self.read_only {
            return;
        }
        let rows = memo_rows(verified, &[]);
        if rows.is_empty() || self.hand_busy_memo_rows(&rows) {
            return;
        }
        self.record_verified_file_hashes(verified);
    }

    /// Write rows a [`MemoRowSink`] took, in transactions of at most
    /// [`WRITE_LOCK_HOLD`] each, each with a short wait. A row is written only while it still describes its file: the
    /// file's stamp is the row's, or for a re-dated row the row's but for a
    /// ctime at most [`REDATE_CTIME_WINDOW_NS`] later, with no row for the
    /// current stamp to overwrite. Any other row could never be served, and
    /// could replace one that can. Returns how many were written; a busy
    /// index returns the rows it did not take ([`MemoRowsLeft`]), for the
    /// caller to try again.
    ///
    /// [`REDATE_CTIME_WINDOW_NS`]: crate::file_hash::REDATE_CTIME_WINDOW_NS
    pub fn write_handed_memo_rows(&self, rows: &[MemoRow]) -> Result<usize, MemoRowsLeft> {
        if self.read_only {
            return Ok(0);
        }
        let live: Vec<MemoRow> = rows
            .iter()
            .filter(|row| self.handed_memo_row_applies(row))
            .cloned()
            .collect();
        if live.is_empty() {
            return Ok(0);
        }
        self.write_memo_rows(&live, MEMO_ROW_WAIT)?;
        Ok(live.len())
    }

    fn handed_memo_row_applies(&self, row: &MemoRow) -> bool {
        let recorded = &row.fingerprint;
        let Ok(current) = crate::file_hash::FileFingerprint::from_path(Path::new(&recorded.path))
        else {
            return false;
        };
        if current == *recorded {
            return true;
        }
        row.redated
            && current.size == recorded.size
            && current.mtime_ns == recorded.mtime_ns
            && current.inode == recorded.inode
            && current.ctime_ns >= recorded.ctime_ns
            && current.ctime_ns - recorded.ctime_ns <= crate::file_hash::REDATE_CTIME_WINDOW_NS
            && self.file_hash_at(&current).is_none()
    }

    /// Keep this store's index connection, and its place in line for the
    /// index's write lock, between waits that give up (a batch's short
    /// tries), until the guard drops.
    pub fn hold_index_place(&self) -> StoreIndexPlace<'_> {
        let db = self.db();
        StoreIndexPlace {
            _place: crate::index_turns::hold_index_place(&db),
            _db: db,
        }
    }

    /// Give the connection back its own busy timeout after a call that
    /// waited with another.
    fn give_back_busy_timeout(&self) {
        let _ = crate::index_turns::set_index_busy_wait(&self.db(), self.busy_wait.get());
    }

    /// `rows` in transactions that each hold the index's write lock for at
    /// most [`WRITE_LOCK_HOLD`] (at least one row each), with the lock left
    /// free for [`WRITE_LOCK_YIELD`] between them. Each waits at most `wait`
    /// for the lock. On a refusal the rows before it stay written and the
    /// rest come back in [`MemoRowsLeft`].
    ///
    /// One transaction for a whole batch held the lock for 20-60 s on the
    /// build machine when a seeding's 6,000-15,000 rows met a page cache
    /// emptied by memory reclaim, and every store queued behind it failed
    /// ("the index stayed busy for 20s", KACHE-NEXT103).
    fn write_memo_rows(&self, rows: &[MemoRow], wait: Duration) -> Result<(), MemoRowsLeft> {
        let cache = self.file_hash_cache();
        let mut written = 0;
        while written < rows.len() {
            if written > 0 {
                std::thread::sleep(WRITE_LOCK_YIELD);
            }
            let _ = crate::index_turns::set_index_busy_wait(&self.db(), wait);
            let started = std::time::Instant::now();
            let mut taken = 0;
            let committed = (|| -> rusqlite::Result<()> {
                self.db().execute_batch("BEGIN IMMEDIATE")?;
                for row in &rows[written..] {
                    // A row of any size holds for exactly its stamp. A restore
                    // hands over only rows above the memo's floor, but a key's
                    // rows include small workspace files, whose rows the tree
                    // guard reads.
                    if row.redated {
                        cache.put_redated(&row.fingerprint, &row.hash)?;
                    } else {
                        cache.put(&row.fingerprint, &row.hash)?;
                    }
                    taken += 1;
                    if started.elapsed() >= WRITE_LOCK_HOLD {
                        break;
                    }
                }
                self.db().execute_batch("COMMIT")
            })();
            self.give_back_busy_timeout();
            if let Err(error) = committed {
                if !self.db().is_autocommit() {
                    let _ = self.db().execute_batch("ROLLBACK");
                }
                return Err(MemoRowsLeft {
                    written,
                    rows: rows[written..].to_vec(),
                    error,
                });
            }
            written += taken;
        }
        Ok(())
    }

    /// The memoised hash for `path` at its current stamp, read-only.
    pub fn file_hash_at(&self, fingerprint: &crate::file_hash::FileFingerprint) -> Option<String> {
        self.file_hash_cache().get(fingerprint).ok().flatten()
    }

    /// The memo's rows for `paths`, each with the stamp it was recorded
    /// under ([`crate::file_hash::FileHashCache::recorded_at`]), read-only.
    /// A failed read reads as no rows.
    pub fn recorded_file_hashes(
        &self,
        paths: &[&str],
    ) -> std::collections::HashMap<String, (crate::file_hash::FileFingerprint, String)> {
        self.file_hash_cache()
            .recorded_at(paths)
            .unwrap_or_else(|error| {
                tracing::debug!("file hash memo lookup failed: {error}");
                std::collections::HashMap::new()
            })
    }

    /// The blobs of the committed entries stored or hit in the second
    /// `since` (unix seconds) or later: a hit stamps `last_accessed`, and a
    /// stored entry starts with it, in whole seconds.
    pub fn blobs_accessed_since(&self, since: i64) -> Result<std::collections::HashSet<String>> {
        let db = self.db();
        let mut statement = db.prepare(
            "SELECT DISTINCT entry_blobs.hash FROM entries
             JOIN entry_blobs ON entry_blobs.cache_key = entries.cache_key
             WHERE entries.committed = 1
               AND entries.last_accessed >= datetime(?1, 'unixepoch')",
        )?;
        let hashes = statement
            .query_map(params![since], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(hashes)
    }

    /// Whether one blob at a time belongs to a committed entry stored or hit
    /// in the second `since` (unix seconds) or later, among the rows read
    /// newest first within [`BLOB_REACH_BUDGET`], on a read-only
    /// connection of its own ([`BlobReach`]). Each question is one search of
    /// `idx_entry_blobs_hash` and one of the entries' key, where
    /// [`Self::blobs_accessed_since`] walks every blob row of the index and
    /// looks up its entry: 35-60 s for a 5 GiB index on a loaded machine,
    /// before a seeding could copy anything.
    pub fn blob_reach(&self, since: i64) -> Result<BlobReach> {
        let db = open_read_only_connection(&self.config.index_db_path(), READ_ONLY_BUSY_WAIT)?;
        Ok(BlobReach {
            db: std::sync::Mutex::new(db),
            since,
            budget: BLOB_REACH_BUDGET,
        })
    }

    /// Associate a stable file with its already-known content hash, avoiding a
    /// redundant read when it becomes a compiler input. Call this only after
    /// every store-side operation that may change the file's fingerprint and
    /// while the compiler-owned output is stable.
    pub fn record_known_file_hash(&self, path: &Path, hash: &str) {
        if self.read_only {
            return;
        }
        if let crate::file_hash::FileHashLookup::NeedsHash(fingerprint) = self
            .file_hash_cache()
            .lookup_cached_from(path, crate::file_hash::KEY_INPUT_MEMO_MIN_BYTES)
        {
            self.file_hash_cache().record_cached(&fingerprint, hash);
        }
    }

    /// Borrow the persistent memo without exposing the index connection.
    pub fn file_hash_cache(&self) -> crate::file_hash::FileHashCache<'_> {
        crate::file_hash::FileHashCache::Store(self, self.config.compress_predictions)
    }

    /// Store a build-script run's input prediction as `identity`'s newest and
    /// as the variant `variant` under `prefix`, keeping the `keep` newest
    /// variants, in one write transaction that asks again while the index
    /// stays busy ([`begin_write_waiting`]). The prediction is written after
    /// its run is stored, and a lookup cannot compute that run's key without
    /// it: two writes, each with one busy window, lost it under contention
    /// (upstream #2034).
    #[allow(clippy::too_many_arguments)]
    pub fn record_input_prediction(
        &self,
        identity: &str,
        prefix: &str,
        variant: &str,
        schema: u32,
        crate_name: Option<&str>,
        prediction_json: &str,
        keep: usize,
    ) -> Result<()> {
        self.refuse_write("record an input prediction")?;
        let db = self.db();
        let tx = begin_write_waiting(&db, "recording an input prediction")?;
        let cache = if self.config.compress_predictions {
            crate::file_hash::FileHashCache::Compressing(&tx)
        } else {
            crate::file_hash::FileHashCache::Borrowed(&tx)
        };
        cache.put_input_prediction(identity, schema, crate_name, prediction_json)?;
        cache.put_input_prediction_trimming(
            prefix,
            variant,
            schema,
            crate_name,
            prediction_json,
            keep,
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn record_imported_prediction(&self, prediction: &ImportedPrediction<'_>) -> Result<()> {
        self.refuse_write("import an input prediction")?;
        let db = self.db();
        let tx = begin_write_waiting(&db, "importing an input prediction")?;
        prediction.record(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// Check if a committed entry exists for this cache key.
    pub fn contains(&self, cache_key: &str) -> bool {
        let entry_dir = self.entry_dir(cache_key);
        let meta_path = entry_dir.join("meta.json");

        if !meta_path.exists() {
            return false;
        }

        // Check if it's committed in the database
        self.db()
            .query_row(
                "SELECT committed FROM entries WHERE cache_key = ?1",
                params![cache_key],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false)
    }

    /// An entry's `meta.json` as written, with none of [`Store::get`]'s work:
    /// no blob verification, hit accounting or eviction. For a caller that
    /// just stored the entry and wants its file list.
    pub fn stored_meta(&self, cache_key: &str) -> Option<EntryMeta> {
        let content = fs::read(self.entry_dir(cache_key).join("meta.json")).ok()?;
        serde_json::from_slice(&content).ok()
    }

    /// Load metadata for a cached entry and record a hit.
    pub fn get(&self, cache_key: &str) -> Result<Option<EntryMeta>> {
        if self.read_only {
            return self.get_read_only(cache_key);
        }
        if !self.contains(cache_key) {
            // If we previously evicted this key, this miss is the demand
            // signal an eviction policy needs and a live-store snapshot can
            // never show (kunobi-ninja/kache#594). Read-only unless a
            // not-yet-demanded tombstone actually matches.
            self.note_tombstone_demand(cache_key);
            return Ok(None);
        }

        let entry_dir = self.entry_dir(cache_key);
        let meta_path = entry_dir.join("meta.json");
        let content = fs::read_to_string(&meta_path).context("reading entry meta.json")?;
        let meta: EntryMeta = serde_json::from_str(&content).context("parsing entry meta.json")?;

        // Lazy migration: if legacy artifacts still live in the entry dir, migrate them
        let needs_migration = meta.files.iter().any(|f| entry_dir.join(&f.name).exists());
        if needs_migration && let Err(e) = self.migrate_entry_to_blobs(&meta) {
            tracing::warn!(
                "lazy migration failed for {}: {e}",
                &cache_key[..16.min(cache_key.len())]
            );
            return Ok(None);
        }

        // Decide once per hit whether to content-verify, so all of an entry's
        // blobs are checked together (or none) and `Sampled` advances its
        // counter once per hit, not once per blob (kunobi-ninja/kache#332).
        // An entry stored without an fsync (deferred durability) is verified
        // byte for byte until the flush lands: a crash between the two could
        // have left a blob whose size is right and whose bytes are not.
        let pending_durability = !self.entry_is_durable(cache_key);
        let verify_content =
            pending_durability || should_verify_this_restore(self.options.verify_restores);

        // Verify all cached blobs still exist on disk and match expected size
        for cached_file in &meta.files {
            let blob = self.blob_path(&cached_file.hash);
            if let Err(error) = validate_blob_metadata(&blob, cached_file.size) {
                tracing::warn!(
                    "cache entry {} file {} has invalid blob metadata ({error:#}), evicting",
                    cache_key.get(..16).unwrap_or(cache_key),
                    cached_file.name,
                );
                let _ = self.remove_entry(cache_key);
                return Ok(None);
            }

            // Content verification (KACHE_VERIFY_RESTORES=off|sampled|always):
            // re-hash the blob against its content address to catch silent
            // corruption / bit rot before it reaches the compiler. A mismatch is
            // routed through the same evict-and-miss path as a missing blob, so
            // the build recompiles rather than consuming a poisoned artifact.
            // `sampled` amortizes the extra read across ~1/16 of hits; `always`
            // checks every hit; `off` (default) relies on the size check above
            // (kunobi-ninja/kache#332).
            if verify_content {
                match crate::file_hash::hash_file(&blob) {
                    Ok(actual) if actual == cached_file.hash => {}
                    Ok(actual) => {
                        tracing::warn!(
                            "cache entry {} file {} content mismatch (expected {}, got {}), evicting",
                            cache_key.get(..16).unwrap_or(cache_key),
                            cached_file.name,
                            &cached_file.hash[..16.min(cached_file.hash.len())],
                            &actual[..16.min(actual.len())],
                        );
                        let _ = self.remove_entry(cache_key);
                        return Ok(None);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "cache entry {} file {} unreadable for verification ({e}), evicting",
                            cache_key.get(..16).unwrap_or(cache_key),
                            cached_file.name,
                        );
                        let _ = self.remove_entry(cache_key);
                        return Ok(None);
                    }
                }
            } else if blob_may_share_an_executable::<P>(cached_file, &meta.crate_types)
                && !self.shared_blob_holds(&blob, &cached_file.hash)
            {
                tracing::warn!(
                    "cache entry {} file {}: its blob shares an inode with a build output \
                     and no longer holds its bytes, evicting",
                    cache_key.get(..16).unwrap_or(cache_key),
                    cached_file.name,
                );
                let _ = self.remove_entry(cache_key);
                return Ok(None);
            }
        }

        // Update access time and hit count. The stamp pins the entry against
        // eviction for [`EVICTION_IDLE_GRACE`]; one that is already fresh
        // needs no write, and in a contended cell every hit's write would
        // queue behind the misses' store transactions. Hit counts therefore
        // count at most one hit per entry per [`HIT_STAMP_INTERVAL`].
        //
        // A row an earlier key version stored is stamped at once, inside the
        // interval too: until a hit raises its `key_schema`, eviction ranks
        // it as one no key of this release reaches (lane KACHE-W21).
        // The version compared is the row's own component's
        // ([`kache_format::KeyComponent`]): a C compile or build-script run
        // whose recipe the bump left alone is not stale (lane KACHE-W22).
        let (age_seconds, earlier_key_version): (Option<i64>, bool) = self
            .db()
            .query_row(&HIT_AGE_AND_STALE_SQL, params![cache_key], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?))
            })
            .optional()?
            .map_or((None, false), |(age, earlier)| (Some(age), earlier));
        //
        // The stamp waits at most [`HIT_STAMP_BUSY_WAIT`] for the index:
        // a writer that holds it while the filesystem commits its journal
        // under heavy writes held every hit of every build behind it for
        // seconds (and this lookup failing busy was retried for up to 30 s).
        // A hit that cannot stamp still restores; it only counts one hit
        // fewer and keeps its older access time.
        //
        // With a sink ([`Self::send_hit_stamps_to`]) the stamp leaves the hit
        // path altogether: the sink holds it, pins the entry against its own
        // sweeps until it is written, and writes it in a batch.
        if (earlier_key_version
            || age_seconds.is_none_or(|age| age >= HIT_STAMP_INTERVAL.as_secs() as i64))
            && !self.hit_stamps.as_ref().is_some_and(|sink| sink(cache_key))
        {
            let _ = crate::index_turns::set_index_busy_wait(&self.db(), HIT_STAMP_BUSY_WAIT);
            // A hit proves the entry is one this release's keys reach: it is
            // no longer an earlier key version's, whatever version stored it
            // (a component whose key version did not move hits as before).
            let stamped = self.db().execute(
                "UPDATE entries SET last_accessed = datetime('now'), hit_count = hit_count + 1, \
                 key_schema = MAX(key_schema, ?2) WHERE cache_key = ?1",
                params![cache_key, kache_format::CACHE_KEY_VERSION],
            );
            self.give_back_busy_timeout();
            if let Err(error) = stamped {
                tracing::debug!(
                    "hit on {} not stamped (index busy): {error}",
                    cache_key.get(..16).unwrap_or(cache_key)
                );
            }
        }

        Ok(Some(meta))
    }

    /// Adopt the entry an earlier key version stored under `legacy_key` as
    /// `cache_key`'s, for a release whose key bump left this invocation's
    /// derivation alone (key bridges, lanes KACHE-W20..W22), registering it
    /// in this store's index ([`Self::adopt_legacy_entry_with`]).
    pub fn adopt_legacy_entry(
        &self,
        legacy_key: &str,
        legacy_version: u32,
        cache_key: &str,
        crate_name: &str,
    ) -> Result<Option<Adoption>> {
        self.adopt_legacy_entry_with(
            legacy_key,
            legacy_version,
            cache_key,
            crate_name,
            |req, _lock| Ok(self.register_adoptions(std::slice::from_ref(req))?[0]),
        )
    }

    /// [`Self::adopt_legacy_entry`], with `register` writing the new row:
    /// this store's [`Self::register_adoptions`], or a daemon that batches
    /// the registrations of many builds into one transaction. `register`
    /// gets the key's build lock, marked storing, and releases it: after its
    /// own registration, or before a hand-off to a registrar that takes the
    /// key's lock itself ([`Registered::Deferred`]).
    ///
    /// Safe only because the caller computed `legacy_key` with the earlier
    /// version's derivation for this same invocation. The key's build lock
    /// is taken first: a peer adopting (or compiling) the same key holds it,
    /// and this process then leaves the key to it ([`AdoptionOutcome::Contended`]:
    /// the caller's claim waits for that commit) instead of re-hashing the
    /// same blobs. Under the lock the entry must be committed, say it was
    /// stored under `legacy_key` by `legacy_version`, name `crate_name`, and
    /// every blob must still hold the bytes its content address names
    /// (re-hashed here, whatever `verify_restores` says). The new row then
    /// references the same blobs (refcounts taken in one transaction, no
    /// bytes copied); the legacy row stays for releases that still read it,
    /// and as a stale key version it is the first an eviction takes. `None`
    /// when there is nothing to adopt or any check fails: the caller
    /// compiles.
    pub fn adopt_legacy_entry_with(
        &self,
        legacy_key: &str,
        legacy_version: u32,
        cache_key: &str,
        crate_name: &str,
        register: impl FnOnce(&AdoptionRequest, KeyLock) -> Result<Registered>,
    ) -> Result<Option<Adoption>> {
        if self.read_only || legacy_key == cache_key || !self.contains(legacy_key) {
            return Ok(None);
        }
        let Some(mut lock) = self.try_lock(cache_key)? else {
            return Ok(Some(Adoption {
                outcome: AdoptionOutcome::Contended,
                ..Adoption::default()
            }));
        };
        // Peers that missed meanwhile wait for this commit, as for a store.
        lock.mark_storing();
        if self.contains(cache_key) {
            return Ok(Some(Adoption {
                outcome: AdoptionOutcome::ByPeer,
                ..Adoption::default()
            }));
        }
        let Some(meta) = self.legacy_meta_for(legacy_key, legacy_version, crate_name) else {
            return Ok(None);
        };
        let verify_started = std::time::Instant::now();
        let mut verified_bytes = 0u64;
        for file in &meta.files {
            let blob = self.blob_path(&file.hash);
            verified_bytes += file.size;
            if validate_blob_metadata(&blob, file.size).is_err() {
                return Ok(None);
            }
            match crate::file_hash::hash_file(&blob) {
                Ok(actual) if actual == file.hash => {}
                _ => {
                    tracing::warn!(
                        "key bridge: {} file {} does not hold its bytes; not adopted",
                        &legacy_key[..16.min(legacy_key.len())],
                        file.name
                    );
                    return Ok(None);
                }
            }
        }
        let verify = verify_started.elapsed();
        let register_started = std::time::Instant::now();
        let request = AdoptionRequest {
            legacy_key: legacy_key.to_string(),
            legacy_version,
            cache_key: cache_key.to_string(),
            crate_name: crate_name.to_string(),
        };
        let outcome = match register(&request, lock)? {
            Registered::Adopted => AdoptionOutcome::Adopted,
            Registered::ByPeer => AdoptionOutcome::ByPeer,
            Registered::Deferred => AdoptionOutcome::Deferred,
            Registered::Refused => return Ok(None),
        };
        let mut adopted_meta = meta;
        adopted_meta.cache_key = cache_key.to_string();
        adopted_meta.key_schema = kache_format::CACHE_KEY_VERSION;
        let adoption = Adoption {
            files: adopted_meta.files.len(),
            bytes: verified_bytes,
            verify,
            register: register_started.elapsed(),
            outcome,
            meta: Some(adopted_meta),
        };
        tracing::debug!(
            "key bridge: adopted {} (v{legacy_version}) as {} for {crate_name}: {:?}, {} files, \
             {} bytes, verified in {:?}, registered in {:?}",
            &legacy_key[..16.min(legacy_key.len())],
            &cache_key[..16.min(cache_key.len())],
            adoption.outcome,
            adoption.files,
            adoption.bytes,
            adoption.verify,
            adoption.register,
        );
        Ok(Some(adoption))
    }

    /// `legacy_key`'s meta.json, when it binds that key, `legacy_version`
    /// and `crate_name` and lists files.
    fn legacy_meta_for(
        &self,
        legacy_key: &str,
        legacy_version: u32,
        crate_name: &str,
    ) -> Option<EntryMeta> {
        let meta = self.stored_meta(legacy_key)?;
        if meta.cache_key != legacy_key
            || meta.key_schema != legacy_version
            || meta.crate_name != crate_name
            || meta.files.is_empty()
        {
            tracing::info!(
                "key bridge: refused {} for {crate_name}: meta says key {} v{} crate {}",
                &legacy_key[..16.min(legacy_key.len())],
                &meta.cache_key[..16.min(meta.cache_key.len())],
                meta.key_schema,
                meta.crate_name
            );
            return None;
        }
        Some(meta)
    }

    /// Register adoptions whose blobs [`Self::adopt_legacy_entry_with`]
    /// verified, all in one write transaction (lane KACHE-W22: concurrent
    /// builds queued for the index's write lock once per adopted entry).
    /// Metadata is read and serialized before the lock is taken; each entry
    /// commits or rolls back on its own (a savepoint), and one whose legacy
    /// row or blobs went meanwhile is [`Registered::Refused`]. The bindings
    /// are checked again here, the blob bytes are not: the caller re-hashed
    /// them under the key's build lock.
    pub fn register_adoptions(&self, requests: &[AdoptionRequest]) -> Result<Vec<Registered>> {
        self.refuse_write("register adoptions")?;
        let mut results = vec![Registered::Refused; requests.len()];
        let mut prepared = Vec::with_capacity(requests.len());
        for (index, request) in requests.iter().enumerate() {
            if request.legacy_key == request.cache_key {
                continue;
            }
            let Some(mut meta) = self.legacy_meta_for(
                &request.legacy_key,
                request.legacy_version,
                &request.crate_name,
            ) else {
                continue;
            };
            meta.cache_key = request.cache_key.clone();
            meta.key_schema = kache_format::CACHE_KEY_VERSION;
            let meta_json =
                serde_json::to_string_pretty(&meta).context("serializing adopted meta")?;
            let entry_dir = self.entry_dir(&request.cache_key);
            fs::create_dir_all(&entry_dir).context("creating adopted entry directory")?;
            prepared.push((index, meta, meta_json));
        }
        if prepared.is_empty() {
            return Ok(results);
        }
        let db = self.db();
        let mut tx = self.begin_entry_registration(&db)?;
        for (index, meta, meta_json) in prepared {
            let request = &requests[index];
            let sp = tx.savepoint()?;
            let committed: Option<bool> = sp
                .query_row(
                    "SELECT committed FROM entries WHERE cache_key = ?1",
                    params![request.cache_key],
                    |row| row.get(0),
                )
                .optional()?;
            if committed == Some(true) {
                results[index] = Registered::ByPeer;
                continue;
            }
            release_entry_blob_refs(&sp, &request.cache_key)?;
            let mut taken_all = true;
            for file in &meta.files {
                let taken = sp.execute(
                    "UPDATE blobs SET refcount = refcount + 1 WHERE hash = ?1",
                    params![file.hash],
                )?;
                if taken != 1 {
                    taken_all = false;
                    break;
                }
            }
            if !taken_all {
                // Rolled back on drop: no reference taken.
                continue;
            }
            record_entry_blobs(&sp, &request.cache_key, &meta.files)?;
            // Only once the key is known uncommitted: a committed entry's
            // meta.json is never replaced.
            crate::atomic::atomic_replace_deferrable(
                &self.entry_dir(&request.cache_key).join("meta.json"),
                meta_json.as_bytes(),
                self.durable_writes(),
            )
            .context("writing adopted entry metadata")?;
            let inserted = sp.execute(
                "INSERT OR REPLACE INTO entries (cache_key, crate_name, crate_type, profile, \
                     num_features, size, content_hash, compile_time_ms, key_schema, committed, \
                     durable, compile_time_backfilled, unit_id, rustc_version, \
                     registry_package) \
                 SELECT ?1, crate_name, crate_type, profile, num_features, size, content_hash, \
                     compile_time_ms, ?2, 1, durable, compile_time_backfilled, unit_id, \
                     rustc_version, registry_package \
                 FROM entries WHERE cache_key = ?3 AND committed = 1",
                params![
                    request.cache_key,
                    kache_format::CACHE_KEY_VERSION,
                    request.legacy_key
                ],
            )?;
            if inserted != 1 {
                continue;
            }
            sp.commit()?;
            results[index] = Registered::Adopted;
        }
        tx.commit()?;
        Ok(results)
    }

    /// Send the access stamps of this store's hits to `sink` instead of
    /// writing them on the hit path ([`HitStampSink`]). The sink must write
    /// them to this store's index ([`Self::stamp_hits`]) and pin them against
    /// its own sweeps meanwhile ([`Self::pin_entries_with`]).
    pub fn send_hit_stamps_to(&mut self, sink: HitStampSink) {
        self.hit_stamps = Some(sink);
    }

    /// Send the daily use stamps of this store's input prediction reads to
    /// `sink` instead of writing them on the read path
    /// ([`PredictionTouchSink`]). The sink must write them to this store's
    /// index ([`Self::stamp_input_predictions`]).
    pub fn send_prediction_touches_to(&mut self, sink: PredictionTouchSink) {
        self.prediction_touches = Some(sink);
    }

    /// Write input prediction use stamps that reads handed off
    /// ([`PredictionTouchSink`]): each row named gets `last_used` = its time,
    /// never an earlier one, in short transactions
    /// ([`Self::write_stamps_briefly`]). A row no longer in the index is
    /// skipped. A refusal leaves the stamps from [`RowsLeft::written`] on
    /// unwritten.
    pub fn stamp_input_predictions(&self, touches: &[(String, i64)]) -> Result<(), RowsLeft> {
        self.refuse_write("stamp input predictions")
            .map_err(|error| RowsLeft { written: 0, error })?;
        self.write_stamps_briefly(touches, |db, (identity, used)| {
            db.prepare_cached(
                "UPDATE input_predictions SET last_used = ?2
                 WHERE identity = ?1 AND last_used < ?2",
            )?
            .execute(params![identity, used])
            .map(drop)
        })
    }

    /// Write `stamps` in transactions that each hold the index's write lock
    /// for at most [`WRITE_LOCK_HOLD`] (at least one stamp each), with the
    /// lock left free for [`WRITE_LOCK_YIELD`] between them, each waiting
    /// for the lock as long as the connection's busy timeout. A refusal
    /// keeps the transactions committed before it and returns how many
    /// stamps they wrote.
    ///
    /// A stamp is an `UPDATE` of one row found by key, so a batch reads its
    /// rows' pages at random across the index: 3,000 hit stamps held the
    /// lock 1.1 s and 10,000 held it 4.0 s on a quiet copy of the build
    /// machine's 31 GB index with a cold page cache, and the daemon writes
    /// every stamp taken while the index was busy at once, right after a
    /// stall, when its disk reads are slowest (KACHE-NEXT104).
    fn write_stamps_briefly<T>(
        &self,
        stamps: &[T],
        mut write: impl FnMut(&Connection, &T) -> rusqlite::Result<()>,
    ) -> Result<(), RowsLeft> {
        let mut written = 0;
        while written < stamps.len() {
            if written > 0 {
                std::thread::sleep(WRITE_LOCK_YIELD);
            }
            let db = self.db();
            let mut taken = 0;
            let committed = (|| -> rusqlite::Result<()> {
                let tx = rusqlite::Transaction::new_unchecked(
                    &db,
                    rusqlite::TransactionBehavior::Immediate,
                )?;
                let started = std::time::Instant::now();
                for stamp in &stamps[written..] {
                    write(&tx, stamp)?;
                    taken += 1;
                    if started.elapsed() >= WRITE_LOCK_HOLD {
                        break;
                    }
                }
                tx.commit()
            })();
            if let Err(error) = committed {
                return Err(RowsLeft {
                    written,
                    error: error.into(),
                });
            }
            written += taken;
        }
        Ok(())
    }

    /// Whether this store hands memo rows a busy index refuses to a
    /// [`MemoRowSink`] ([`Self::send_busy_memo_rows_to`]).
    pub fn hands_busy_memo_rows(&self) -> bool {
        self.busy_memo_rows.is_some()
    }

    /// Give `rows`, which this store's index was too busy to take, to its
    /// [`MemoRowSink`]. True when the sink took them; false without one, or
    /// when it refused them (no daemon runs, or one that will not take
    /// them), and the caller then waits for the index or drops them.
    pub fn hand_busy_memo_rows(&self, rows: &[MemoRow]) -> bool {
        let handed = self.busy_memo_rows.as_ref().is_some_and(|sink| sink(rows));
        if handed {
            note_bookkeeping_handed_off();
        }
        handed
    }

    /// Hand memo rows this store's index is too busy to take to `sink`
    /// instead of dropping them ([`MemoRowSink`]). The sink must write them
    /// to this store's index ([`Self::write_handed_memo_rows`]).
    pub fn send_busy_memo_rows_to(&mut self, sink: MemoRowSink) {
        self.busy_memo_rows = Some(sink);
    }

    /// Keep the entries `pending` names, as if stamped just now, in this
    /// store's eviction sweeps: their stamps are taken and not written yet.
    pub fn pin_entries_with(&mut self, pending: PendingPins) {
        self.pending_pins = Some(pending);
    }

    /// Write access stamps that hits handed off ([`HitStampSink`]): each key
    /// gets `last_accessed = now` and its hits added to `hit_count`, in short
    /// transactions ([`Self::write_stamps_briefly`]). A key no longer in the
    /// index is skipped. A refusal leaves the stamps from
    /// [`RowsLeft::written`] on unwritten, for the caller to keep: writing a
    /// stamp twice would count its hits twice.
    pub fn stamp_hits(&self, hits: &[(String, u32)]) -> Result<(), RowsLeft> {
        self.refuse_write("stamp hits")
            .map_err(|error| RowsLeft { written: 0, error })?;
        self.write_stamps_briefly(hits, |db, (key, count)| {
            db.prepare_cached(
                "UPDATE entries SET last_accessed = datetime('now'), hit_count = hit_count + ?2, \
                 key_schema = MAX(key_schema, ?3) WHERE cache_key = ?1",
            )?
            .execute(params![
                key,
                i64::from(*count),
                kache_format::CACHE_KEY_VERSION
            ])
            .map(drop)
        })
    }

    /// Whether a local hit of `cache_key` should have the daemon look at the
    /// remote's copy again: the store never saw it there, or saw it uploaded
    /// at least `age_secs` before `now` (unix seconds). A read only; an index
    /// that cannot answer (busy, or a release's ALTER that did not take) says
    /// no, so a hit never waits or fails for a refresh.
    pub fn remote_refresh_due(&self, cache_key: &str, age_secs: u64, now: i64) -> bool {
        let seen: rusqlite::Result<Option<i64>> = self
            .db()
            .prepare_cached("SELECT remote_put_at FROM entries WHERE cache_key = ?1")
            .and_then(|mut statement| statement.query_row(params![cache_key], |row| row.get(0)));
        match seen {
            Ok(None) => true,
            Ok(Some(put_at)) => now.saturating_sub(put_at) >= age_secs as i64,
            Err(_) => false,
        }
    }

    /// Record when the remote's copy of each entry was uploaded or renewed
    /// (unix seconds), as the daemon learned it ([`Self::remote_refresh_due`]),
    /// in short transactions. A key no longer in the index is skipped.
    pub fn stamp_remote_puts(&self, stamps: &[(String, i64)]) -> Result<(), RowsLeft> {
        self.refuse_write("stamp remote uploads")
            .map_err(|error| RowsLeft { written: 0, error })?;
        self.write_stamps_briefly(stamps, |db, (key, put_at)| {
            db.prepare_cached("UPDATE entries SET remote_put_at = ?2 WHERE cache_key = ?1")?
                .execute(params![key, put_at])
                .map(drop)
        })
    }

    /// Cache keys recorded in the local index that are known to exist on the
    /// remote (`remote_put_at IS NOT NULL`), or all local keys when
    /// `include_all` is true.
    pub fn remote_keys(&self, include_all: bool) -> Result<Vec<String>> {
        let sql = if include_all {
            "SELECT cache_key FROM entries"
        } else {
            "SELECT cache_key FROM entries WHERE remote_put_at IS NOT NULL"
        };
        let db = self.db();
        let mut stmt = db.prepare(sql)?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Acquire a build lock for a cache key. Returns None if another process holds it.
    pub fn try_lock(&self, cache_key: &str) -> Result<Option<KeyLock>> {
        self.refuse_write("acquire a build lock")?;
        try_lock_key_in(&self.config.store_dir(), cache_key)
    }

    /// [`key_store_in_flight`] in this store: another process stores
    /// `cache_key`'s entry right now. Never for a read-only store, which
    /// takes no key locks.
    pub fn store_in_flight(&self, cache_key: &str) -> bool {
        !self.is_read_only() && key_store_in_flight(&self.config.store_dir(), cache_key)
    }

    /// [`unit_in_flight_in`] in this store.
    pub fn unit_in_flight(&self, crate_name: &str, unit: &str) -> bool {
        unit_in_flight_in(&self.config.store_dir(), crate_name, unit)
    }

    /// Claim a cache miss, re-checking the store after acquiring the key lock.
    ///
    /// The re-check closes the window where a peer can commit and release its
    /// lock between this process's cache lookup and lock acquisition.
    pub fn claim_build(&self, cache_key: &str) -> Result<BuildClaim> {
        let Some(lock) = self.try_lock(cache_key)? else {
            return Ok(BuildClaim::Contended);
        };
        self.claim_build_locked(cache_key, lock)
    }

    /// The re-check of [`Self::claim_build`] for a key whose lock the caller
    /// took without this store ([`try_lock_key_in`]).
    pub fn claim_build_locked(&self, cache_key: &str, lock: KeyLock) -> Result<BuildClaim> {
        self.refuse_write("acquire a build lock")?;
        match self.get(cache_key)? {
            Some(meta) if meta.files.is_empty() => {
                tracing::warn!("cache entry {cache_key} has no files, evicting before build");
                self.remove_entry(cache_key)?;
                Ok(BuildClaim::Acquired(lock))
            }
            Some(meta) => Ok(BuildClaim::Committed(Box::new(meta))),
            None => Ok(BuildClaim::Acquired(lock)),
        }
    }

    /// Acquire the cross-process GC lock so concurrent GC drivers — a manual
    /// `kache gc`, the daemon's periodic sweep, `maybe_evict_after_upload`, or a
    /// second daemon — don't double-scan and contend. Returns `None` if another
    /// GC already holds it (the caller should skip).
    pub fn try_gc_lock(&self) -> Result<Option<GcLock>> {
        self.refuse_write("acquire a GC lock")?;
        StoreLock::try_acquire(&self.config.store_dir().join("gc.lock"))
    }

    /// The lock a durability flusher holds while it drains entries stored
    /// without an fsync. A wrapper that finds it held knows a flusher is
    /// already running for this store.
    pub fn try_durability_flush_lock(&self) -> Result<Option<StoreLock>> {
        self.refuse_write("acquire a durability lock")?;
        StoreLock::try_acquire(&self.config.store_dir().join("durability.lock"))
    }

    /// Block until the cross-process GC lock is held.
    ///
    /// Durable upload-intent publication uses the same lock as every
    /// production GC driver: either GC finishes first and publication
    /// revalidates that the payload survived, or the intent becomes durable
    /// before GC snapshots its protected keys.
    pub fn acquire_gc_lock(&self) -> Result<GcLock> {
        self.refuse_write("acquire a GC lock")?;
        StoreLock::acquire(&self.config.store_dir().join("gc.lock"))
    }

    /// Wait for a cache key to become committed (another process is building it).
    pub fn wait_for_committed(&self, cache_key: &str) -> Result<bool> {
        self.wait_for_committed_with(cache_key, None, || Ok(()))
    }

    /// [`Store::wait_for_committed`] with a caller-chosen bound. `false` when
    /// the holder kept the key past `timeout` or released it without storing.
    pub fn wait_for_committed_with_timeout(
        &self,
        cache_key: &str,
        timeout: Duration,
    ) -> Result<bool> {
        self.wait_for_committed_with(cache_key, Some(timeout), || Ok(()))
    }

    /// Check request cancellation before waiting and on each lock poll.
    /// `None` keeps the normal bound and serves an already committed entry
    /// immediately. An explicit timeout waits for the key lock to be released.
    pub fn wait_for_committed_with(
        &self,
        cache_key: &str,
        timeout: Option<Duration>,
        mut check: impl FnMut() -> Result<()>,
    ) -> Result<bool> {
        check()?;
        if timeout.is_none() && self.contains(cache_key) {
            return Ok(true);
        }
        let lock_path = self.entry_dir(cache_key).with_extension("lock");
        let _ = StoreLock::wait_until_available(
            &lock_path,
            timeout.unwrap_or(BUILD_LOCK_TIMEOUT),
            check,
        )?;
        Ok(self.contains(cache_key))
    }

    /// Store compilation outputs under the cache key.
    ///
    /// Artifact files are stored in the content-addressed blob store
    /// (`store/blobs/{hash[0..2]}/{hash}`). The entry directory only
    /// contains `meta.json`. Identical content is deduplicated via
    /// reference counting in the `blobs` table.
    #[cfg(any(test, feature = "test-support"))]
    pub fn put(
        &self,
        cache_key: &str,
        crate_name: &str,
        crate_types: &[String],
        features: &[String],
        target: &str,
        profile: &str,
        output_files: &[(PathBuf, String)], // (source_path, filename_in_store)
        stdout: &str,
        stderr: &str,
    ) -> Result<StorePutResult> {
        self.put_with_compile_time(
            cache_key,
            crate_name,
            crate_types,
            features,
            target,
            profile,
            output_files,
            stdout,
            stderr,
            0,
        )
    }

    pub fn put_with_compile_time(
        &self,
        cache_key: &str,
        crate_name: &str,
        crate_types: &[String],
        features: &[String],
        target: &str,
        profile: &str,
        output_files: &[(PathBuf, String)], // (source_path, filename_in_store)
        stdout: &str,
        stderr: &str,
        compile_time_ms: u64,
    ) -> Result<StorePutResult> {
        self.put_with_compile_time_policy(
            cache_key,
            crate_name,
            crate_types,
            features,
            target,
            profile,
            output_files,
            stdout,
            stderr,
            compile_time_ms,
            PutSources::Outputs,
            None,
        )
    }

    /// Store outputs without ever sharing the compiler output inode with the
    /// read-only blob. Reflinks remain eligible because they provide CoW
    /// isolation; the fallback is a byte copy rather than a hardlink.
    pub fn put_with_compile_time_independent(
        &self,
        cache_key: &str,
        crate_name: &str,
        crate_types: &[String],
        features: &[String],
        target: &str,
        profile: &str,
        output_files: &[(PathBuf, String)],
        stdout: &str,
        stderr: &str,
        compile_time_ms: u64,
    ) -> Result<StorePutResult> {
        self.put_with_compile_time_policy(
            cache_key,
            crate_name,
            crate_types,
            features,
            target,
            profile,
            output_files,
            stdout,
            stderr,
            compile_time_ms,
            PutSources::Independent,
            None,
        )
    }

    /// Publish a Rust compilation with its compiler identity for targeted cleanup.
    #[allow(clippy::too_many_arguments)]
    pub fn put_rustc_with_compile_time(
        &self,
        cache_key: &str,
        crate_name: &str,
        crate_types: &[String],
        features: &[String],
        target: &str,
        profile: &str,
        output_files: &[(PathBuf, String)],
        stdout: &str,
        stderr: &str,
        compile_time_ms: u64,
        rustc_version: Option<&str>,
    ) -> Result<StorePutResult> {
        self.put_with_compile_time_policy(
            cache_key,
            crate_name,
            crate_types,
            features,
            target,
            profile,
            output_files,
            stdout,
            stderr,
            compile_time_ms,
            PutSources::Outputs,
            rustc_version,
        )
    }

    /// Store outputs a wrapper snapshotted and handed to another process
    /// (the daemon) to store after the compile returned.
    ///
    /// Each `output_files` source is a snapshot the wrapper took before it
    /// returned to Cargo: a hardlink of the compiler's output, or a private
    /// copy. `expected` holds, per file, the digest the wrapper read from that
    /// snapshot then, which is the address the entry records. A snapshot that
    /// hashes differently when it is staged here was rewritten after the
    /// compile (a link shares the output's inode), and the put fails without
    /// committing anything: the entry is either exactly what the compiler
    /// wrote or absent.
    ///
    /// Hardlinks are allowed as for [`Self::put_with_compile_time`], so the
    /// output ends up sharing the read-only blob as a synchronous put leaves
    /// it. The snapshot paths are temporary, so the file-hash memo is not
    /// seeded for them; see [`Self::record_shared_output_hash`].
    pub fn put_handed_off(
        &self,
        cache_key: &str,
        crate_name: &str,
        crate_types: &[String],
        features: &[String],
        target: &str,
        profile: &str,
        output_files: &[(PathBuf, String)],
        expected: &[String],
        stdout: &str,
        stderr: &str,
        compile_time_ms: u64,
        rustc_version: Option<&str>,
    ) -> Result<StorePutResult> {
        anyhow::ensure!(
            expected.len() == output_files.len(),
            "a handed-off put needs one expected digest per file"
        );
        self.put_with_compile_time_policy(
            cache_key,
            crate_name,
            crate_types,
            features,
            target,
            profile,
            output_files,
            stdout,
            stderr,
            compile_time_ms,
            PutSources::Snapshots(expected),
            rustc_version,
        )
    }

    /// [`Self::put_with_compile_time`] that does not wait for a busy index.
    ///
    /// Phase 1 runs as in every put: each output is staged, hashed and
    /// published as a blob. Phase 2 then waits at most `wait` for the index's
    /// write lock. When it is still held elsewhere, nothing is registered and
    /// the staged entry comes back ([`PutAttempt::Busy`]) for whoever
    /// registers it: [`Self::register_staged_put`] here, or another process
    /// given links to its blobs ([`Self::put_staged_handed_off`]). Until then
    /// no lookup finds the entry, and one never registered leaves only
    /// unreferenced blobs for the orphan sweep.
    #[allow(clippy::too_many_arguments)]
    pub fn put_with_compile_time_unless_busy(
        &self,
        cache_key: &str,
        crate_name: &str,
        crate_types: &[String],
        features: &[String],
        target: &str,
        profile: &str,
        output_files: &[(PathBuf, String)],
        stdout: &str,
        stderr: &str,
        compile_time_ms: u64,
        rustc_version: Option<&str>,
        wait: Duration,
    ) -> Result<PutAttempt> {
        let staged = self.stage_put(
            cache_key,
            crate_name,
            crate_types,
            features,
            target,
            profile,
            output_files,
            stdout,
            stderr,
            compile_time_ms,
            PutSources::Outputs,
            rustc_version,
        )?;
        Ok(
            match self.register_staged(&staged, RegistrationWait::AtMost(wait))? {
                Some(result) => PutAttempt::Stored(result),
                None => PutAttempt::Busy(Box::new(staged)),
            },
        )
    }

    /// Register an entry [`Self::put_with_compile_time_unless_busy`] staged,
    /// waiting for the index's write lock as a put does.
    pub fn register_staged_put(&self, staged: &StagedPut) -> Result<StorePutResult> {
        self.register_staged(staged, RegistrationWait::Patient)?
            .context("registering a staged entry")
    }

    /// Register an entry another process staged
    /// ([`Self::put_with_compile_time_unless_busy`]) and handed over:
    /// [`Self::check_staged_handed_off`], then
    /// [`Self::register_handed_off_batch`] for it alone, waiting for the
    /// index's write lock as a put does.
    #[allow(clippy::too_many_arguments)]
    pub fn put_staged_handed_off(
        &self,
        cache_key: &str,
        crate_name: &str,
        crate_types: &[String],
        features: &[String],
        target: &str,
        profile: &str,
        snapshots: &[PathBuf],
        files: &[CachedFile],
        result: StorePutResult,
        stdout: &str,
        stderr: &str,
        compile_time_ms: u64,
        rustc_version: Option<&str>,
    ) -> Result<StorePutResult> {
        let checked = self.check_staged_handed_off(
            cache_key,
            crate_name,
            crate_types,
            features,
            target,
            profile,
            snapshots,
            files,
            result,
            stdout,
            stderr,
            compile_time_ms,
            "",
            None,
            rustc_version,
        );
        match self.register_batch(vec![checked], RegistrationWait::Patient) {
            BatchAttempt::Registered(mut results) => {
                results.pop().context("registering a handed-off entry")?
            }
            BatchAttempt::Busy(_) => anyhow::bail!("the index stayed busy"),
        }
    }

    /// Check an entry another process staged
    /// ([`Self::put_with_compile_time_unless_busy`]) and handed over, for
    /// [`Self::register_handed_off_batch`]: `files` is its file list, each
    /// with the digest of the blob that process published, and `snapshots`
    /// holds, per file, a link to that blob, which keeps its inode whatever
    /// happens to the blob's path. `unit` is Cargo's `-C metadata` unit,
    /// registered with the entry (empty: none).
    ///
    /// Nothing is staged again. Each snapshot is hashed, and one whose bytes
    /// are no longer its digest (the blob shares an inode with a compiler
    /// output a writer changed in place since, read-only bit or not) refuses
    /// the entry; the registration then unlinks that blob when no entry
    /// references it, so no later put adopts it under the digest. `result`
    /// is what the staging put found. No lock is taken and the index is
    /// only read.
    #[allow(clippy::too_many_arguments)]
    pub fn check_staged_handed_off(
        &self,
        cache_key: &str,
        crate_name: &str,
        crate_types: &[String],
        features: &[String],
        target: &str,
        profile: &str,
        snapshots: &[PathBuf],
        files: &[CachedFile],
        result: StorePutResult,
        stdout: &str,
        stderr: &str,
        compile_time_ms: u64,
        unit: &str,
        registry_package: Option<&str>,
        rustc_version: Option<&str>,
    ) -> CheckedHandoff {
        if let Err(error) = self.refuse_write("store an entry") {
            return CheckedHandoff::refused(error);
        }
        if files.is_empty() || snapshots.len() != files.len() {
            return CheckedHandoff::refused(anyhow::anyhow!(
                "a staged hand-off needs one snapshot per file"
            ));
        }
        for (snapshot, file) in snapshots.iter().zip(files) {
            if !kache_format::is_safe_stored_artifact_name(&file.name) {
                return CheckedHandoff::refused(anyhow::anyhow!(
                    "refusing to cache an artifact with an unsafe name: {}",
                    file.name
                ));
            }
            if !kache_format::is_blob_hash(&file.hash) {
                return CheckedHandoff::refused(anyhow::anyhow!(
                    "malformed blob hash for {}: {:?}",
                    file.name,
                    file.hash
                ));
            }
            let read = fs::metadata(snapshot)
                .with_context(|| format!("stating the staged blob of {}", file.name))
                .and_then(|meta| Ok((meta.len(), crate::file_hash::hash_file(snapshot)?)));
            let (size, hash) = match read {
                Ok(read) => read,
                Err(error) => return CheckedHandoff::refused(error),
            };
            if hash != file.hash || size != file.size {
                return CheckedHandoff::new(Err(RefusedHandoff {
                    error: anyhow::anyhow!(
                        "{} changed after the compile returned (stored as {}, its blob now \
                         hashes to {hash}); refusing to store it",
                        file.name,
                        file.hash
                    ),
                    changed: Some((file.hash.clone(), snapshot.clone())),
                }));
            }
        }
        let staged = self.staged_entry(
            EntryFields {
                cache_key,
                crate_name,
                crate_types,
                features,
                target,
                profile,
                stdout,
                stderr,
                compile_time_ms,
                rustc_version,
            },
            files.to_vec(),
            snapshots.iter().map(|path| (path.clone(), true)).collect(),
            result,
            false,
        );
        CheckedHandoff::new(staged.map_err(|error| RefusedHandoff {
            error,
            changed: None,
        }))
        .with_unit(unit, registry_package)
    }

    /// Register checked hand-offs ([`Self::check_staged_handed_off`]) in one
    /// transaction, waiting at most `wait` for the index's write lock.
    ///
    /// Under the lock, each blob a check found changed is unlinked when no
    /// entry references it, and an entry of the batch that names one is
    /// refused too: its check may have read the blob before the writer got
    /// to it. Each other entry registers as a put's Phase 2 does, in a
    /// savepoint of its own, so one that fails (a blob that cannot be
    /// re-materialized) registers nothing and the rest commit together. A
    /// peer sees each entry whole or not at all, and a crash commits none.
    pub fn register_handed_off_batch(
        &self,
        batch: Vec<CheckedHandoff>,
        wait: Duration,
    ) -> BatchAttempt {
        self.register_batch(batch, RegistrationWait::AtMost(wait))
    }

    fn register_batch(&self, mut batch: Vec<CheckedHandoff>, wait: RegistrationWait) -> BatchAttempt {
        let refuse_all = |batch: Vec<CheckedHandoff>, error: &dyn std::fmt::Display| {
            BatchAttempt::Registered(
                batch
                    .into_iter()
                    .map(|checked| match checked.checked {
                        Ok(_) => Err(anyhow::anyhow!("registering a handed-off entry: {error}")),
                        Err(refused) => Err(refused.error),
                    })
                    .collect(),
            )
        };
        if let Err(error) = self.refuse_write("store an entry") {
            return refuse_all(batch, &format!("{error:#}"));
        }
        let changed: Vec<(String, PathBuf)> = batch
            .iter()
            .filter_map(|checked| checked.checked.as_ref().err()?.changed.clone())
            .collect();
        if changed.is_empty() && !batch.iter().any(CheckedHandoff::is_ready) {
            return refuse_all(batch, &"refused");
        }
        // Each entry's directory and meta.json bytes before the lock, so that
        // under it only a rename publishes each (see `MetaPrestage`). Once per
        // entry: a batch the busy lock sent back keeps what it staged. The
        // daemon asks in 20 ms tries, and staging a whole batch again before
        // each, a few file system calls per entry that a stalled disk keeps
        // for long, left it asking a small part of its wait while other
        // writers took the lock, until its entries failed ("the index stayed
        // busy for 20s", KACHE-NEXT-1126FI).
        for handoff in &mut batch {
            if handoff.prestaged.is_none()
                && let Ok(staged) = &handoff.checked
            {
                handoff.prestaged = self.prestage_meta(staged);
            }
        }
        let db = self.db();
        let started = match wait {
            RegistrationWait::Patient => self.begin_entry_registration(&db),
            RegistrationWait::AtMost(wait) => self.try_begin_entry_registration(&db, wait),
        };
        let mut tx = match started {
            Ok(tx) => tx,
            Err(error) if matches!(wait, RegistrationWait::AtMost(_)) && is_sqlite_busy(&error) => {
                return BatchAttempt::Busy(batch);
            }
            Err(error) => return refuse_all(batch, &error),
        };
        for (hash, snapshot) in &changed {
            discard_changed_blob(&tx, &self.blob_path(hash), hash, snapshot);
        }
        let mut results = Vec::with_capacity(batch.len());
        let mut registered = Vec::new();
        // Kept to the end, as the staged files go only after the commit.
        let mut prestages = Vec::with_capacity(batch.len());
        for handoff in batch {
            let CheckedHandoff { checked, prestaged } = handoff;
            prestages.push(prestaged);
            let prestaged = prestages.last().and_then(Option::as_ref);
            let staged = match checked {
                Ok(staged) => staged,
                Err(refused) => {
                    results.push(Err(refused.error));
                    continue;
                }
            };
            if let Some(file) = staged
                .meta
                .files
                .iter()
                .find(|file| changed.iter().any(|(hash, _)| *hash == file.hash))
            {
                results.push(Err(anyhow::anyhow!(
                    "{} shares its blob {} with an output changed after its compile \
                     returned; refusing to store it",
                    file.name,
                    file.hash
                )));
                continue;
            }
            let outcome = tx
                .savepoint()
                .map_err(anyhow::Error::from)
                .and_then(|savepoint| {
                    self.register_in(&savepoint, &staged, prestaged)?;
                    savepoint.commit()?;
                    Ok(())
                });
            match outcome {
                Ok(()) => {
                    results.push(Ok(staged.result.clone()));
                    registered.push((results.len() - 1, staged));
                }
                Err(error) => results.push(Err(error)),
            }
        }
        if let Err(error) = tx.commit() {
            let error = format!("committing a batch of handed-off entries: {error}");
            for result in &mut results {
                if result.is_ok() {
                    *result = Err(anyhow::anyhow!("{error}"));
                }
            }
            return BatchAttempt::Registered(results);
        }
        for (index, staged) in &registered {
            // Strict stores certify each entry's bytes before success, as a
            // synchronous put does; a failed flush leaves it pending.
            if let Err(error) = self.finish_strict_durability(&staged.meta.cache_key) {
                results[*index] = Err(error);
                continue;
            }
            self.seed_registered(staged);
        }
        BatchAttempt::Registered(results)
    }

    /// Seed the file-hash memo for a compiler output whose entry a handed-off
    /// put ([`Self::put_handed_off`]) just stored, when the output at
    /// `output` is still the very inode of the blob `hash` names.
    ///
    /// That blob was hashed by the put after it was made read-only, so its
    /// bytes are `hash` unless a writer ignored the read-only bit, which a
    /// synchronous put's seed equally trusts. An output that was replaced
    /// since (a new inode), stored by copy or reflink (a different inode), or
    /// is gone is not seeded: its bytes are not known here. The fingerprint
    /// recorded is the one whose inode was checked, so a replacement between
    /// the check and the write cannot be recorded under `hash`.
    ///
    /// `redated` records the row under the re-date rule, for a check unit's
    /// `.rmeta` whose mtime the wrapper set as Cargo is about to.
    pub fn record_shared_output_hash(&self, output: &Path, hash: &str, redated: bool) -> bool {
        let Some(row) = self.shared_output_memo_row(output, hash, redated) else {
            return false;
        };
        if redated {
            self.record_redated_file_hashes(&[(row.fingerprint, hash)]);
        } else {
            self.file_hash_cache().record_cached(&row.fingerprint, hash);
        }
        true
    }

    /// The memo row [`Self::record_shared_output_hash`] would write, for a
    /// caller that writes the rows of many outputs at once
    /// ([`Self::write_handed_memo_rows`]). `None` when it would write none.
    pub fn shared_output_memo_row(
        &self,
        output: &Path,
        hash: &str,
        redated: bool,
    ) -> Option<MemoRow> {
        if self.read_only {
            return None;
        }
        let blob = kache_fs::file_identity(&self.blob_path(hash)).ok()?;
        let current = kache_fs::file_identity(output).ok()?;
        if current != blob {
            return None;
        }
        let crate::file_hash::FileHashLookup::NeedsHash(fingerprint) =
            self.file_hash_cache().lookup_cached(output)
        else {
            return None;
        };
        if u64::try_from(fingerprint.inode).ok() != Some(blob.ino) {
            return None;
        }
        Some(MemoRow {
            fingerprint,
            hash: hash.to_string(),
            redated,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn put_with_compile_time_policy(
        &self,
        cache_key: &str,
        crate_name: &str,
        crate_types: &[String],
        features: &[String],
        target: &str,
        profile: &str,
        output_files: &[(PathBuf, String)],
        stdout: &str,
        stderr: &str,
        compile_time_ms: u64,
        sources_kind: PutSources<'_>,
        rustc_version: Option<&str>,
    ) -> Result<StorePutResult> {
        let staged = self.stage_put(
            cache_key,
            crate_name,
            crate_types,
            features,
            target,
            profile,
            output_files,
            stdout,
            stderr,
            compile_time_ms,
            sources_kind,
            rustc_version,
        )?;
        self.register_staged(&staged, RegistrationWait::Patient)?
            .context("registering a stored entry")
    }

    /// Phase 1 of a put: stage, hash and publish every output as a blob and
    /// build the entry's metadata, without touching the index.
    #[allow(clippy::too_many_arguments)]
    fn stage_put(
        &self,
        cache_key: &str,
        crate_name: &str,
        crate_types: &[String],
        features: &[String],
        target: &str,
        profile: &str,
        output_files: &[(PathBuf, String)],
        stdout: &str,
        stderr: &str,
        compile_time_ms: u64,
        sources_kind: PutSources<'_>,
        rustc_version: Option<&str>,
    ) -> Result<StagedPut> {
        self.refuse_write("store an entry")?;
        let allow_source_hardlinks = !matches!(sources_kind, PutSources::Independent);
        let expected = match sources_kind {
            PutSources::Snapshots(expected) => Some(expected),
            PutSources::Outputs | PutSources::Independent => None,
        };

        // Phase 1: stage every output into a private snapshot and hash THE
        // SNAPSHOT — never the live build output — before any committed entry
        // can reference it. The digest is computed over exactly the bytes
        // that will be published under it, so a post-build mutator (strip,
        // codesign, wasm post-processing) changing the file between staging
        // and hashing cannot store content X under address H(Y) (review
        // finding #3). No DB writes happen here, so a crash leaves at most an
        // unpublished staging file (`sweep_stale_staging`) or orphan blob
        // files (`sweep_orphan_blobs`), never a half-registered entry.
        // `sources` is kept so Phase 2 can re-materialize a blob if a
        // concurrent remove unlinks it.
        let mut cached_files = Vec::new();
        let mut sources: Vec<(PathBuf, bool)> = Vec::new();
        let mut seen_output_blobs = std::collections::HashSet::new();
        let mut put_result = StorePutResult::default();
        for (index, (source_path, store_name)) in output_files.iter().enumerate() {
            let expected_hash = expected.and_then(|expected| expected.get(index));
            // Every writer funnels through here, and the index checks over
            // committed metadata read these names back, so the same predicate
            // gates both: a name the verifier would call corrupt metadata must
            // never reach `meta.json` in the first place.
            anyhow::ensure!(
                kache_format::is_safe_stored_artifact_name(store_name),
                "refusing to cache an artifact with an unsafe name: {store_name}"
            );
            // The mode is read from the compiler's output, never from the
            // staging snapshot taken below. That snapshot is authoritative for
            // *bytes* — hashing it rather than the live output is the whole
            // point of #822 — but it is not authoritative for permissions:
            // `stage_blob_from_source` prefers `try_reflink`, whose Linux
            // implementation creates the temp with `File::create` before the
            // FICLONE ioctl, so a 0o755 binary reads back at the umask on every
            // CoW filesystem (btrfs, XFS-with-reflink, ZFS >= 2.2, bcachefs).
            // `fs::copy` and macOS `clonefile` happen to preserve it, which is
            // why ext4 CI and macOS did not notice #822 undoing #648's restore
            // fix: recorded `executable: false`, a `harness = false` test binary
            // classifies as `Other("rustc:unknown")`, restores via `Hardlink`
            // with no 0o755, and cargo fails the run with "Permission denied
            // (os error 13)".
            //
            // A failed stat is an error rather than a silent `false`, because
            // `false` is precisely the wrong value this guards against — and
            // staging opens the same path one line below regardless.
            let source_meta = fs::metadata(source_path)
                .with_context(|| format!("stating compiler output for {store_name}"))?;
            let executable = crate::filesystem::is_executable(&source_meta);
            let use_source_hardlink =
                source_hardlink_allowed::<P>(allow_source_hardlinks, store_name, executable)
                    || executable_hardlink_eligible::<P>(
                        allow_source_hardlinks,
                        store_name,
                        executable,
                        crate_types,
                    );
            // A hardlinked snapshot turns the output read-only with it. When
            // the snapshot is not what gets published, the output gets back
            // the mode it had, not a guess at it.
            let source_permissions = source_meta.permissions();

            // The output's digest, read before any snapshot. When a blob
            // already holds these bytes there is nothing to stage or publish:
            // the entry references that blob (a snapshot would only be
            // discarded as a lost race). Otherwise the digest names the shard
            // the snapshot is staged in (`stage_blob_beside`), and the
            // snapshot's own digest below is still the address. An unreadable
            // output stages in `staging/` as before.
            //
            // A file at the address is taken for the output's bytes only at
            // the output's size, and the entry records the output's size, not
            // the file's. A file of another size does not hold these bytes (a
            // write cut short by a crash before a deferred flush, a writer
            // that ignored the read-only bit, a store copied with stand-ins):
            // adopting its size made every later hit's size check pass, and
            // a one-byte object reached the linker. Such an output is staged,
            // and the snapshot replaces the file below.
            // A handed-off snapshot's digest was read by the wrapper before
            // the compile returned: that, not whatever the file holds now,
            // is the address.
            let predicted = match expected_hash {
                Some(hash) => Some(hash.clone()),
                None => crate::file_hash::hash_file(source_path).ok(),
            };
            if let Some(hash) = &predicted
                && let Ok(blob_meta) = fs::metadata(self.blob_path(hash))
                && blob_meta.is_file()
                && blob_meta.len() == source_meta.len()
            {
                let size = source_meta.len();
                if size == 0 && !zero_byte_is_valid_output::<P>(store_name, crate_types) {
                    anyhow::bail!("refusing to cache zero-byte artifact: {}", store_name);
                }
                if seen_output_blobs.insert(hash.clone()) {
                    put_result.output_blobs += 1;
                    put_result.duplicate_blobs += 1;
                }
                cached_files.push(CachedFile {
                    name: store_name.clone(),
                    size,
                    hash: hash.clone(),
                    executable,
                });
                sources.push((source_path.clone(), use_source_hardlink));
                continue;
            }
            let (staged, ingest) = match &predicted {
                Some(predicted) => {
                    self.stage_blob_beside(source_path, use_source_hardlink, predicted)?
                }
                None => self.stage_blob_from_source(source_path, use_source_hardlink)?,
            };
            let unshare = |blob: Option<&Path>| {
                if matches!(ingest, StoreIngest::Hardlink) {
                    restore_source_permissions_if_unshared(source_path, blob, &source_permissions);
                }
            };
            let staged_meta = match fs::metadata(&staged) {
                Ok(meta) => meta,
                Err(e) => {
                    Self::discard_staged_blob(&staged);
                    unshare(None);
                    return Err(anyhow::Error::new(e)
                        .context(format!("stating staged blob for {store_name}")));
                }
            };
            let size = staged_meta.len();
            if size == 0 && !zero_byte_is_valid_output::<P>(store_name, crate_types) {
                Self::discard_staged_blob(&staged);
                unshare(None);
                anyhow::bail!("refusing to cache zero-byte artifact: {}", store_name);
            }

            let hash = match crate::file_hash::hash_file(&staged) {
                Ok(hash) => hash,
                Err(error) => {
                    Self::discard_staged_blob(&staged);
                    unshare(None);
                    return Err(error);
                }
            };
            if let Some(expected_hash) = expected_hash
                && hash != *expected_hash
            {
                Self::discard_staged_blob(&staged);
                unshare(None);
                anyhow::bail!(
                    "{store_name} changed after the compile returned (the compiler wrote {expected_hash}, \
                     the snapshot now hashes to {hash}); refusing to store it"
                );
            }
            // The snapshot's bytes are `hash`'s, so a file at that address
            // of another size is not a blob of them: put the snapshot there
            // instead. Unlinking it outside the write lock is the concurrent
            // removal every put already survives (the locked phase puts a
            // blob back), and an entry that adopted the file stops matching
            // its size, so its next lookup misses instead of restoring it.
            self.discard_foreign_blob(&hash, size);
            if seen_output_blobs.insert(hash.clone()) {
                put_result.output_blobs += 1;
                if self.blob_path(&hash).is_file() {
                    put_result.duplicate_blobs += 1;
                } else {
                    put_result.new_blobs += 1;
                }
            }

            if !self.publish_staged_blob(&staged, ingest, &hash, size)? {
                unshare(Some(&self.blob_path(&hash)));
            }

            cached_files.push(CachedFile {
                name: store_name.clone(),
                size,
                hash,
                executable,
            });
            sources.push((source_path.clone(), use_source_hardlink));
        }

        self.staged_entry(
            EntryFields {
                cache_key,
                crate_name,
                crate_types,
                features,
                target,
                profile,
                stdout,
                stderr,
                compile_time_ms,
                rustc_version,
            },
            cached_files,
            sources,
            put_result,
            matches!(sources_kind, PutSources::Outputs),
        )
    }

    /// The metadata of an entry whose blobs are published, ready for
    /// [`Self::register_staged`].
    fn staged_entry(
        &self,
        fields: EntryFields<'_>,
        cached_files: Vec<CachedFile>,
        sources: Vec<(PathBuf, bool)>,
        result: StorePutResult,
        seed_outputs: bool,
    ) -> Result<StagedPut> {
        let EntryFields {
            cache_key,
            crate_name,
            crate_types,
            features,
            target,
            profile,
            stdout,
            stderr,
            compile_time_ms,
            rustc_version,
        } = fields;
        let total_size = cached_files.iter().map(|file| file.size).sum();
        let content_hash = compute_content_hash(&cached_files);
        let result = StorePutResult {
            outputs: cached_files
                .iter()
                .map(|file| StoredOutput {
                    name: file.name.clone(),
                    size: file.size,
                    hash: file.hash.clone(),
                })
                .collect(),
            ..result
        };

        // Record which rustc `--emit` kinds this entry actually contains, derived
        // from the stored output files (kunobi-ninja/kache#325). Lookup rejects an
        // entry that doesn't cover what the invocation's `--emit` requested.
        let emit_kinds = emit_kinds_for_files::<P>(&cached_files);

        // Capture the compiler's diagnostics so a cache hit can replay them
        // verbatim — warning gates / `-D warnings` then behave identically on a
        // hit vs a miss (kunobi-ninja/kache#336). Optionally capped against
        // pathological streams; uncapped by default for full fidelity.
        let diag_cap = self.options.max_diagnostics_bytes;

        // Write metadata (only meta.json in the entry directory)
        let meta = EntryMeta {
            cache_key: cache_key.to_string(),
            key_schema: kache_format::CACHE_KEY_VERSION,
            rustc_version: rustc_version.map(str::to_owned),
            crate_name: crate_name.to_string(),
            crate_types: crate_types.to_vec(),
            files: cached_files,
            stdout: cap_diagnostics(stdout, diag_cap),
            stderr: cap_diagnostics(stderr, diag_cap),
            features: features.to_vec(),
            target: target.to_string(),
            profile: profile.to_string(),
            compile_time_ms,
            emit_kinds,
        };
        let meta_json =
            serde_json::to_string_pretty(&meta).context("serializing entry metadata")?;
        Ok(StagedPut {
            meta,
            meta_json,
            crate_type_str: crate_types.join(","),
            num_features: features.len() as i64,
            total_size,
            content_hash,
            sources,
            result,
            seed_outputs,
            unit: String::new(),
            registry_package: None,
        })
    }

    /// Phase 2 of a put: register a staged entry and its blob references in
    /// one transaction. With [`RegistrationWait::AtMost`], an index whose
    /// write lock is still held elsewhere after that wait registers nothing
    /// and returns `None`: the blobs stay published and unreferenced, and the
    /// staged entry can be registered later, here or by another process.
    fn register_staged(
        &self,
        staged: &StagedPut,
        wait: RegistrationWait,
    ) -> Result<Option<StorePutResult>> {
        self.refuse_write("store an entry")?;
        let prestaged = self.prestage_meta(staged);
        let db = self.db();
        let tx = match wait {
            RegistrationWait::Patient => self.begin_entry_registration(&db)?,
            RegistrationWait::AtMost(wait) => match self.try_begin_entry_registration(&db, wait) {
                Ok(tx) => tx,
                Err(error) if is_sqlite_busy(&error) => return Ok(None),
                Err(error) => return Err(error.into()),
            },
        };
        self.register_in(&tx, staged, prestaged.as_ref())?;
        tx.commit()?;
        self.finish_strict_durability(&staged.meta.cache_key)?;
        self.seed_registered(staged);
        Ok(Some(staged.result.clone()))
    }

    /// Register a staged entry and its blob references on `conn`, which
    /// holds the index's write lock in a transaction (or a savepoint of one)
    /// that the caller commits.
    fn register_in(
        &self,
        conn: &rusqlite::Connection,
        staged: &StagedPut,
        prestaged: Option<&MetaPrestage>,
    ) -> Result<()> {
        let cache_key = staged.meta.cache_key.as_str();
        let entry_dir = self.entry_dir(cache_key);
        let meta_path = entry_dir.join("meta.json");
        // Phase 2: register the entry and all of its blob references in a single
        // transaction. Entries stay pending until a verified flush completes.
        // Either the whole entry (with correct refcounts) becomes
        // visible, or none of it does — no refcount drift, no half-written row.
        //
        // `meta.json` is written INSIDE this transaction (#670), after the
        // write lock is held, so its appearance on disk is serialized against
        // `remove_entry_guarded`'s locked cleanup pass. Written before the
        // lock, a fresh meta could land between a racing removal's committed
        // row delete and its cleanup pass — whose republication check sees no
        // row for this key yet and deletes the directory, fresh meta included
        // — stranding this put's committed row with no artifacts and leaking
        // its refcounts until doctor or an index rebuild.
        //
        // A prior generation of this cache_key may still hold blob
        // references, most commonly a stranded row whose removal was
        // refused (#276) and that this put is about to overwrite via
        // INSERT OR REPLACE. Release them in this same transaction, before
        // this generation's increments and whatever the row's `committed`
        // state: a committed-but-stranded row is exactly the shape that
        // funnels back into put. Pre-#608 rows whose mapping the GC
        // backfill hasn't materialized yet still slip through (there is
        // nothing to decrement by); those remain `doctor --repair` /
        // reconcile territory.
        release_entry_blob_refs(conn, cache_key)?;
        for (file, (source, use_source_hardlink)) in
            staged.meta.files.iter().zip(staged.sources.iter())
        {
            let inserted = conn.execute(
                "INSERT OR IGNORE INTO blobs (hash, size, refcount) VALUES (?1, ?2, 1)",
                params![file.hash, file.size as i64],
            )?;
            if inserted == 0 {
                conn.execute(
                    "UPDATE blobs SET refcount = refcount + 1 WHERE hash = ?1",
                    params![file.hash],
                )?;
            }
            // Race guard: the INSERT/UPDATE above holds the write lock, and
            // `remove_entry` only unlinks a blob while holding that same lock,
            // so a concurrent reclaim cannot interleave here. If a remove
            // unlinked this blob between Phase 1 and now, re-materialize it
            // before we commit a reference to it — and verify the digest,
            // since the re-ingest reads the LIVE source (review finding #3).
            self.rematerialize_and_verify(
                source,
                &file.hash,
                file.size,
                &file.name,
                *use_source_hardlink,
            )?;
        }
        record_entry_blobs(conn, cache_key, &staged.meta.files)?;
        // The write lock is held from the statements above (record_entry_blobs
        // always issues at least the DELETE). Materialize meta.json under it:
        // a concurrent removal's cleanup pass takes the same lock before it
        // deletes anything, so it runs either entirely before this write (this
        // put then re-creates the directory) or entirely after this
        // transaction commits (its republication check then sees this row and
        // leaves the directory alone). The staged write + atomic rename means
        // no reader — locked or not — can ever observe a truncated or
        // partially written meta.json, and the rename's parent-directory
        // fsync makes the new name durable alongside the contents.
        //
        // The directory and the bytes were written before the lock when they
        // could be (`prestaged`): under it, only the rename that makes
        // meta.json appear runs. A staged file a racing removal's cleanup
        // took with the directory meanwhile is written again here.
        if !prestaged.is_some_and(|meta| meta.publish(&meta_path)) {
            fs::create_dir_all(&entry_dir).context("creating entry directory")?;
            let durable = self.durable_writes();
            crate::atomic::atomic_replace_deferrable(
                &meta_path,
                staged.meta_json.as_bytes(),
                durable,
            )
            .context("writing entry metadata")?;
        }
        conn.execute(
            "INSERT OR REPLACE INTO entries (cache_key, crate_name, crate_type, profile, num_features, size, content_hash, compile_time_ms, key_schema, committed, durable, compile_time_backfilled, unit_id, rustc_version, registry_package) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10, 1, ?11, ?12, ?13)",
            params![cache_key, staged.meta.crate_name, staged.crate_type_str, staged.meta.profile, staged.num_features, staged.total_size as i64, staged.content_hash, staged.meta.compile_time_ms as i64, kache_format::CACHE_KEY_VERSION, false, staged.unit, staged.meta.rustc_version, staged.registry_package],
        )?;
        Ok(())
    }

    /// The entry directory and meta.json bytes of `staged`, written before
    /// the index's write lock is taken ([`MetaPrestage`]). `None` when they
    /// could not be (the registration then writes them under the lock).
    fn prestage_meta(&self, staged: &StagedPut) -> Option<MetaPrestage> {
        let entry_dir = self.entry_dir(&staged.meta.cache_key);
        let created_dir = !entry_dir.is_dir();
        if let Err(error) = fs::create_dir_all(&entry_dir) {
            tracing::debug!(%error, "prestaging entry metadata: {}", entry_dir.display());
            return None;
        }
        let mut prestage = MetaPrestage {
            meta: None,
            published: std::cell::Cell::new(false),
            made_dir: created_dir.then(|| entry_dir.clone()),
        };
        match crate::atomic::stage_replace(
            &entry_dir.join("meta.json"),
            staged.meta_json.as_bytes(),
            self.durable_writes(),
        ) {
            Ok(meta) => {
                prestage.meta = Some(meta);
                Some(prestage)
            }
            Err(error) => {
                tracing::debug!(%error, "prestaging entry metadata: {}", entry_dir.display());
                None
            }
        }
    }

    /// What follows a staged entry's registration once committed.
    fn seed_registered(&self, staged: &StagedPut) {
        // Both ingest phases may hardlink a compiler output to the immutable
        // blob and mark the shared inode read-only, changing ctime. Seed only
        // after the transaction's final rematerialization. Independent (C/C++)
        // puts use disposable staging paths and deliberately do not seed them.
        if staged.seed_outputs {
            for (file, (source, _)) in staged.meta.files.iter().zip(&staged.sources) {
                // The Rust wrapper expands dep-info back to absolute paths
                // immediately after `put`, so it is not stable here.
                if P::stable_after_store(&file.name) {
                    self.record_known_file_hash(source, &file.hash);
                }
            }
        }
    }

    /// Open the write transaction that registers a stored entry, the write
    /// lock taken at once (`BEGIN IMMEDIATE`) so no statement inside it can
    /// find the index busy. A lock still held elsewhere after the busy
    /// timeout is asked for again, up to [`STORE_LOCK_ATTEMPTS`] times: a
    /// burst of stores on a disk whose journal stalls can keep the lock
    /// queued past one timeout, and the entry is worth more than the wait
    /// (its next build would compile it again).
    /// `db` is this store's connection ([`Self::db`]), which the caller
    /// holds for as long as the transaction lives.
    fn begin_entry_registration<'db>(
        &self,
        db: &'db Connection,
    ) -> rusqlite::Result<rusqlite::Transaction<'db>> {
        begin_write_waiting(db, "registering an entry")
    }

    /// [`Self::begin_entry_registration`] in one attempt that waits at most
    /// `wait` for the write lock, the connection's own busy timeout given
    /// back afterwards.
    fn try_begin_entry_registration<'db>(
        &self,
        db: &'db Connection,
        wait: Duration,
    ) -> rusqlite::Result<rusqlite::Transaction<'db>> {
        let _ = crate::index_turns::set_index_busy_wait(db, wait);
        let started =
            rusqlite::Transaction::new_unchecked(db, rusqlite::TransactionBehavior::Immediate);
        self.give_back_busy_timeout();
        started
    }

    /// Import a remotely downloaded entry into the database.
    ///
    /// Downloaded entries arrive as tar archives extracted into the entry
    /// directory (old format: artifact files alongside meta.json). This
    /// method moves the artifact files into the content-addressed blob
    /// store and records them in the `blobs` table, leaving only
    /// `meta.json` in the entry directory.
    /// Strict stores verify and flush before success. A failed flush leaves
    /// committed entries pending for retry rather than certifying their bytes.
    pub fn import_downloaded_entry(&self, cache_key: &str) -> Result<()> {
        self.import_downloaded_entry_with_prediction(cache_key, None)
    }

    fn import_downloaded_entry_with_prediction(
        &self,
        cache_key: &str,
        prediction: Option<&ImportedPrediction<'_>>,
    ) -> Result<()> {
        self.refuse_write("import an entry")?;
        let entry_dir = self.entry_dir(cache_key);
        let meta_path = entry_dir.join("meta.json");
        let content = fs::read_to_string(&meta_path).context("reading downloaded meta.json")?;
        let meta: EntryMeta =
            serde_json::from_str(&content).context("parsing downloaded meta.json")?;

        // Remote `meta.json` is untrusted (a shared / MITM'd bucket can poison
        // its `files[]`), so validate the trust boundary before any field reaches
        // path construction, the blob store, or the user's `target/` (#211).
        let short_key = cache_key.get(..16).unwrap_or(cache_key);
        for cached_file in &meta.files {
            // C: a malformed `hash` becomes a shard path component (`&hash[..2]`)
            // — reject anything that isn't a 64-char blake3 hex digest so it can
            // never panic a slice or escape the blob shard.
            if !kache_format::is_blob_hash(&cached_file.hash) {
                anyhow::bail!(
                    "downloaded entry {short_key}: rejecting file {} — malformed blob hash {:?}",
                    cached_file.name,
                    cached_file.hash,
                );
            }
            // B: a `name` that is absolute or contains `..` escapes the entry dir
            // on join — require a single normal component.
            if !kache_format::is_safe_artifact_name(&cached_file.name) {
                anyhow::bail!(
                    "downloaded entry {short_key}: rejecting unsafe artifact name {:?}",
                    cached_file.name,
                );
            }

            let file_path = entry_dir.join(&cached_file.name);
            if !file_path.is_file() {
                anyhow::bail!(
                    "downloaded entry {short_key} missing file: {}",
                    cached_file.name
                );
            }
            let file_meta = fs::metadata(&file_path).with_context(|| {
                format!("downloaded entry {short_key}: stat {}", cached_file.name)
            })?;
            if file_meta.len() != cached_file.size {
                anyhow::bail!(
                    "downloaded entry {short_key} file {} size mismatch (expected {}, got {})",
                    cached_file.name,
                    cached_file.size,
                    file_meta.len(),
                );
            }
            // A: re-hash the bytes and reject if they don't match the claimed
            // address. Size-only is insufficient for untrusted content — a
            // same-length substituted/corrupted object would otherwise be
            // installed under its claimed hash and hardlinked into the build as
            // if content-verified. blake3 is fast; do it before any rename/INSERT.
            let actual = crate::file_hash::hash_file(&file_path).with_context(|| {
                format!(
                    "downloaded entry {short_key}: hashing {} for trust-boundary check",
                    cached_file.name
                )
            })?;
            if actual != cached_file.hash {
                anyhow::bail!(
                    "downloaded entry {short_key}: content hash mismatch for {} \
                     (claimed {}, actual {})",
                    cached_file.name,
                    cached_file.hash,
                    actual,
                );
            }
        }

        let total_size: u64 = meta.files.iter().map(|f| f.size).sum();

        let content_hash = compute_content_hash(&meta.files);

        // Install missing blobs and register references under the same writer
        // lock, so removal cannot reclaim a blob between installation and commit.
        // Content verification above and the strict flush below stay outside it.
        let crate_type_str = meta.crate_types.join(",");
        let num_features = meta.features.len() as i64;
        let db = self.db();
        let tx =
            rusqlite::Transaction::new_unchecked(&db, rusqlite::TransactionBehavior::Immediate)?;
        // A second download of a committed key (two daemons, a retried
        // prefetch) replaces a generation that already holds references.
        release_entry_blob_refs(&tx, cache_key)?;
        for cached_file in &meta.files {
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO blobs (hash, size, refcount) VALUES (?1, ?2, 1)",
                params![cached_file.hash, cached_file.size as i64],
            )?;
            if inserted == 0 {
                tx.execute(
                    "UPDATE blobs SET refcount = refcount + 1 WHERE hash = ?1",
                    params![cached_file.hash],
                )?;
            }
            self.move_verified_blob(&entry_dir, cached_file)?;
        }
        record_entry_blobs(&tx, cache_key, &meta.files)?;
        tx.execute(
            "INSERT OR REPLACE INTO entries (cache_key, crate_name, crate_type, profile, num_features, size, content_hash, compile_time_ms, key_schema, committed, durable, imported_at, compile_time_backfilled, rustc_version) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, ?10, unixepoch(), 1, ?11)",
            params![cache_key, meta.crate_name, crate_type_str, meta.profile, num_features, total_size as i64, content_hash, meta.compile_time_ms as i64, meta.key_schema, false, meta.rustc_version],
        )?;
        if let Some(prediction) = prediction {
            prediction.record(&tx)?;
        }
        tx.commit()?;

        // Remove downloaded duplicates whose content-addressed inode already
        // existed. The locked installation above preserves that winner.
        for cached_file in &meta.files {
            let file_path = entry_dir.join(&cached_file.name);
            if file_path.is_file() {
                let _ = fs::remove_file(&file_path);
            }
        }

        self.finish_strict_durability(cache_key)?;
        Ok(())
    }

    /// Import a restored entry into the local store.
    ///
    /// This is the format-agnostic seam future remote layouts should call.
    /// A failed import must not leave an uncommitted `meta.json` behind: daemon
    /// download waiters use the extracted directory as a wake-up hint, and the
    /// residue could otherwise be mistaken for a published entry. Cleanup is
    /// serialized with Store publishers and preserves any committed generation
    /// that won the race.
    pub fn import_restored_entry(&self, cache_key: &str) -> Result<()> {
        self.import_restored_entry_with_prediction(cache_key, None)
    }

    /// Commit the imported entry and its declared inputs in one transaction.
    pub fn import_restored_entry_with_prediction(
        &self,
        cache_key: &str,
        prediction: Option<&ImportedPrediction<'_>>,
    ) -> Result<()> {
        self.refuse_write("import an entry")?;
        match self.import_downloaded_entry_with_prediction(cache_key, prediction) {
            Ok(()) => Ok(()),
            Err(import_error) => match self.discard_uncommitted_restored_entry(cache_key) {
                Ok(()) => Err(import_error),
                Err(cleanup_error) => Err(import_error.context(format!(
                    "also failed to discard uncommitted restored entry: {cleanup_error:#}"
                ))),
            },
        }
    }

    /// Remove extraction residue only when no committed row owns this key.
    ///
    /// An immediate transaction acquires SQLite's cross-process writer lock
    /// before the row check and keeps it through directory removal. A concurrent
    /// publisher therefore either commits first (and is preserved) or publishes
    /// after the stale directory is gone.
    pub fn discard_uncommitted_restored_entry(&self, cache_key: &str) -> Result<()> {
        self.refuse_write("discard an uncommitted restored entry")?;
        self.discard_uncommitted_restored_entry_inner(cache_key, || {}, || {})
    }

    fn discard_uncommitted_restored_entry_inner(
        &self,
        cache_key: &str,
        before_write_lock: impl FnOnce(),
        after_write_lock: impl FnOnce(),
    ) -> Result<()> {
        if !kache_format::is_valid_cache_key(cache_key) {
            anyhow::bail!("refusing to discard invalid restored cache key");
        }

        // The test hooks make both sides of lock acquisition observable
        // without weakening the production lock or relying on scheduler
        // sleeps.
        before_write_lock();
        let db = self.db();
        let tx =
            rusqlite::Transaction::new_unchecked(&db, rusqlite::TransactionBehavior::Immediate)?;
        after_write_lock();
        let committed: i64 = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM entries WHERE cache_key = ?1 AND committed = 1)",
            params![cache_key],
            |row| row.get(0),
        )?;
        if committed == 0 {
            let entry_dir = self.entry_dir(cache_key);
            match fs::remove_dir_all(&entry_dir) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "removing uncommitted restored entry {}",
                            entry_dir.display()
                        )
                    });
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Move an already-verified artifact while the caller holds SQLite's writer
    /// lock. Rechecking the destination under that lock preserves a winner's
    /// inode, including one another entry has already flushed.
    /// A file at the address that is not the blob's size is not its blob
    /// ([`blob_in_place`]): the verified artifact replaces it.
    fn move_verified_blob(&self, entry_dir: &Path, file: &CachedFile) -> Result<bool> {
        let blob = self.blob_path(&file.hash);
        if !blob_in_place(&blob, file.size) {
            let artifact = entry_dir.join(&file.name);
            if !artifact.is_file() {
                anyhow::bail!("verified restored blob vanished during batch import");
            }
            replacing_foreign_blob(&blob, file.size);
            fs::create_dir_all(blob.parent().expect("blob path has a parent"))?;
            fs::rename(&artifact, &blob)?;
            set_blob_readonly(&blob);
            return Ok(true);
        }
        Ok(false)
    }

    /// Import already stream-verified restored entries with one SQLite
    /// transaction for the whole batch.
    ///
    /// Registration trusts the stream hashes: callers may only construct
    /// [`VerifiedRestoredEntry`] after extraction verified each byte against
    /// `meta.files[].hash`. This method still performs a complete metadata and
    /// on-disk length preflight before moving blobs or opening the transaction.
    /// Strict stores then verify and flush before success; a failed flush can
    /// leave committed rows pending for retry.
    pub fn import_verified_restored_entries(
        &self,
        entries: &[VerifiedRestoredEntry],
    ) -> Result<usize> {
        self.refuse_write("import entries")?;
        let mut cache_keys = std::collections::HashSet::new();
        for entry in entries {
            if !kache_format::is_valid_cache_key(&entry.cache_key)
                || entry.meta.cache_key != entry.cache_key
            {
                anyhow::bail!("verified restore has an invalid cache-key binding");
            }
            if entry.meta.key_schema != kache_format::CACHE_KEY_VERSION {
                anyhow::bail!(
                    "verified restore {} uses incompatible key schema {}",
                    &entry.cache_key[..16],
                    entry.meta.key_schema
                );
            }
            if !kache_format::is_valid_crate_name(&entry.meta.crate_name) {
                anyhow::bail!("verified restore has an unsafe crate name");
            }
            if !cache_keys.insert(entry.cache_key.as_str()) {
                anyhow::bail!("verified restore batch contains a duplicate cache key");
            }

            let entry_dir = self.entry_dir(&entry.cache_key);
            let meta_bytes = fs::read(entry_dir.join("meta.json"))
                .context("reading stream-verified entry metadata")?;
            let disk_meta: EntryMeta = serde_json::from_slice(&meta_bytes)
                .context("parsing stream-verified entry metadata")?;
            if disk_meta != entry.meta {
                anyhow::bail!("verified restore metadata changed after extraction");
            }

            let mut artifact_names = std::collections::HashSet::new();
            for file in &entry.meta.files {
                if !kache_format::is_safe_artifact_name(&file.name)
                    || !kache_format::is_valid_cache_key(&file.hash)
                    || !artifact_names.insert(file.name.as_str())
                {
                    anyhow::bail!(
                        "verified restore contains unsafe or duplicate artifact metadata"
                    );
                }
                let artifact = entry_dir.join(&file.name);
                let actual_size = fs::metadata(&artifact)
                    .with_context(|| format!("stat verified artifact {}", file.name))?
                    .len();
                if actual_size != file.size {
                    anyhow::bail!(
                        "verified artifact {} size mismatch (expected {}, got {})",
                        file.name,
                        file.size,
                        actual_size
                    );
                }
            }
        }

        // Install missing blobs and register the batch under one writer lock.
        // Preflight and the strict durability flush remain outside the lock.
        let db = self.db();
        let tx =
            rusqlite::Transaction::new_unchecked(&db, rusqlite::TransactionBehavior::Immediate)?;
        let mut imported = 0usize;
        for entry in entries {
            let meta = &entry.meta;
            let total_size: u64 = meta.files.iter().map(|file| file.size).sum();
            let crate_type = meta.crate_types.join(",");
            let content_hash = compute_content_hash(&meta.files);
            // An unfinished generation cannot win INSERT OR IGNORE. Keep its
            // mappings until we release its references below.
            tx.execute(
                "DELETE FROM entries WHERE cache_key = ?1 AND committed = 0",
                params![entry.cache_key],
            )?;
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO entries (cache_key, crate_name, crate_type, profile, num_features, size, content_hash, compile_time_ms, key_schema, committed, durable, imported_at, compile_time_backfilled, rustc_version) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10, unixepoch(), 1, ?11)",
                params![
                    entry.cache_key,
                    meta.crate_name,
                    crate_type,
                    meta.profile,
                    meta.features.len() as i64,
                    total_size as i64,
                    content_hash,
                    meta.compile_time_ms as i64,
                    meta.key_schema,
                    false,
                    meta.rustc_version
                ],
            )?;
            // A retried download can repair a missing CAS blob even when its
            // committed row already exists. Keep its references unchanged.
            let entry_dir = self.entry_dir(&entry.cache_key);
            for file in &meta.files {
                self.move_verified_blob(&entry_dir, file)?;
            }
            if inserted == 0 {
                continue;
            }
            // This key had an unfinished row or none at all. Release its old
            // mappings before counting the new files, preserving shared blobs
            // even when an older importer failed to count every mapping.
            release_entry_blob_refs(&tx, &entry.cache_key)?;

            for file in &meta.files {
                let added = tx.execute(
                    "INSERT OR IGNORE INTO blobs (hash, size, refcount) VALUES (?1, ?2, 1)",
                    params![file.hash, file.size as i64],
                )?;
                if added == 0 {
                    tx.execute(
                        "UPDATE blobs SET refcount = refcount + 1 WHERE hash = ?1",
                        params![file.hash],
                    )?;
                }
            }
            record_entry_blobs(&tx, &entry.cache_key, &meta.files)?;
            tx.execute(
                "UPDATE entries SET committed = 1 WHERE cache_key = ?1",
                params![entry.cache_key],
            )?;
            imported += 1;
        }
        tx.commit()?;

        for entry in entries {
            let entry_dir = self.entry_dir(&entry.cache_key);
            for file in &entry.meta.files {
                let artifact = entry_dir.join(&file.name);
                if artifact.is_file() {
                    let _ = fs::remove_file(artifact);
                }
            }
            self.finish_strict_durability(&entry.cache_key)?;
        }
        Ok(imported)
    }

    /// Read the authoritative blob reference graph from committed entry
    /// metadata. The caller must hold SQLite's write lock so a publisher or
    /// remover cannot change the row/meta pairing during the scan (#819).
    /// A strict call fails on the first entry that does not verify; with
    /// `drop_unverifiable` those entries are left out and returned instead.
    fn authoritative_blob_index(
        &self,
        conn: &Connection,
        drop_unverifiable: bool,
    ) -> Result<(AuthoritativeBlobIndex, Vec<String>)> {
        let keys: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT cache_key FROM entries WHERE committed = 1 ORDER BY cache_key")?;
            stmt.query_map([], |row| row.get(0))?
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut index = AuthoritativeBlobIndex::default();
        let mut dropped = Vec::new();
        for key in keys {
            let files = match self.verified_entry_files(&key) {
                Ok(files) => files,
                Err(error) if drop_unverifiable => {
                    tracing::warn!("removing an entry that failed verification: {error:#}");
                    dropped.push(key);
                    continue;
                }
                Err(error) => return Err(error),
            };
            for file in files {
                *index
                    .entry_mappings
                    .entry((key.clone(), file.hash.clone()))
                    .or_insert(0) += 1;
                match index.blobs.entry(file.hash.clone()) {
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        slot.insert((file.size as i64, 1));
                    }
                    std::collections::btree_map::Entry::Occupied(mut slot) => {
                        let (size, refs) = slot.get_mut();
                        if *size != file.size as i64 {
                            anyhow::bail!(
                                "blob {} has conflicting sizes in committed metadata",
                                file.hash
                            );
                        }
                        *refs += 1;
                    }
                }
            }
        }
        Ok((index, dropped))
    }

    /// The files a committed entry's `meta.json` names, each checked against
    /// its blob on disk. An error means the entry cannot be restored as
    /// recorded: its metadata is missing or unreadable, names an unsafe file,
    /// or points at a blob that is gone or has another size.
    fn verified_entry_files(&self, key: &str) -> Result<Vec<CachedFile>> {
        let meta_path = self.entry_dir(key).join("meta.json");
        let content = fs::read_to_string(&meta_path)
            .with_context(|| format!("entry {key}: reading authoritative meta.json"))?;
        let meta: EntryMeta = serde_json::from_str(&content)
            .with_context(|| format!("entry {key}: parsing authoritative meta.json"))?;
        for file in &meta.files {
            if !kache_format::is_blob_hash(&file.hash)
                || !kache_format::is_safe_stored_artifact_name(&file.name)
            {
                anyhow::bail!("entry {key}: invalid blob metadata");
            }
            let blob_path = self.blob_path(&file.hash);
            let actual_size = fs::metadata(&blob_path)
                .with_context(|| format!("entry {key}: reading blob {}", file.hash))?
                .len();
            if actual_size != file.size {
                anyhow::bail!(
                    "entry {key}: blob {} size mismatch (expected {}, got {})",
                    file.hash,
                    file.size,
                    actual_size
                );
            }
        }
        Ok(meta.files)
    }

    fn indexed_blob_graph(&self, conn: &Connection) -> Result<AuthoritativeBlobIndex> {
        let entry_mappings = {
            let mut stmt = conn.prepare("SELECT cache_key, hash, refs FROM entry_blobs")?;
            stmt.query_map([], |row| Ok(((row.get(0)?, row.get(1)?), row.get(2)?)))?
                .collect::<Result<std::collections::BTreeMap<_, _>, _>>()?
        };
        let blobs = {
            let mut stmt = conn.prepare("SELECT hash, size, refcount FROM blobs")?;
            stmt.query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))?
                .collect::<Result<std::collections::BTreeMap<_, _>, _>>()?
        };
        Ok(AuthoritativeBlobIndex {
            entry_mappings,
            blobs,
        })
    }

    fn compare_blob_indexes(
        expected: &AuthoritativeBlobIndex,
        actual: &AuthoritativeBlobIndex,
    ) -> BlobIndexDrift {
        let entry_mappings = expected
            .entry_mappings
            .keys()
            .chain(actual.entry_mappings.keys())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .filter(|key| expected.entry_mappings.get(*key) != actual.entry_mappings.get(*key))
            .count();
        let blobs = expected
            .blobs
            .keys()
            .chain(actual.blobs.keys())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .filter(|hash| expected.blobs.get(*hash) != actual.blobs.get(*hash))
            .count();
        BlobIndexDrift {
            entry_mappings,
            blobs,
        }
    }

    /// Verify that `entry_blobs` and `blobs` exactly match committed entry
    /// metadata. The write lock makes the filesystem/SQLite comparison stable.
    pub fn blob_index_drift(&self) -> Result<BlobIndexDrift> {
        self.db().execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| {
            let (expected, _) = self.authoritative_blob_index(&self.db(), false)?;
            let actual = self.indexed_blob_graph(&self.db())?;
            Ok(Self::compare_blob_indexes(&expected, &actual))
        })();
        match result {
            Ok(drift) => {
                self.db().execute_batch("COMMIT")?;
                Ok(drift)
            }
            Err(error) => {
                let _ = self.db().execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    /// Cheap check for drift between `blobs` and `entry_blobs` alone: plain
    /// reads, no `meta.json` and no write lock. See
    /// [`crate::BlobRefcountDrift`] for what it can and cannot see.
    pub fn blob_refcount_drift(&self) -> Result<crate::BlobRefcountDrift> {
        Ok(crate::blob_refcount_drift(&self.db())?)
    }

    /// Rebuild only the derived blob graph from committed entry metadata.
    /// Physical orphan reclamation deliberately happens after this transaction
    /// through [`Self::sweep_orphan_blobs`], never while SQL can roll back.
    pub fn reconcile_blob_index(&self) -> Result<BlobIndexDrift> {
        self.reconcile_blob_index_with(false)
            .map(|(drift, _)| drift)
    }

    /// [`Self::reconcile_blob_index`] that removes, in the same transaction,
    /// every committed entry whose metadata or blobs fail verification, and
    /// returns their keys. Such an entry can never be served: a lookup evicts
    /// it on sight. Kept, it makes the strict rebuild refuse the whole store.
    /// Blobs only those entries referenced lose their rows and are left to
    /// [`Self::sweep_orphan_blobs`].
    pub fn reconcile_blob_index_dropping_unverifiable(
        &self,
    ) -> Result<(BlobIndexDrift, Vec<String>)> {
        self.reconcile_blob_index_with(true)
    }

    fn reconcile_blob_index_with(
        &self,
        drop_unverifiable: bool,
    ) -> Result<(BlobIndexDrift, Vec<String>)> {
        self.refuse_write("reconcile the blob index")?;
        self.db().execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<(BlobIndexDrift, Vec<String>)> {
            let (expected, dropped) =
                self.authoritative_blob_index(&self.db(), drop_unverifiable)?;
            for key in &dropped {
                self.db()
                    .execute("DELETE FROM entries WHERE cache_key = ?1", params![key])?;
                let entry_dir = self.entry_dir(key);
                if let Err(error) = fs::remove_dir_all(&entry_dir)
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(error).with_context(|| {
                        format!("entry {key}: removing an entry that failed verification")
                    });
                }
            }
            let actual = self.indexed_blob_graph(&self.db())?;
            let drift = Self::compare_blob_indexes(&expected, &actual);
            if drift.total() == 0 {
                return Ok((drift, dropped));
            }

            self.db().execute("DELETE FROM entry_blobs", [])?;
            self.db().execute("DELETE FROM blobs", [])?;
            for ((cache_key, hash), refs) in &expected.entry_mappings {
                self.db().execute(
                    "INSERT INTO entry_blobs (cache_key, hash, refs) VALUES (?1, ?2, ?3)",
                    params![cache_key, hash, refs],
                )?;
            }
            for (hash, (size, refcount)) in &expected.blobs {
                self.db().execute(
                    "INSERT INTO blobs (hash, size, refcount) VALUES (?1, ?2, ?3)",
                    params![hash, size, refcount],
                )?;
            }
            Ok((drift, dropped))
        })();
        match result {
            Ok(outcome) => {
                self.db().execute_batch("COMMIT")?;
                Ok(outcome)
            }
            Err(error) => {
                let _ = self.db().execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    /// Rebuild the `entries` and `blobs` rows by scanning the store's per-entry
    /// `meta.json` files (kunobi-ninja/kache#415).
    ///
    /// The index is derived state: the blobs plus each entry's `meta.json` are
    /// the source of truth. So when the index is lost — quarantined after
    /// corruption, or deleted — the cache itself is still on disk and the rows
    /// can be reconstructed. Without this, recovery is needlessly lossy: a
    /// warm 100 GB cache silently becomes cold and every artifact is recompiled
    /// or re-downloaded even though the bytes never went anywhere.
    ///
    /// Only registers an entry when **every** file it claims resolves to a blob
    /// that is present and the right size. A partially-present entry is skipped
    /// rather than registered, because a registered entry pointing at a missing
    /// blob is a false hit — strictly worse than a miss.
    ///
    /// Idempotent, so it is safe to run on a populated index: entry rows are
    /// `INSERT OR IGNORE`d, and an entry already present contributes no blob
    /// refcounts. That matters because otherwise re-running would inflate every
    /// refcount and permanently leak blobs past their last referrer.
    ///
    /// Deliberately does **not** re-hash blob contents. This is local, already
    /// content-addressed data, not the untrusted remote payload
    /// `import_downloaded_entry` validates; hashing a whole store would make
    /// recovery cost hours. `doctor --verify --checksums` remains the surface
    /// for content verification.
    pub fn rebuild_index_from_store(&self) -> Result<RebuildStats> {
        self.refuse_write("rebuild the index")?;
        let store_dir = self.config.store_dir();
        let mut stats = RebuildStats::default();

        let dir = match fs::read_dir(&store_dir) {
            Ok(dir) => dir,
            // No store dir yet (fresh cache): nothing to rebuild, not an error.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(stats),
            Err(e) => {
                return Err(e).with_context(|| format!("scanning store {}", store_dir.display()));
            }
        };

        for entry in dir {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    tracing::debug!("skipping unreadable store dir entry: {e}");
                    continue;
                }
            };
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            // `blobs/` is the content-addressed store, a sibling of the entry
            // dirs rather than one of them.
            if name == "blobs" {
                continue;
            }
            // Entry dirs are named by cache key. Anything else under store/ is
            // not ours to interpret, and an unvalidated name would be a path
            // component we then join.
            let Some(key) = key_of_entry_dir(name) else {
                continue;
            };

            match self.rebuild_one_entry(key, &path) {
                Ok(Some(blobs)) => {
                    stats.entries_rebuilt += 1;
                    stats.blobs_registered += blobs;
                }
                Ok(None) => stats.entries_skipped += 1,
                Err(e) => {
                    tracing::debug!(
                        "skipping entry {} during index rebuild: {e:#}",
                        &name[..16.min(name.len())]
                    );
                    stats.entries_skipped += 1;
                }
            }
        }

        Ok(stats)
    }

    /// Register one entry dir's rows. Returns the number of blob references
    /// registered, or `None` when the entry is not fully present on disk.
    fn rebuild_one_entry(&self, cache_key: &str, entry_dir: &Path) -> Result<Option<usize>> {
        let meta_path = entry_dir.join("meta.json");
        if !meta_path.is_file() {
            return Ok(None);
        }
        let content = fs::read_to_string(&meta_path).context("reading entry meta.json")?;
        let meta: EntryMeta = serde_json::from_str(&content).context("parsing entry meta.json")?;

        // Validate the whole entry before writing anything, so a half-present
        // entry never lands as a row that would resolve to a missing blob.
        for file in &meta.files {
            if !kache_format::is_blob_hash(&file.hash)
                || !kache_format::is_safe_stored_artifact_name(&file.name)
            {
                return Ok(None);
            }
            let blob = self.blob_path(&file.hash);
            match fs::metadata(&blob) {
                Ok(m) if m.len() == file.size => {}
                // Present but the wrong length, or absent: either way this entry
                // cannot be served, so do not advertise it.
                _ => return Ok(None),
            }
        }

        let total_size: u64 = meta.files.iter().map(|f| f.size).sum();
        let content_hash = compute_content_hash(&meta.files);
        let crate_type_str = meta.crate_types.join(",");
        let num_features = meta.features.len() as i64;

        let db = self.db();
        let tx = db.unchecked_transaction()?;
        // Claim the entry row first. If it is already there, a concurrent or
        // earlier rebuild owns this entry's refcounts and we must not add more.
        let inserted = tx.execute(
            "INSERT OR IGNORE INTO entries (cache_key, crate_name, crate_type, profile, num_features, size, content_hash, compile_time_ms, key_schema, committed, compile_time_backfilled, rustc_version) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 1, 1, ?10)",
            params![
                cache_key,
                meta.crate_name,
                crate_type_str,
                meta.profile,
                num_features,
                total_size as i64,
                content_hash,
                meta.compile_time_ms as i64,
                meta.key_schema,
                meta.rustc_version
            ],
        )?;
        if inserted == 0 {
            tx.commit()?;
            return Ok(None);
        }
        // As in the batch import: a mapping without an entry row.
        release_entry_blob_refs(&tx, cache_key)?;

        // One reference per *file*, not per unique hash: `remove_entry` decrements
        // once per `meta.files` element, so an entry listing the same hash twice
        // must hold two references or removal would drop it below zero.
        for file in &meta.files {
            let added = tx.execute(
                "INSERT OR IGNORE INTO blobs (hash, size, refcount) VALUES (?1, ?2, 1)",
                params![file.hash, file.size as i64],
            )?;
            if added == 0 {
                tx.execute(
                    "UPDATE blobs SET refcount = refcount + 1 WHERE hash = ?1",
                    params![file.hash],
                )?;
            }
        }
        record_entry_blobs(&tx, cache_key, &meta.files)?;
        tx.commit()?;

        Ok(Some(meta.files.len()))
    }

    /// Look up cache keys for the given crate names (most recent per crate).
    pub fn keys_for_crates(&self, crate_names: &[String]) -> Result<Vec<CrateHistoryEntry>> {
        if crate_names.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders: Vec<&str> = crate_names.iter().map(|_| "?").collect();
        let sql = format!(
            "SELECT cache_key, crate_name, compile_time_ms, size FROM entries WHERE committed = 1 AND crate_name IN ({}) ORDER BY last_accessed DESC",
            placeholders.join(",")
        );
        let db = self.db();
        let mut stmt = db.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::ToSql> = crate_names
            .iter()
            .map(|n| n as &dyn rusqlite::ToSql)
            .collect();
        let rows = stmt.query_map(params.as_slice(), |row| {
            let key: String = row.get(0)?;
            let cn: String = row.get(1)?;
            let compile_time_ms: i64 = row.get(2)?;
            let size: i64 = row.get(3)?;
            Ok((key, cn, compile_time_ms, size))
        })?;
        let mut results = Vec::new();
        for row in rows {
            let (cache_key, crate_name, compile_time_ms, size) = row?;
            let entry_dir = self.entry_dir(&cache_key);
            results.push(CrateHistoryEntry {
                cache_key,
                crate_name,
                entry_dir,
                // Both columns default to 0 for rows written before their
                // migrations, so 0 has to mean "unknown" rather than "free to
                // fetch and worthless to have" (kunobi-ninja/kache#617).
                compile_time_ms: positive_or_none(compile_time_ms),
                size_bytes: positive_or_none(size),
            });
        }
        Ok(results)
    }

    /// Resolve the filesystem path for a content-addressed blob.
    /// Layout: store/blobs/{first 2 hex chars}/{full hash}
    pub fn blob_path(&self, hash: &str) -> PathBuf {
        blob_path_in_store_dir(&self.config.store_dir(), hash)
    }

    /// Return the content-addressed blob whose inode a read-only output still
    /// shares, if any.
    ///
    /// Older C/C++ restores could hardlink a build output to a read-only store
    /// blob. Passing that pathname to a compiler as root can truncate the blob
    /// and corrupt every cache entry that references it. This check is strictly
    /// read-only; callers fail closed instead of trying a racy path-based unlink.
    pub fn matching_readonly_blob_inode(
        store_dir: &Path,
        output: &Path,
    ) -> Result<Option<PathBuf>> {
        let Ok(initial) = fs::metadata(output) else {
            return Ok(None);
        };
        if !metadata_is_readonly_regular(&initial) {
            return Ok(None);
        }

        let hash = crate::file_hash::hash_file(output)
            .with_context(|| format!("hashing possible legacy output {}", output.display()))?;
        let blob = blob_path_in_store_dir(store_dir, &hash);
        if !blob.is_file() {
            return Ok(None);
        }

        // Recheck after hashing. A concurrent path swap can only make this
        // check fail closed; no pathname is ever mutated here.
        let Ok(current) = fs::metadata(output) else {
            return Ok(None);
        };
        if !metadata_is_readonly_regular(&current) {
            return Ok(None);
        }
        Ok(paths_share_inode(output, &blob).then_some(blob))
    }

    /// Directory containing all blobs.
    #[cfg(any(test, feature = "test-support"))]
    pub fn blobs_dir(&self) -> PathBuf {
        self.config.store_dir().join("blobs")
    }

    /// Directory holding in-progress put-phase staging files
    /// ([`Store::stage_blob_from_source`]). Lives under the store root but
    /// outside `blobs/`, so [`Self::sweep_orphan_blobs`] (which only considers
    /// hash-named files inside blob shards) never sees it; stale entries are
    /// reclaimed by [`Store::sweep_stale_staging`].
    fn staging_dir(&self) -> PathBuf {
        self.config.store_dir().join("staging")
    }

    /// Stage one put-phase artifact into a private snapshot under the store.
    ///
    /// The snapshot — not the live build output — is what gets hashed and
    /// published, which is what upholds the content-address invariant: a file
    /// that changes after this point cannot end up stored under another file's
    /// digest (review finding #3). Ingest order mirrors [`materialize_blob_with_durability`]:
    /// reflink first, then hardlink where the kind allows inode sharing, then a
    /// real copy. The returned path must be consumed by
    /// [`Self::publish_staged_blob`] or removed by [`discard_staged_blob`].
    ///
    /// Hardlink read-only semantics match `materialize_blob`: the guard is
    /// applied only after the fsync (Windows needs a writable handle to flush,
    /// #196), and a failed demotes to a full copy rather than publishing a
    /// writable shared inode.
    ///
    /// The staging path is chosen but NOT created ([`free_staging_path`]): the
    /// reflink and hardlink ingests can only write to a destination that does
    /// not exist yet, so pre-creating it would cost a full byte copy per
    /// artifact on every filesystem.
    ///
    /// **The snapshot's bytes are faithful; its mode is not.** Only the hardlink
    /// ingest shares the source's inode, and only `fs::copy` promises to carry
    /// the permission bits over. [`crate::link::try_reflink`] on Linux creates
    /// the destination with `File::create` before the FICLONE ioctl, so a
    /// reflinked snapshot of a 0o755 binary lands at the umask instead — which
    /// is how #822 silently reverted #648. Anything permission-shaped
    /// (`CachedFile::executable`) must be read from the source, never from
    /// here.
    fn stage_blob_from_source(
        &self,
        source: &Path,
        allow_hardlink: bool,
    ) -> Result<(PathBuf, StoreIngest)> {
        self.stage_blob_in(source, allow_hardlink, &self.staging_dir(), "stage-")
    }

    /// [`Self::stage_blob_from_source`] into the shard directory `hash`'s
    /// blob goes to, under a [`SHARD_STAGE_PREFIX`] name. `hash` is the
    /// output's digest read before the snapshot: when the snapshot hashes the
    /// same (the output did not change in between), publishing is a rename
    /// within one directory, which on Linux takes only that directory's lock.
    /// A rename from `staging/` into a shard takes the filesystem-wide rename
    /// mutex for its whole run, journal waits included, and on a busy shared
    /// volume every put queued behind every other cross-directory rename on
    /// it (puts sat in `do_renameat2` for up to 50 s on the build machine).
    /// The snapshot's own digest still decides the address, so an output
    /// that changed only costs that one cross-directory rename.
    fn stage_blob_beside(
        &self,
        source: &Path,
        allow_hardlink: bool,
        hash: &str,
    ) -> Result<(PathBuf, StoreIngest)> {
        let blob = self.blob_path(hash);
        let shard = blob.parent().context("blob path has no shard directory")?;
        self.stage_blob_in(source, allow_hardlink, shard, SHARD_STAGE_PREFIX)
    }

    fn stage_blob_in(
        &self,
        source: &Path,
        allow_hardlink: bool,
        dir: &Path,
        prefix: &str,
    ) -> Result<(PathBuf, StoreIngest)> {
        fs::create_dir_all(dir)
            .with_context(|| format!("creating staging directory {}", dir.display()))?;

        // Unique by construction (pid + process-wide nonce), so the path can
        // be left free for the zero-copy ingests below.
        let pid = std::process::id();
        let tmp = free_staging_path(|nonce| dir.join(format!("{prefix}{pid}-{nonce}.tmp")))
            .with_context(|| format!("reserving a staging name in {}", dir.display()))?;

        let stage = |tmp: &Path, allow_hardlink: bool| -> Result<(StoreIngest, bool)> {
            // Short-circuit: the real reflink is only attempted when no test
            // emulation claimed the staging slot, and never when the
            // force-hardlink seam (test-only) pretends CoW is unavailable so a
            // same-device `.rlib` must hardlink even on APFS/btrfs.
            let reflink_ok = should_try_store_reflink(force_store_hardlink())
                && (emulate_cow_reflink_ingest(source, tmp)?
                    || crate::link::try_reflink(source, tmp).is_ok());
            let ingest = if reflink_ok {
                StoreIngest::Reflink
            } else if allow_store_hardlink(
                allow_hardlink,
                fs::symlink_metadata(source).is_ok_and(|m| m.file_type().is_file()),
            ) {
                // Refused for symlink sources: hashing followed the link, but a
                // hardlink would link the symlink itself — a pointer into mutable
                // external state, never valid for a blob (same rule as
                // `materialize_blob`). That refusal records as `Ineligible`
                // below; only a real `link(2)` errno records as
                // CrossDevice/Permission/Other.
                match try_store_hard_link(source, tmp) {
                    Ok(()) => StoreIngest::Hardlink,
                    Err(io_err) => {
                        let reason = StoreCopyReason::from_io_kind(io_err.kind());
                        {
                            let io_reason = match reason {
                                StoreCopyReason::CrossDevice => {
                                    crate::link::HardlinkIoReason::CrossDevice
                                }
                                StoreCopyReason::Permission => {
                                    crate::link::HardlinkIoReason::Permission
                                }
                                StoreCopyReason::Other | StoreCopyReason::Ineligible => {
                                    crate::link::HardlinkIoReason::Other
                                }
                            };
                            // Staging links the build output into
                            // `<store>/staging`: EXDEV here means the build
                            // tree and the cache are on different mounts.
                            crate::link::warn_hardlink_fallback_once(
                                source,
                                dir,
                                io_reason,
                                &io_err,
                            );
                        }
                        fs::copy(source, tmp).with_context(|| {
                            format!("copying {} into store staging", source.display())
                        })?;
                        StoreIngest::Copy(reason)
                    }
                }
            } else {
                fs::copy(source, tmp)
                    .with_context(|| format!("copying {} into store staging", source.display()))?;
                StoreIngest::Copy(StoreCopyReason::Ineligible)
            };
            if self.durable_writes() {
                crate::atomic::fsync_file(tmp).context("flushing staged blob")?;
            }
            let mut ro_guard_failed = false;
            if matches!(ingest, StoreIngest::Hardlink) && set_blob_readonly_checked(tmp).is_err() {
                // The guard is a correctness requirement on a shared inode; a
                // failure demotes to a full copy rather than publishing a
                // writable shared blob (same recovery as `materialize_blob`).
                ro_guard_failed = true;
            }
            Ok((ingest, ro_guard_failed))
        };

        match stage(&tmp, allow_hardlink) {
            Ok((ingest, false)) => Ok((tmp, ingest)),
            Ok((_ingest, true)) => {
                // Hardlink succeeded but the read-only guard did not. The temp
                // shares the source inode and we may have flipped it read-only:
                // discard the temp (clearing the shared RO bit), restore the
                // source writable if the blob never got published under it, and
                // restage as an independent copy.
                Self::drop_tmp_restore_source(source, &tmp);
                self.stage_blob_in(source, false, dir, prefix).map_err(|_| {
                    anyhow::anyhow!("read-only guard failed on hardlinked staging temp")
                })
            }
            Err(first_err) => {
                unlink_blob(&tmp);
                Err(first_err)
            }
        }
    }

    /// Discard a hardlinked staging temp and undo any read-only bit it may have
    /// left on the shared source inode.
    fn drop_tmp_restore_source(source: &Path, tmp: &Path) {
        unlink_blob(tmp);
        // `restore_source_writable_if_unshared` already no-ops when the two
        // paths still share an inode; after the unlink they never do, so the
        // call is unconditional by construction.
        restore_source_writable_if_unshared(source, tmp);
    }

    /// Publish a staged snapshot onto its content-addressed path. Idempotent:
    /// when the blob already exists the staged file is discarded and `Ok(false)`
    /// is returned. The staged bytes are exactly what was hashed, so a rename
    /// onto `blob_path(hash)` can never contradict the recorded digest.
    ///
    /// `Ok(false)` also covers a publish that lost to a concurrent removal
    /// ([`PublishRename::Deferred`]): the blob is then absent, and the put's
    /// locked phase re-materializes it before committing a reference.
    fn publish_staged_blob(
        &self,
        staged: &Path,
        ingest: StoreIngest,
        hash: &str,
        size_bytes: u64,
    ) -> Result<bool> {
        self.publish_staged_blob_before_lock(staged, ingest, hash, size_bytes, || {})
    }

    fn publish_staged_blob_before_lock(
        &self,
        staged: &Path,
        ingest: StoreIngest,
        hash: &str,
        size_bytes: u64,
        before_write_lock: impl FnOnce(),
    ) -> Result<bool> {
        let blob = self.blob_path(hash);
        if blob.is_file() {
            Self::discard_staged_blob(staged);
            return Ok(false);
        }
        before_write_lock();
        let outcome = self.publish_staged_blob_with(
            staged,
            &blob,
            || publish_without_replacing(staged, &blob),
            is_transient_publish_error,
        )?;
        if outcome != PublishRename::Published {
            return Ok(false);
        }
        if self.durable_writes() {
            let _ = crate::atomic::fsync_dir(blob.parent().unwrap());
        }
        match ingest {
            StoreIngest::Reflink => crate::opcounts::record_store_reflinked(size_bytes),
            StoreIngest::Hardlink => crate::opcounts::record_store_hardlinked(size_bytes),
            StoreIngest::Copy(reason) => {
                crate::opcounts::record_store_copied(size_bytes);
                record_store_copy_reason(reason, size_bytes);
            }
        }
        Ok(true)
    }

    /// The rename half of [`Self::publish_staged_blob`], with the rename and
    /// its transient classifier passed in so a test can stage the Windows
    /// failures. The staged file is gone afterwards unless it became the blob.
    ///
    /// Upstream holds SQLite's writer lock from the existence check through
    /// the rename, so that a plain rename cannot replace a blob another entry
    /// published (and flushed) meanwhile. This fork publishes outside the
    /// index lock (a wrapper's put must not wait for a daemon's batch), so
    /// production's rename never replaces a file instead:
    /// [`publish_without_replacing`].
    fn publish_staged_blob_with(
        &self,
        staged: &Path,
        blob: &Path,
        rename: impl FnMut() -> std::io::Result<()>,
        is_transient: impl Fn(&std::io::Error) -> bool,
    ) -> Result<PublishRename> {
        if blob.is_file() {
            Self::discard_staged_blob(staged);
            return Ok(PublishRename::LostRace);
        }
        fs::create_dir_all(blob.parent().unwrap()).context("creating blob shard directory")?;
        // Windows flushers clear a published blob's read-only bit for a
        // moment to open a write handle, serialized under the writer lock
        // (`open_pending_blob`). Upstream finishes publication under that
        // lock too; this fork publishes outside it, so on Windows the blob
        // goes out read-only already and no publisher flips the bit after the
        // rename, inside a flusher's window. Elsewhere, or if the bit cannot
        // be set here, the published blob is made read-only as before.
        #[cfg(windows)]
        let published_readonly = set_blob_readonly_checked(staged).is_ok();
        #[cfg(not(windows))]
        let published_readonly = false;
        let outcome = publish_rename(rename, || publish_dest_state(blob), is_transient);
        if !matches!(outcome, Ok(PublishRename::Published)) {
            tracing::debug!("{} not published by this put: {outcome:?}", blob.display());
            Self::discard_staged_blob(staged);
        }
        let outcome = outcome?;
        if outcome == PublishRename::Published && !published_readonly {
            set_blob_readonly(blob);
        }
        Ok(outcome)
    }

    /// Unlink the file at `hash`'s address when it is not `size` bytes long:
    /// the bytes whose digest is `hash` are `size` long, so that file does not
    /// hold them, and a put that found it in place would otherwise discard
    /// its own snapshot as a lost race and leave the file to be restored.
    fn discard_foreign_blob(&self, hash: &str, size: u64) {
        let blob = self.blob_path(hash);
        let Ok(meta) = fs::metadata(&blob) else {
            return;
        };
        if meta.is_file() && meta.len() != size {
            tracing::warn!(
                "blob {} is {} bytes, not the {size} its bytes take; replacing it",
                hash.get(..16).unwrap_or(hash),
                meta.len()
            );
            unlink_blob(&blob);
        }
    }

    /// Discard a staging snapshot (best effort; the staging sweep reclaims any
    /// file this fails on).
    fn discard_staged_blob(staged: &Path) {
        unlink_blob(staged);
    }

    /// Phase-2 race recovery: if a concurrent remove unlinked this blob after
    /// phase 1, re-materialize it from the live source — but only under its
    /// recorded digest. The re-ingest reads the source, which may have been
    /// mutated since phase 1's snapshot; storing those bytes under the old
    /// address would poison the store, so a mismatch bails (rolling back the
    /// transaction) instead.
    fn rematerialize_and_verify(
        &self,
        source: &Path,
        hash: &str,
        size: u64,
        store_name: &str,
        allow_hardlink: bool,
    ) -> Result<()> {
        self.rematerialize_and_verify_via(
            source,
            hash,
            size,
            store_name,
            allow_hardlink,
            materialize_blob_with_durability,
        )
    }

    fn rematerialize_and_verify_via(
        &self,
        source: &Path,
        hash: &str,
        size: u64,
        store_name: &str,
        allow_hardlink: bool,
        materialize: impl FnOnce(&Path, &Path, u64, bool, bool) -> Result<bool>,
    ) -> Result<()> {
        let blob_path = self.blob_path(hash);
        if materialize(
            source,
            &blob_path,
            size,
            allow_hardlink,
            self.durable_writes(),
        )? {
            let actual = crate::file_hash::hash_file(&blob_path)?;
            if actual != hash {
                anyhow::bail!(
                    "re-materialized blob for {} hashes to {} but entry records {}; \
                     refusing to commit",
                    store_name,
                    actual,
                    hash
                );
            }
        }
        Ok(())
    }

    /// Remove what an entry removal left in the trash: a crash between taking
    /// a name and removing it, or a delete Windows refused. An eviction also
    /// does this when it starts, but a sweep that evicts nothing never gets
    /// there, and the store's size does not count these files. Returns how
    /// many items went.
    pub fn sweep_evicted_trash(&self) -> usize {
        if self.read_only {
            return 0;
        }
        EvictedTrash::new(&self.config.store_dir()).empty_leftovers()
    }

    /// Reclaim crash-orphaned staging files older than `min_age`, in `staging/`
    /// and the snapshots staged beside their blob in the shards. A put killed
    /// between staging and publish leaves its snapshot here; unlike an orphaned
    /// blob it has no DB row to consult, so age is the only liveness signal —
    /// see [`STAGING_SWEEP_GRACE`] for why every caller wants the same one.
    pub fn sweep_stale_staging(&self, min_age: Duration) -> OrphanSweepStats {
        if self.read_only {
            return OrphanSweepStats::default();
        }
        let mut stats = OrphanSweepStats::default();
        let now = std::time::SystemTime::now();
        Self::sweep_stale_staging_in(&self.staging_dir(), |_| true, min_age, now, &mut stats);
        // Snapshots staged beside their blob ([`Store::stage_blob_beside`]).
        if let Ok(shards) = fs::read_dir(self.config.store_dir().join("blobs")) {
            for shard in shards.flatten() {
                Self::sweep_stale_staging_in(
                    &shard.path(),
                    |name| name.starts_with(SHARD_STAGE_PREFIX) && name.ends_with(".tmp"),
                    min_age,
                    now,
                    &mut stats,
                );
            }
        }
        stats
    }

    /// Reclaim the files in `dir` whose name `wanted` accepts and that are
    /// older than `min_age`.
    fn sweep_stale_staging_in(
        dir: &Path,
        wanted: impl Fn(&str) -> bool,
        min_age: Duration,
        now: std::time::SystemTime,
        stats: &mut OrphanSweepStats,
    ) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if !entry.file_name().to_str().is_some_and(&wanted) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let age_ok = meta
                .modified()
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|age| age >= min_age);
            if !age_ok {
                continue;
            }
            stats.scanned += 1;
            let size = meta.len();
            // Staging temps may be hardlinked (and therefore read-only); clear
            // that before unlinking. Counted only when the file is really gone,
            // so Windows sharing violations don't over-claim reclaimed bytes.
            let removed = (|| -> std::io::Result<()> {
                // A leftover that shares its inode (a hardlink ingest of an
                // output that is itself a restored blob) keeps its mode:
                // clearing it would make every name on the inode writable,
                // the blob included. Unix unlinks without it.
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if meta.nlink() > 1 {
                        return fs::remove_file(entry.path());
                    }
                }
                let mut perms = meta.permissions();
                perms.set_readonly(false);
                // Another account's temp in a shared store cannot be
                // chmod'ed; Unix unlinks it anyway (the directory decides).
                let chmod = fs::set_permissions(entry.path(), perms);
                if cfg!(windows) {
                    chmod?;
                }
                fs::remove_file(entry.path())
            })()
            .is_ok();
            if removed {
                stats.removed += 1;
                stats.bytes_reclaimed += size;
            }
        }
    }

    /// Unlink key lock files nobody needs: no entry row for the key, unused
    /// for `min_age`, and not held. At most `cap` per call; the rest wait for
    /// the next sweep. The caller holds `gc.lock`, so one sweeper runs at a
    /// time.
    ///
    /// Each file is unlinked while this process holds its OS lock, and its
    /// age is read from the locked handle, so a claim that slipped in before
    /// the lock is seen. A contender that opened the file before the unlink
    /// finds the path changed once it gets the lock and reopens
    /// ([`StoreLock::acquire_current`]).
    pub fn sweep_stale_key_locks(
        &self,
        min_age: Duration,
        cap: usize,
    ) -> Result<KeyLockSweepStats> {
        self.sweep_stale_key_locks_at(min_age, cap, std::time::SystemTime::now())
    }

    fn sweep_stale_key_locks_at(
        &self,
        min_age: Duration,
        cap: usize,
        now: std::time::SystemTime,
    ) -> Result<KeyLockSweepStats> {
        self.refuse_write("sweep key locks")?;
        let mut stats = KeyLockSweepStats::default();
        let Ok(names) = fs::read_dir(self.config.store_dir()) else {
            return Ok(stats);
        };
        let live: std::collections::HashSet<String> = self
            .db()
            .prepare("SELECT cache_key FROM entries")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for name in names.flatten() {
            let name = name.file_name();
            let Some(key) = name.to_str().and_then(key_of_lock_name) else {
                continue;
            };
            stats.seen += 1;
            // Past the cap the walk only counts, which costs no stat.
            if stats.removed >= cap || live.contains(key) {
                continue;
            }
            if remove_stale_lock_file(&self.config.store_dir().join(&name), min_age, now, || {}) {
                stats.removed += 1;
            }
        }
        Ok(stats)
    }

    /// The per-key structures nothing else bounds: stale key lock files,
    /// unused input predictions and old file hash rows. The caller holds `gc.lock`. A pass that fails
    /// is logged and counts as zero; the next sweep tries again.
    /// `prediction_retention_days` is how long an unused input prediction
    /// stays (`[cache] input_prediction_retention_days`).
    pub fn sweep_housekeeping(&self, prediction_retention_days: u64) -> HousekeepingStats {
        if self.read_only {
            return HousekeepingStats::default();
        }
        let locks = self
            .sweep_stale_key_locks(KEY_LOCK_SWEEP_GRACE, KEY_LOCK_SWEEP_CAP)
            .unwrap_or_else(|error| {
                tracing::warn!("gc: key lock sweep failed: {error:#}");
                KeyLockSweepStats::default()
            });
        let predictions = self
            .file_hash_cache()
            .prune_input_predictions_within(
                crate::file_hash::unix_now(),
                i64::try_from(prediction_retention_days.max(1))
                    .unwrap_or(i64::MAX / 86_400)
                    .saturating_mul(86_400),
                crate::file_hash::PREDICTION_PRUNE_BUDGET,
            )
            .unwrap_or_else(|error| {
                tracing::warn!("gc: input prediction pruning failed: {error}");
                crate::file_hash::PredictionPrune::default()
            });
        if predictions.cut_short {
            tracing::info!(
                rows = predictions.rows,
                batches = predictions.batches,
                longest_batch_ms = predictions.longest_batch.as_millis() as u64,
                "gc: input prediction prune cut short; it goes on at the next sweep"
            );
        }
        let predictions_pruned = predictions.rows;
        if self.config.compress_predictions {
            self.compress_input_predictions();
        }
        let file_hashes_pruned =
            self.file_hash_cache()
                .prune_file_hashes()
                .unwrap_or_else(|error| {
                    tracing::warn!("gc: file hash pruning failed: {error}");
                    0
                });
        // Rows of worktrees and target directories deleted since: nearly all
        // of the table where agents make a worktree per task.
        let gone = self
            .file_hash_cache()
            .prune_file_hashes_under_gone_dirs(crate::file_hash::GONE_DIR_PRUNE_BUDGET)
            .unwrap_or_else(|error| {
                tracing::warn!("gc: pruning file hashes of gone directories failed: {error}");
                crate::file_hash::GoneDirPrune::default()
            });
        if gone.rows > 0 || gone.cut_short {
            tracing::info!(
                rows = gone.rows,
                dirs = gone.dirs,
                batches = gone.batches,
                longest_batch_ms = gone.longest_batch.as_millis() as u64,
                cut_short = gone.cut_short,
                "gc: pruned file hashes of gone directories"
            );
        }
        // After the prune, so the one-time copy is as small as it gets.
        match self.file_hash_cache().rebuild_file_hashes_without_rowid() {
            Ok(true) => tracing::info!("gc: rebuilt file_hashes without rowid"),
            Ok(false) => {}
            Err(error) => tracing::warn!("gc: file hash table rebuild failed: {error}"),
        }
        HousekeepingStats {
            key_locks_removed: locks.removed,
            key_locks_remaining: locks.remaining(),
            predictions_pruned,
            file_hashes_pruned,
            file_hashes_gone_pruned: gone.rows,
            file_hashes_gone_cut_short: gone.cut_short,
            ..HousekeepingStats::default()
        }
    }

    /// Rewrite plain input prediction rows as zstd frames for at most
    /// [`crate::file_hash::PREDICTION_CONVERSION_BUDGET`], after the prune so
    /// that rows about to go are not rewritten first.
    fn compress_input_predictions(&self) {
        match self
            .file_hash_cache()
            .compress_input_predictions_within(crate::file_hash::PREDICTION_CONVERSION_BUDGET)
        {
            Ok(done) if done.rows > 0 || done.cut_short => tracing::info!(
                rows = done.rows,
                kept_plain = done.kept_plain,
                batches = done.batches,
                longest_batch_ms = done.longest_batch.as_millis() as u64,
                cut_short = done.cut_short,
                "gc: compressed input prediction rows"
            ),
            Ok(_) => {}
            Err(error) => tracing::warn!("gc: input prediction compression failed: {error}"),
        }
    }

    /// Cache dir this store was opened with (`blobs/`, `index.db`, `store/`).
    pub fn cache_dir(&self) -> &std::path::Path {
        &self.config.cache_dir
    }

    /// Get the directory for a cache entry.
    /// Whether puts flush on the build path. Off under deferred durability,
    /// where [`Store::flush_durability`] flushes later.
    fn durable_writes(&self) -> bool {
        !self.config.deferred_durability
    }

    /// Strict success requires a verified flush of the current publication,
    /// including shared blobs. A peer may already have completed that flush.
    fn finish_strict_durability(&self, cache_key: &str) -> Result<()> {
        if self.durable_writes() {
            self.flush_entry_durability(cache_key)?;
            let durable: bool = self.db().query_row(
                "SELECT EXISTS(SELECT 1 FROM entries
                 WHERE cache_key = ?1 AND committed = 1 AND durable = 1)",
                params![cache_key],
                |row| row.get(0),
            )?;
            anyhow::ensure!(
                durable,
                "entry remains pending after strict durability flush"
            );
        }
        Ok(())
    }

    /// Whether an entry's blobs and metadata have reached disk. A row that is
    /// gone (a concurrent lookup evicted the entry after this one found it) or
    /// an index error reads as pending, so the lookup verifies the bytes: read
    /// as durable, only the size check stood between a bad blob and a hit.
    fn entry_is_durable(&self, cache_key: &str) -> bool {
        #[cfg(test)]
        if let Some(hook) = DURABLE_READ_HOOK.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
        self.db()
            .query_row(
                "SELECT durable FROM entries WHERE cache_key = ?1",
                params![cache_key],
                |row| row.get::<_, bool>(0),
            )
            .unwrap_or(false)
    }

    /// Entries stored without an fsync that no flush has reached yet.
    pub fn pending_durability(&self) -> Result<u64> {
        Ok(self.db().query_row(
            "SELECT count(*) FROM entries WHERE committed = 1 AND durable = 0",
            [],
            |row| row.get::<_, i64>(0),
        )? as u64)
    }

    /// Leave routine checkpoints to an explicit [`Self::checkpoint_wal`] on
    /// this connection too, as [`defer_wal_checkpoints`] does for every
    /// connection a process opens afterwards: its commits checkpoint only
    /// once the log reaches [`DEFERRED_AUTOCHECKPOINT_PAGES`].
    pub fn defer_wal_checkpoints_here(&self) -> Result<()> {
        self.db()
            .pragma_update(None, "wal_autocheckpoint", DEFERRED_AUTOCHECKPOINT_PAGES)?;
        Ok(())
    }

    /// The log size, in pages, at which this connection's own commits
    /// checkpoint the WAL (`PRAGMA wal_autocheckpoint`).
    pub fn wal_autocheckpoint_pages(&self) -> Result<i64> {
        Ok(self
            .db()
            .query_row("PRAGMA wal_autocheckpoint", [], |row| row.get(0))?)
    }

    /// Copy the WAL's committed pages into the index without waiting for
    /// readers or writers (a passive checkpoint), so the log stays short while
    /// compiler wrappers defer theirs ([`defer_wal_checkpoints`]). Returns the
    /// log's frames and how many of them are now in the index.
    pub fn checkpoint_wal(&self) -> Result<(i64, i64)> {
        self.refuse_write("checkpoint the index")?;
        Ok(self
            .db()
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                Ok((row.get(1)?, row.get(2)?))
            })?)
    }

    /// Flush up to `limit` entries stored without an fsync: every blob and
    /// its shard directory, then the entry's `meta.json` and directory, and
    /// mark them durable. Changed or unverifiable entries stay pending; a
    /// damaged one ([`Self::pending_entry_is_damaged`]) is evicted, as a
    /// lookup evicts it. Returns how many entries were flushed.
    ///
    /// The oldest pending entries are taken first, so a damaged entry left
    /// pending was taken by every flush after it: once `limit` of them sat at
    /// the head (a power loss's half-written entries, 2026-12-05), no entry
    /// stored after them was flushed again, and every hit of one verified
    /// its bytes. Evicted, a damaged blob also stops being adopted: a put
    /// takes a blob of its output's size as its own, and an all-zero blob a
    /// power loss left at full size (2026-12-04) kept the size, while
    /// pending entries that no lookup would reach again kept its reference.
    pub fn flush_durability(&self, limit: usize) -> Result<usize> {
        self.refuse_write("flush durability")?;
        let keys: Vec<String> = {
            let db = self.db();
            let mut stmt = db.prepare_cached(
                "SELECT cache_key FROM entries WHERE committed = 1 AND durable = 0
                 ORDER BY created_at LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit as i64], |row| row.get::<_, String>(0))?;
            rows.collect::<Result<_, _>>()?
        };
        let mut flushed = 0;
        for key in keys {
            if self.flush_entry_durability(&key)? {
                flushed += 1;
            } else if self.pending_entry_is_damaged(&key) {
                tracing::warn!(
                    "cache entry {} cannot be flushed: its metadata or a blob is damaged, evicting",
                    key.get(..16).unwrap_or(&key)
                );
                let _ = self.remove_entry(&key);
            }
        }
        Ok(flushed)
    }

    /// Whether a pending entry that did not flush never will: its
    /// `meta.json` does not parse or describes other files than its row, or
    /// a blob is of another size or holds other bytes than its name's. A
    /// lookup evicts such an entry too. Anything that may pass is not damage
    /// and the entry stays pending for a later flush: a file that cannot be
    /// read now, a row or metadata changing meanwhile, a blob that is gone
    /// (a put replacing a damaged blob unlinks it before it publishes the
    /// new one).
    fn pending_entry_is_damaged(&self, cache_key: &str) -> bool {
        let pending_hash = || -> Option<String> {
            self.db()
                .query_row(
                    "SELECT content_hash FROM entries
                     WHERE cache_key = ?1 AND committed = 1 AND durable = 0",
                    params![cache_key],
                    |row| row.get(0),
                )
                .optional()
                .ok()
                .flatten()
        };
        let Some(content_hash) = pending_hash() else {
            return false;
        };
        let Ok(meta_bytes) = fs::read(self.entry_dir(cache_key).join("meta.json")) else {
            return false;
        };
        // A put of the same key may commit a new row and metadata between
        // the two reads: only a row that stayed as it was is judged.
        let still_pending = || pending_hash().as_deref() == Some(content_hash.as_str());
        let Ok(meta) = serde_json::from_slice::<EntryMeta>(&meta_bytes) else {
            return still_pending();
        };
        if meta.cache_key != cache_key || compute_content_hash(&meta.files) != content_hash {
            return still_pending();
        }
        for cached in &meta.files {
            if !kache_format::is_blob_hash(&cached.hash) {
                return still_pending();
            }
            let blob = self.blob_path(&cached.hash);
            let damaged = match fs::metadata(&blob) {
                Err(_) => false,
                Ok(blob_meta) if !blob_meta.is_file() || blob_meta.len() != cached.size => true,
                Ok(_) => crate::file_hash::hash_file(&blob).is_ok_and(|hash| hash != cached.hash),
            };
            if damaged {
                return still_pending();
            }
        }
        false
    }

    /// Verify and flush one pending entry before marking it durable. Changed,
    /// unreadable or corrupt entries remain pending for a retry or lookup eviction.
    pub fn flush_entry_durability(&self, cache_key: &str) -> Result<bool> {
        self.flush_entry_durability_with(cache_key, sync_durability_file, || {})
    }

    fn flush_entry_durability_with(
        &self,
        cache_key: &str,
        mut sync_file: impl FnMut(&fs::File) -> std::io::Result<()>,
        before_promotion: impl FnOnce(),
    ) -> Result<bool> {
        self.refuse_write("flush entry durability")?;
        let pending_hash: Option<String> = self
            .db()
            .query_row(
                "SELECT content_hash FROM entries
                 WHERE cache_key = ?1 AND committed = 1 AND durable = 0",
                params![cache_key],
                |row| row.get(0),
            )
            .optional()?;
        let Some(content_hash) = pending_hash else {
            return Ok(false);
        };
        let entry_dir = self.entry_dir(cache_key);
        let meta_path = entry_dir.join("meta.json");
        let Ok(meta_bytes) = fs::read(&meta_path) else {
            return Ok(false);
        };
        let Ok(meta) = serde_json::from_slice::<EntryMeta>(&meta_bytes) else {
            return Ok(false);
        };
        if meta.cache_key != cache_key || compute_content_hash(&meta.files) != content_hash {
            return Ok(false);
        }
        let mut unique_files = std::collections::HashMap::new();
        for cached in &meta.files {
            if !kache_format::is_blob_hash(&cached.hash) {
                return Ok(false);
            }
            if let Some(previous) = unique_files.insert(cached.hash.as_str(), cached)
                && previous.size != cached.size
            {
                return Ok(false);
            }
        }

        // Every blob is verified and flushed before the writer lock: a flush
        // waits for the filesystem's journal, and a large entry flushing
        // under the lock held every build's index write for as long as its
        // fsyncs took (39 s after a 100 GB sweep on a busy disk). The common
        // case keeps each verified handle open, so the identity check under
        // the lock proves the flushed file is still the published one. A
        // large entry cannot keep that many descriptors open: it keeps each
        // blob's fingerprint from before its bytes were read instead. Under
        // the lock, a blob whose fingerprint moved, or that could not be
        // verified here, is verified there, as every blob of such an entry
        // was before.
        let sequential = meta.files.len() > DURABILITY_MAX_VERIFIED_HANDLES;
        let mut verified = Vec::new();
        let mut fingerprinted = Vec::new();
        // After one blob fails its check here (a busy index on Windows, a
        // damaged blob), the rest wait for the lock rather than each one
        // trying again.
        let mut checking = true;
        for cached in unique_files.values() {
            if sequential {
                let blob = self.blob_path(&cached.hash);
                let fingerprint = if checking {
                    // Compared again under the lock, so a write while the
                    // bytes are read or flushed moves it.
                    let before = BlobFingerprint::of_path(&blob).ok();
                    let flushed = self.verify_pending_blob(cache_key, cached, &mut sync_file, None);
                    checking = flushed.is_some();
                    // It stands for the file verified only when it names that
                    // file: a path that named another inode meanwhile and the
                    // first one again by the lock (on Windows, where no change
                    // time tells) is verified under the lock.
                    before.filter(|before| {
                        flushed.as_ref().is_some_and(|(_, file)| {
                            kache_fs::handle_identity(file).ok() == Some(before.identity)
                        })
                    })
                } else {
                    None
                };
                fingerprinted.push((cached, blob, fingerprint));
            } else {
                let Some(flushed) =
                    self.verify_pending_blob(cache_key, cached, &mut sync_file, None)
                else {
                    return Ok(false);
                };
                verified.push(flushed);
            }
        }
        // The metadata and its directory are flushed before the writer lock
        // too. Each fsync waits for the filesystem's journal, which a busy
        // disk takes seconds to commit, and every build's index write waited
        // behind them: these two were most of the daemon's write-lock time
        // in a build with fsyncs slowed to 150 ms. The handle stays open, so
        // the identity check under the lock proves the file flushed is still
        // the one published (meta.json is only ever replaced, never written
        // in place).
        let mut metadata_file = match open_published_file(&meta_path) {
            Ok(file) => file,
            Err(_) => return Ok(false),
        };
        let mut current_meta = Vec::new();
        std::io::Read::read_to_end(&mut metadata_file, &mut current_meta)?;
        if current_meta != meta_bytes {
            return Ok(false);
        }
        sync_file(&metadata_file).context("flushing entry metadata")?;
        crate::atomic::fsync_dir(&entry_dir).context("flushing entry directory")?;
        before_promotion();
        let db = self.db();
        let tx =
            rusqlite::Transaction::new_unchecked(&db, rusqlite::TransactionBehavior::Immediate)?;
        let current_hash: Option<String> = tx
            .query_row(
                "SELECT content_hash FROM entries
                 WHERE cache_key = ?1 AND committed = 1 AND durable = 0",
                params![cache_key],
                |row| row.get(0),
            )
            .optional()?;
        if current_hash.as_deref() != Some(content_hash.as_str()) {
            return Ok(false);
        }
        for (blob, file) in &verified {
            if kache_fs::file_identity(blob).ok() != Some(kache_fs::handle_identity(file)?) {
                return Ok(false);
            }
        }
        for (cached, blob, fingerprint) in &fingerprinted {
            if let Some(fingerprint) = fingerprint
                && BlobFingerprint::of_path(blob).ok().as_ref() == Some(fingerprint)
            {
                continue;
            }
            // The blob may have been replaced or rewritten since its flush, or
            // its check before the lock failed: verify and flush it under the
            // lock, as the path names it now.
            let Some((blob, file)) =
                self.verify_pending_blob(cache_key, cached, &mut sync_file, Some(&tx))
            else {
                return Ok(false);
            };
            if kache_fs::file_identity(&blob).ok() != Some(kache_fs::handle_identity(&file)?) {
                return Ok(false);
            }
        }
        if kache_fs::file_identity(&meta_path).ok()
            != Some(kache_fs::handle_identity(&metadata_file)?)
        {
            return Ok(false);
        }
        let promoted = tx.execute(
            "UPDATE entries SET durable = 1 WHERE cache_key = ?1",
            params![cache_key],
        )?;
        tx.commit()?;
        Ok(promoted == 1)
    }

    /// A crash can preserve size and timestamps while damaging bytes. Bypass
    /// the hash memo and sync the same open file whose content was verified.
    fn verify_pending_blob(
        &self,
        cache_key: &str,
        cached: &CachedFile,
        sync_file: &mut impl FnMut(&fs::File) -> std::io::Result<()>,
        writer_guard: Option<&rusqlite::Transaction<'_>>,
    ) -> Option<(PathBuf, fs::File)> {
        let blob = self.blob_path(&cached.hash);
        let checked = (|| -> Result<fs::File> {
            let file = verify_durability_file(&blob, cached, sync_file, |path| {
                self.open_pending_blob(path, writer_guard)
            })?;
            crate::atomic::fsync_dir(blob.parent().expect("blob path has a parent"))?;
            Ok(file)
        })();
        match checked {
            Ok(file) => Some((blob, file)),
            Err(error) => {
                tracing::debug!(
                    "cache entry {} blob {} remains pending: {error:#}",
                    cache_key.get(..16).unwrap_or(cache_key),
                    cached.name
                );
                None
            }
        }
    }

    fn open_pending_blob(
        &self,
        path: &Path,
        writer_guard: Option<&rusqlite::Transaction<'_>>,
    ) -> Result<fs::File> {
        // Windows needs a writable handle for FlushFileBuffers. Serialize
        // only the read-only-bit/open/restore window with other flushers and
        // publishers; hashing and fsync still run after this guard drops.
        // A large entry's blob verified again under the lock already holds
        // the writer transaction.
        #[cfg(windows)]
        let db = self.db();
        #[cfg(windows)]
        let _writer = if writer_guard.is_none() {
            Some(rusqlite::Transaction::new_unchecked(
                &db,
                rusqlite::TransactionBehavior::Immediate,
            )?)
        } else {
            None
        };
        #[cfg(not(windows))]
        let _ = writer_guard;
        Ok(open_published_file(path)?)
    }

    pub fn entry_dir(&self, cache_key: &str) -> PathBuf {
        entry_path_in_store_dir(&self.config.store_dir(), cache_key)
    }

    /// Calculate the total size of the store.
    pub fn total_size(&self) -> Result<u64> {
        let size: i64 =
            self.db()
                .query_row("SELECT COALESCE(SUM(size), 0) FROM entries", [], |row| {
                    row.get(0)
                })?;
        Ok(size as u64)
    }

    /// Registered blob content bytes: `SUM(blobs.size)`, each deduplicated
    /// blob counted once. This — not [`Self::total_size`]'s logical
    /// per-entry sum — is what `max_size` bounds and what size pressure is
    /// measured against: the two diverge by exactly the dedup savings, which
    /// is largest in the cross-clone/worktree stores kache is aimed at
    /// (kunobi-ninja/kache#608). Not literally every byte under the cache
    /// dir: SQLite, meta.json files, and any blob whose best-effort unlink
    /// was deferred sit outside this sum.
    pub fn physical_size(&self) -> Result<u64> {
        let size: i64 =
            self.db()
                .query_row("SELECT COALESCE(SUM(size), 0) FROM blobs", [], |row| {
                    row.get(0)
                })?;
        Ok(size as u64)
    }

    /// Every indexed blob of at least `min_size` bytes, as `(hash, size)`.
    /// One query, where listing the blob directories would stat every file.
    pub fn blobs_at_least(&self, min_size: u64) -> Result<Vec<(String, u64)>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT hash, size FROM blobs WHERE size >= ?1")?;
        let rows = stmt.query_map([i64::try_from(min_size).unwrap_or(i64::MAX)], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut blobs = Vec::new();
        for row in rows {
            let (hash, size) = row?;
            blobs.push((hash, u64::try_from(size).unwrap_or(0)));
        }
        Ok(blobs)
    }

    /// Get the number of entries in the store.
    pub fn entry_count(&self) -> Result<usize> {
        let count: i64 = self
            .db()
            .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))?;
        Ok(count as usize)
    }

    /// Whether the store holds more than `limit` entries. Reads at most
    /// `limit + 1` rows, where [`Self::entry_count`] reads them all.
    pub fn entries_exceed(&self, limit: u64) -> Result<bool> {
        let scan = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
        let count: i64 = self.db().query_row(
            "SELECT COUNT(*) FROM (SELECT 1 FROM entries LIMIT ?1)",
            [scan],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(count).unwrap_or(0) > limit)
    }

    /// Record which unit a freshly stored entry came from, by Cargo's
    /// `-C metadata` hash. Every cache key folds that hash in, so a store
    /// with no row for (crate name, unit) holds no key the unit can produce;
    /// the crate-presence probe behind deferred discovery reads it.
    ///
    /// `registry_package` is `<name>@<version>` when the unit was compiled
    /// from a registry package, for [`Self::eviction_candidates_ranking_outdated`].
    /// An empty unit or no package leaves that column as it is.
    pub fn record_entry_unit(
        &self,
        cache_key: &str,
        unit: &str,
        registry_package: Option<&str>,
    ) -> Result<()> {
        self.refuse_write("record a unit")?;
        match registry_package {
            None if unit.is_empty() => {}
            // Without a package the statement names no generation-17 column.
            None => {
                self.db().execute(
                    "UPDATE entries SET unit_id = ?2 WHERE cache_key = ?1",
                    params![cache_key, unit],
                )?;
            }
            Some(package) => {
                self.db().execute(
                    "UPDATE entries
                        SET unit_id = CASE WHEN ?2 = '' THEN unit_id ELSE ?2 END,
                            registry_package = ?3
                      WHERE cache_key = ?1",
                    params![cache_key, unit, package],
                )?;
            }
        }
        Ok(())
    }

    /// Every `<name>@<version>` the `Cargo.lock` of a tracked checkout lists:
    /// the registry packages a build here can still ask for. Unknown
    /// ([`LiveRegistryPackages::off`]) when no checkout is tracked, or one
    /// whose workspace still has its `Cargo.toml` has no lockfile that reads, or a
    /// workspace cannot be looked at; nothing is then outdated. Reads no
    /// lockfile twice: ~30 checkouts of one repository share a few contents.
    pub fn live_registry_packages(&self) -> LiveRegistryPackages {
        let started = std::time::Instant::now();
        let off = |reason: String| LiveRegistryPackages {
            packages: None,
            lockfiles: 0,
            elapsed: started.elapsed(),
            off: Some(reason),
            entries_with_package: 0,
        };
        let roots = match self.tracked_target_roots(0) {
            Ok(roots) => roots,
            Err(error) => return off(format!("tracked targets unreadable: {error:#}")),
        };
        let mut live = std::collections::HashSet::new();
        let mut lockfiles = std::collections::HashSet::new();
        let mut contents = std::collections::HashSet::new();
        for root in &roots {
            match fs::metadata(&root.workspace_root) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return off(format!(
                        "workspace {} unreadable: {error}",
                        root.workspace_root.display()
                    ));
                }
            }
            let Some(lockfile) = root
                .workspace_root
                .ancestors()
                .map(|dir| dir.join("Cargo.lock"))
                .find(|path| path.is_file())
            else {
                // A folder left without a manifest (a worktree emptied or
                // half removed) builds nothing any more: as if gone.
                let manifest = root.workspace_root.join("Cargo.toml");
                match manifest.try_exists() {
                    Ok(false) => continue,
                    Ok(true) => {}
                    Err(error) => {
                        return off(format!("{} unreadable: {error}", manifest.display()));
                    }
                }
                return off(format!(
                    "no Cargo.lock for {}",
                    root.workspace_root.display()
                ));
            };
            if !lockfiles.insert(lockfile.clone()) {
                continue;
            }
            let text = match fs::read_to_string(&lockfile) {
                Ok(text) => text,
                Err(error) => return off(format!("{} unreadable: {error}", lockfile.display())),
            };
            if !contents.insert(blake3::hash(text.as_bytes())) {
                continue;
            }
            let Some(packages) = locked_packages(&text) else {
                return off(format!("{} does not parse", lockfile.display()));
            };
            live.extend(packages);
        }
        if lockfiles.is_empty() {
            return off("no tracked checkout".to_string());
        }
        LiveRegistryPackages {
            packages: Some(live),
            lockfiles: lockfiles.len(),
            elapsed: started.elapsed(),
            off: None,
            entries_with_package: 0,
        }
    }

    /// Remember an incremental compilation directory seen by the wrapper.
    pub fn remember_incremental_dir(&self, path: &Path) -> Result<()> {
        self.refuse_write("record an incremental directory")?;
        let path = path.to_string_lossy().into_owned();
        // Every unit of a profile passes the same directory, so all but the
        // first wrapper of a build would rewrite one row; even a write that
        // changes nothing takes the index's write lock, and on a shared store
        // each waited behind whichever miss was storing. A row seen within
        // [`INCREMENTAL_DIR_REFRESH`] is left as it is: read first. A sweep
        // that removed the row (and the directory) makes the next unit
        // register it again.
        let fresh: bool = self.db().query_row(
            "SELECT EXISTS(SELECT 1 FROM incremental_dirs WHERE path = ?1 \
             AND last_seen > datetime('now', ?2))",
            params![
                path,
                format!("-{} seconds", INCREMENTAL_DIR_REFRESH.as_secs())
            ],
            |row| row.get(0),
        )?;
        if fresh {
            return Ok(());
        }
        self.db().execute(
            "INSERT OR REPLACE INTO incremental_dirs (path, last_seen) VALUES (?1, datetime('now'))",
            params![path],
        )?;
        Ok(())
    }

    /// Run `write` inside one write transaction on this store's connection,
    /// committed when it succeeds and rolled back when it fails. Writes that
    /// open their own transaction only when none is open
    /// ([`Self::remember_target_root_built_by`]) join it, so the daemon
    /// writes the rows wrappers handed it under one take of the write lock.
    pub fn with_write_transaction<T>(&self, write: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        self.refuse_write("write handed rows")?;
        self.db().execute_batch("BEGIN IMMEDIATE")?;
        let written = write(self);
        finish_transaction(&self.db(), written.is_ok())?;
        written
    }

    /// Remember a Cargo target root without putting absolute paths in cache
    /// entries or remote data. Updates are debounced to keep compiler-wrapper
    /// writes off the hot path.
    pub fn remember_target_root(&self, target: &Path, workspace_root: &Path) -> Result<()> {
        self.remember_target_root_built_by(target, workspace_root, None)
    }

    /// [`Self::remember_target_root`], also recording the `rustc -vV` that
    /// built into it. `None` keeps whatever was recorded.
    pub fn remember_target_root_built_by(
        &self,
        target: &Path,
        workspace_root: &Path,
        rustc: Option<&str>,
    ) -> Result<()> {
        self.remember_target_root_within(target, workspace_root, rustc, None)
    }

    /// [`Self::remember_target_root_built_by`], waiting at most `wait` for
    /// the index's write lock. A build's wrapper records its target root
    /// this way: on a new target directory every unit of the build finds no
    /// row, and each one waiting out the full busy timeout behind a store
    /// held a burst of misses for seconds. A refusal is SQLite contention
    /// ([`is_sqlite_contention`]); the caller hands the row on or leaves it
    /// to the build's next unit.
    pub fn remember_target_root_waiting(
        &self,
        target: &Path,
        workspace_root: &Path,
        rustc: Option<&str>,
        wait: Duration,
    ) -> Result<()> {
        self.remember_target_root_within(target, workspace_root, rustc, Some(wait))
    }

    fn remember_target_root_within(
        &self,
        target: &Path,
        workspace_root: &Path,
        rustc: Option<&str>,
        wait: Option<Duration>,
    ) -> Result<()> {
        self.refuse_write("record a target root")?;
        if !crate::filesystem::target_root_is_safe(target, workspace_root) {
            return Ok(());
        }
        let target = crate::filesystem::registry_path(target)?;
        let workspace_root = crate::filesystem::registry_path(workspace_root)?;
        let Some(identity) = crate::filesystem::directory_identity(&target) else {
            return Ok(());
        };
        // The upsert below refuses to touch a fresh, unchanged row, but even
        // a refused upsert takes the index's write lock; read first so a
        // warm target directory costs one query per invocation, not a wait
        // behind whichever miss is storing.
        let fresh: Option<bool> = self
            .db()
            .query_row(
                "SELECT discovered = 0 AND last_seen > unixepoch() - 300
                    AND workspace_root = ?2 AND device = ?3 AND inode = ?4
                    AND (?5 IS NULL OR rustc IS ?5)
                 FROM target_roots WHERE path = ?1",
                params![
                    target.to_string_lossy(),
                    workspace_root.to_string_lossy(),
                    identity.device.to_string(),
                    identity.inode.to_string(),
                    rustc,
                ],
                |row| row.get(0),
            )
            .optional()?;
        if fresh == Some(true) {
            return Ok(());
        }
        // The row and the removal of its aliases commit together, so another
        // registration cannot slip between them and lose its row to ours.
        let in_transaction = !self.db().is_autocommit();
        if !in_transaction {
            if let Some(wait) = wait {
                let _ = crate::index_turns::set_index_busy_wait(&self.db(), wait);
            }
            let begun = self.db().execute_batch("BEGIN IMMEDIATE");
            if wait.is_some() {
                self.give_back_busy_timeout();
            }
            begun?;
        }
        let written = self.record_target_root(&target, &workspace_root, identity, rustc);
        if !in_transaction {
            finish_transaction(&self.db(), written.is_ok())?;
        }
        written
    }

    /// The upsert and alias cleanup of [`Self::remember_target_root_built_by`].
    fn record_target_root(
        &self,
        target: &Path,
        workspace_root: &Path,
        identity: crate::filesystem::PathIdentity,
        rustc: Option<&str>,
    ) -> Result<()> {
        // The directory may have been replaced or moved since its identity
        // was read; a newer registration of it then wins.
        if crate::filesystem::directory_identity(target) != Some(identity) {
            return Ok(());
        }
        self.db().execute(
            "INSERT INTO target_roots
                (path, workspace_root, first_seen, last_seen, device, inode, rustc, discovered)
             VALUES (?1, ?2, unixepoch(), unixepoch(), ?3, ?4, ?5, 0)
             ON CONFLICT(path) DO UPDATE SET
                workspace_root = excluded.workspace_root,
                last_seen = unixepoch(),
                device = excluded.device,
                inode = excluded.inode,
                rustc = COALESCE(excluded.rustc, target_roots.rustc),
                discovered = 0
             WHERE target_roots.last_seen <= unixepoch() - 300
                OR target_roots.workspace_root != excluded.workspace_root
                OR target_roots.device != excluded.device
                OR target_roots.inode != excluded.inode
                OR (excluded.rustc IS NOT NULL AND target_roots.rustc IS NOT excluded.rustc)
                OR target_roots.discovered != 0",
            params![
                target.to_string_lossy(),
                workspace_root.to_string_lossy(),
                identity.device.to_string(),
                identity.inode.to_string(),
                rustc,
            ],
        )?;
        // One row per directory. Git may report a canonical /private path
        // while Cargo used a /var or /tmp spelling, and rows recorded before
        // paths were normalized may spell it through `..`. The build row is
        // authoritative; discard every alias by inode.
        self.db().execute(
            "DELETE FROM target_roots
             WHERE path != ?1 AND device = ?2 AND inode = ?3",
            params![
                target.to_string_lossy(),
                identity.device.to_string(),
                identity.inode.to_string(),
            ],
        )?;
        // A registration that got here wrote its row; prune the registry.
        self.db().execute(
            "DELETE FROM target_roots WHERE last_seen < unixepoch() - 15552000",
            [],
        )?;
        self.db().execute(
            "DELETE FROM target_roots WHERE path IN (
                SELECT path FROM target_roots
                ORDER BY discovered ASC, last_seen DESC, path ASC
                LIMIT -1 OFFSET 2048
            )",
            [],
        )?;
        Ok(())
    }

    /// Record a Cargo target found in a sibling Git worktree without claiming
    /// that a kache build used it. Never refresh an existing row's last use.
    pub fn remember_discovered_target_root(
        &self,
        target: &Path,
        workspace_root: &Path,
    ) -> Result<bool> {
        self.refuse_write("record a discovered target root")?;
        if !crate::filesystem::target_root_is_safe(target, workspace_root) {
            return Ok(false);
        }
        let target = crate::filesystem::registry_path(target)?;
        let workspace_root = crate::filesystem::registry_path(workspace_root)?;
        let Some(identity) = crate::filesystem::directory_identity(&target) else {
            return Ok(false);
        };
        let inserted = self.db().execute(
            "INSERT INTO target_roots
                (path, workspace_root, first_seen, last_seen, device, inode, discovered)
             VALUES (?1, ?2, unixepoch(), unixepoch(), ?3, ?4, 1)
             ON CONFLICT(path) DO UPDATE SET
                workspace_root = excluded.workspace_root,
                first_seen = unixepoch(),
                last_seen = unixepoch(),
                device = excluded.device,
                inode = excluded.inode
             WHERE target_roots.discovered != 0 AND (
                target_roots.workspace_root != excluded.workspace_root OR
                target_roots.device != excluded.device OR
                target_roots.inode != excluded.inode
             )",
            params![
                target.to_string_lossy(),
                workspace_root.to_string_lossy(),
                identity.device.to_string(),
                identity.inode.to_string(),
            ],
        )?;
        let inserted = inserted != 0;
        // A Git repository can expose many worktrees, but it must not crowd
        // targets whose builds kache actually observed out of the registry.
        self.db().execute(
            "DELETE FROM target_roots WHERE path IN (
                SELECT path FROM target_roots
                ORDER BY discovered ASC, last_seen DESC, path ASC
                LIMIT -1 OFFSET 2048
            )",
            [],
        )?;
        Ok(inserted)
    }

    pub fn tracked_target_roots(&self, stale_hours: u64) -> Result<Vec<TrackedTargetRoot>> {
        let stale_seconds = stale_hours.saturating_mul(3600).min(i64::MAX as u64) as i64;
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT path, workspace_root, first_seen, last_seen, device, inode, rustc, discovered
             FROM target_roots
             WHERE last_seen <= unixepoch() - ?1
             ORDER BY last_seen ASC, path ASC",
        )?;
        let rows = stmt.query_map(params![stale_seconds], |row| {
            let device: String = row.get(4)?;
            let inode: String = row.get(5)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                device,
                inode,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, bool>(7)?,
            ))
        })?;
        let mut targets = Vec::new();
        for row in rows {
            let (path, workspace_root, first_seen, last_seen, device, inode, rustc, discovered) =
                row?;
            let (Ok(device), Ok(inode)) = (device.parse::<u64>(), inode.parse::<u64>()) else {
                continue;
            };
            let path = PathBuf::from(path);
            let recorded = crate::filesystem::PathIdentity { device, inode };
            let identity = self.renumbered_device(&path, recorded);
            targets.push(TrackedTargetRoot {
                path,
                workspace_root: PathBuf::from(workspace_root),
                first_seen,
                last_seen,
                identity,
                rustc,
                discovered,
            });
        }
        Ok(targets)
    }

    /// `recorded`, with the device number `path` has now when only that
    /// changed. macOS can number an APFS volume differently after a restart,
    /// so the same directory, at the same path with the same inode, would
    /// otherwise read as replaced: hidden from `kache targets` and forgotten
    /// by cleanup. A replaced directory gets a new inode and stays replaced.
    /// The row is updated too, unless the store is read-only.
    fn renumbered_device(
        &self,
        path: &Path,
        recorded: crate::filesystem::PathIdentity,
    ) -> crate::filesystem::PathIdentity {
        let Some(now) = crate::filesystem::directory_identity(path) else {
            return recorded;
        };
        if !crate::filesystem::renumbered(recorded, now) {
            return recorded;
        }
        if !self.read_only
            && let Err(error) = self.db().execute(
                "UPDATE target_roots SET device = ?1
                 WHERE path = ?2 AND device = ?3 AND inode = ?4",
                params![
                    now.device.to_string(),
                    path.to_string_lossy(),
                    recorded.device.to_string(),
                    recorded.inode.to_string(),
                ],
            )
        {
            tracing::debug!(
                "could not record the new device of target root {}: {error:#}",
                path.display()
            );
        }
        now
    }

    /// When a build or Git discovery last recorded `path`, if it is tracked.
    pub fn target_root_last_seen(&self, path: &Path) -> Result<Option<i64>> {
        Ok(self
            .db()
            .query_row(
                "SELECT last_seen FROM target_roots WHERE path = ?1",
                params![path.to_string_lossy()],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn forget_target_root(&self, path: &Path) -> Result<()> {
        self.refuse_write("forget a target root")?;
        self.db().execute(
            "DELETE FROM target_roots WHERE path = ?1",
            params![path.to_string_lossy()],
        )?;
        Ok(())
    }

    /// Forget the rows that record the directory `identity` names, under any
    /// spelling of its path, once a clean removed it. A row whose path still
    /// exists stays: that is another directory, such as one a build created
    /// since, that the filesystem gave the same inode.
    pub fn forget_target_roots_with_identity(
        &self,
        identity: crate::filesystem::PathIdentity,
    ) -> Result<()> {
        self.refuse_write("forget a target root")?;
        // Check and delete in one write transaction: a build that recreates
        // the path either registered first, so the path exists and its row
        // stays, or waits and records a fresh row after this one is gone.
        let in_transaction = !self.db().is_autocommit();
        if !in_transaction {
            self.db().execute_batch("BEGIN IMMEDIATE")?;
        }
        let forgotten = self.forget_gone_rows_with_identity(identity);
        if !in_transaction {
            finish_transaction(&self.db(), forgotten.is_ok())?;
        }
        forgotten
    }

    fn forget_gone_rows_with_identity(
        &self,
        identity: crate::filesystem::PathIdentity,
    ) -> Result<()> {
        let paths: Vec<String> = {
            let db = self.db();
            let mut stmt =
                db.prepare("SELECT path FROM target_roots WHERE device = ?1 AND inode = ?2")?;
            stmt.query_map(
                params![identity.device.to_string(), identity.inode.to_string()],
                |row| row.get(0),
            )?
            .collect::<std::result::Result<_, _>>()?
        };
        for path in paths {
            let gone = std::fs::symlink_metadata(&path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
            if gone {
                self.forget_target_root_with_identity(Path::new(&path), identity)?;
            }
        }
        Ok(())
    }

    /// [`Self::forget_target_root`], only while the row still records
    /// `identity`. A build may record a new directory at `path` after the
    /// caller read the row; that row stays.
    pub fn forget_target_root_with_identity(
        &self,
        path: &Path,
        identity: crate::filesystem::PathIdentity,
    ) -> Result<()> {
        self.refuse_write("forget a target root")?;
        self.db().execute(
            "DELETE FROM target_roots WHERE path = ?1 AND device = ?2 AND inode = ?3",
            params![
                path.to_string_lossy(),
                identity.device.to_string(),
                identity.inode.to_string(),
            ],
        )?;
        Ok(())
    }

    /// Remove registered incremental directories and prune stale registry rows.
    pub fn clean_registered_incremental_dirs(&self) -> Result<usize> {
        self.refuse_write("clean incremental directories")?;
        let paths: Vec<String> = {
            let db = self.db();
            let mut stmt =
                db.prepare("SELECT path FROM incremental_dirs ORDER BY last_seen ASC")?;
            stmt.query_map([], |row| row.get(0))?
                .collect::<Result<Vec<_>, _>>()?
        };

        let mut cleaned = 0;
        for path_str in paths {
            let path = PathBuf::from(&path_str);
            if !path.exists() {
                self.db().execute(
                    "DELETE FROM incremental_dirs WHERE path = ?1",
                    params![path_str],
                )?;
                continue;
            }

            if !path.is_dir() {
                tracing::warn!(
                    "registered incremental path is not a directory, pruning: {}",
                    path.display()
                );
                self.db().execute(
                    "DELETE FROM incremental_dirs WHERE path = ?1",
                    params![path_str],
                )?;
                continue;
            }

            match fs::remove_dir_all(&path) {
                Ok(()) => {
                    self.db().execute(
                        "DELETE FROM incremental_dirs WHERE path = ?1",
                        params![path_str],
                    )?;
                    cleaned += 1;
                }
                Err(e) => {
                    tracing::warn!(
                        "failed to remove registered incremental dir {}: {}",
                        path.display(),
                        e
                    );
                }
            }
        }

        Ok(cleaned)
    }

    /// Materialize every entry's eviction-relevant features in one pass.
    ///
    /// Selection used to be three separate `SELECT`s embedded in three removal
    /// loops; it is now a pure function over these features
    /// (kunobi-ninja/kache#595). The size-pressure sweep already loaded every
    /// row, so this is the same I/O shape it always had.
    pub fn eviction_candidates(&self) -> Result<Vec<crate::eviction::EntryFeatures>> {
        self.eviction_candidates_for(SweepOrigin::Requested)
    }

    /// [`Self::eviction_candidates`], with each entry's import protection
    /// judged for a sweep started by `origin`.
    pub fn eviction_candidates_for(
        &self,
        origin: SweepOrigin,
    ) -> Result<Vec<crate::eviction::EntryFeatures>> {
        Ok(self.eviction_candidates_with(origin, false, None)?.0)
    }

    /// [`Self::eviction_candidates_for`] for a size-pressure sweep: an entry
    /// is [`outdated`](crate::eviction::EntryFeatures::outdated) when no
    /// tracked checkout's `Cargo.lock` lists its registry package and it has
    /// been idle [`OUTDATED_MIN_IDLE_HOURS`] or more. The lockfiles are read
    /// before the index is.
    pub fn eviction_candidates_ranking_outdated(
        &self,
        origin: SweepOrigin,
    ) -> Result<(Vec<crate::eviction::EntryFeatures>, LiveRegistryPackages)> {
        let mut live = self.live_registry_packages();
        let (candidates, with_package) =
            self.eviction_candidates_with(origin, true, live.packages.as_ref())?;
        live.entries_with_package = with_package;
        Ok((candidates, live))
    }

    /// `read_package`: name the generation-17 column (a size-pressure
    /// ranking only); `live`: judge each entry's package against it.
    fn eviction_candidates_with(
        &self,
        origin: SweepOrigin,
        read_package: bool,
        live: Option<&std::collections::HashSet<String>>,
    ) -> Result<(Vec<crate::eviction::EntryFeatures>, usize)> {
        #[cfg(any(test, feature = "test-support"))]
        slow_eviction_scan_for_test(&self.config.cache_dir);
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT cache_key, size, CASE WHEN {stale} THEN 0 ELSE hit_count END,
                    content_hash, committed,
                    (julianday('now') - julianday(last_accessed)) * 24.0
                      + CASE WHEN {stale} THEN ?3 ELSE 0 END,
                    compile_time_ms,
                    (SELECT COALESCE(SUM(b.size), 0)
                       FROM entry_blobs eb JOIN blobs b ON b.hash = eb.hash
                      WHERE eb.cache_key = entries.cache_key
                        AND eb.refs = b.refcount),
                    (SELECT COALESCE(SUM(b.size * eb.refs / MAX(b.refcount, 1)), 0)
                       FROM entry_blobs eb JOIN blobs b ON b.hash = eb.hash
                      WHERE eb.cache_key = entries.cache_key
                        AND eb.refs <> b.refcount),
                    EXISTS(SELECT 1 FROM entry_blobs eb2
                            WHERE eb2.cache_key = entries.cache_key),
                    last_accessed >= datetime('now', ?1),
                    COALESCE(imported_at >= unixepoch() - ?2, 0),
                    {package}
             FROM entries",
            stale = stale_key_schema_sql(),
            package = if read_package {
                "registry_package"
            } else {
                "NULL"
            },
        ))?;
        let mut with_package = 0usize;
        let rows = stmt
            .query_map(
                params![
                    format!("-{} seconds", EVICTION_IDLE_GRACE.as_secs()),
                    origin.import_pin_secs(),
                    STALE_KEY_SCHEMA_IDLE_HOURS
                ],
                |row| {
                    // Bytes this entry would actually free: blobs where it holds
                    // every remaining reference (#608). Entries not yet backfilled
                    // into entry_blobs report None and rank on logical size as
                    // before.
                    let has_blob_rows: bool = row.get(9)?;
                    let reclaimable_bytes = if has_blob_rows {
                        Some(row.get::<_, i64>(7)?)
                    } else {
                        None
                    };
                    let idle_hours = row.get::<_, Option<f64>>(5)?.unwrap_or(0.0);
                    let package = row.get::<_, Option<String>>(12)?;
                    with_package += usize::from(package.is_some());
                    let outdated = match (live, package) {
                        (Some(live), Some(package)) => {
                            idle_hours >= OUTDATED_MIN_IDLE_HOURS && !live.contains(&package)
                        }
                        _ => false,
                    };
                    Ok(crate::eviction::EntryFeatures {
                        key: row.get(0)?,
                        size: row.get(1)?,
                        hit_count: row.get(2)?,
                        content_hash: row.get(3)?,
                        committed: row.get(4)?,
                        // NULL/unparseable timestamps yield NULL from julianday();
                        // treat those as "just accessed" so a malformed row is
                        // never evicted ahead of a genuinely stale one.
                        idle_hours,
                        compile_time_ms: row.get(6)?,
                        reclaimable_bytes,
                        shared_share_bytes: row.get(8)?,
                        recently_accessed: row.get(10)?,
                        recently_imported: row.get(11)?,
                        outdated,
                    })
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok((rows, with_package))
    }

    /// Cache keys whose local payload backs a durable upload intent.
    ///
    /// The spool file is the durability boundary: once `<key>.json` exists,
    /// every eviction policy must retain that entry until the upload path
    /// retires the file. Read errors abort the sweep rather than treating an
    /// unreadable spool as empty and destroying data needed for replay.
    ///
    /// Every spool of the store counts: a writer with a scoped prefix queues
    /// in `upload-queue-<scope>`, and an eviction by any daemon or command
    /// sharing the store must keep those entries as well as its own.
    fn durable_upload_keys(&self) -> Result<std::collections::HashSet<String>> {
        let mut keys = std::collections::HashSet::new();
        for dir in self.upload_spool_dirs()? {
            keys.extend(self.spool_upload_keys(&dir)?);
        }
        Ok(keys)
    }

    /// The unscoped spool and every scoped `upload-queue-*` directory beside
    /// it. A missing cache directory has only the unscoped one, which is then
    /// missing too; any other read error fails closed.
    fn upload_spool_dirs(&self) -> Result<Vec<PathBuf>> {
        let unscoped = self.config.upload_spool_dir();
        let scoped = format!(
            "{}-",
            unscoped.file_name().unwrap_or_default().to_string_lossy()
        );
        let mut dirs = vec![unscoped];
        let parent = &self.config.cache_dir;
        let entries = match fs::read_dir(parent) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(dirs),
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", parent.display()));
            }
        };
        for entry in entries {
            let entry = entry.with_context(|| format!("reading {}", parent.display()))?;
            if entry.file_name().to_string_lossy().starts_with(&scoped)
                && entry.file_type()?.is_dir()
            {
                dirs.push(entry.path());
            }
        }
        Ok(dirs)
    }

    /// The keys one spool directory pins; a missing directory pins none.
    fn spool_upload_keys(&self, dir: &Path) -> Result<std::collections::HashSet<String>> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(std::collections::HashSet::new());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", dir.display()));
            }
        };
        Self::durable_upload_keys_from_names(
            entries.map(|entry| entry.map(|entry| entry.file_name())),
            self.config.upload_spool_max_jobs,
        )
        .with_context(|| format!("reading {}", dir.display()))
    }

    fn durable_upload_keys_from_names<I>(
        names: I,
        max_jobs: usize,
    ) -> Result<std::collections::HashSet<String>>
    where
        I: IntoIterator<Item = std::io::Result<std::ffi::OsString>>,
    {
        let mut keys = std::collections::HashSet::new();
        for (index, file_name) in names.into_iter().enumerate() {
            if index >= max_jobs {
                anyhow::bail!("upload spool exceeds {max_jobs} jobs; refusing eviction");
            }
            let file_name = file_name.context("reading upload spool entry")?;
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            let Some(key) = file_name.strip_suffix(".json") else {
                continue;
            };
            if kache_format::is_valid_cache_key(key) {
                keys.insert(key.to_string());
            }
        }
        Ok(keys)
    }

    /// Remove a policy's selection, in order, under the active/durable pin guards.
    ///
    /// This is the *mechanism* half: the grace check, blob refcount decrement,
    /// and refuse-on-corrupt-meta guard all live in `remove_entry_guarded` and
    /// are deliberately not reachable from a policy. `stop_at` bounds a
    /// size-driven sweep; `None` removes everything selected. `stop` is asked
    /// before each entry, with the time this walk has taken so far: the scan
    /// and selection before it are not part of a removal budget.
    fn apply_eviction(
        &self,
        order: &[String],
        by_key: &std::collections::HashMap<&str, &crate::eviction::EntryFeatures>,
        policy: &str,
        stop_at: Option<(u64, u64)>,
        shadow: Option<&ShadowSelection>,
        late_shadow: Option<&dyn Fn(u64) -> ShadowSelection>,
        durable_upload_keys: &std::collections::HashSet<String>,
        held: &mut HeldByLiveFiles,
        mut probe_held_per_entry: bool,
        walk_budget: Option<Duration>,
        stop: &mut dyn FnMut(Duration) -> bool,
        short_of_space: &mut dyn FnMut() -> bool,
        rank_again: &mut bool,
    ) -> GcStats {
        // What a removal cut short (a crash, a kill) left between taking a
        // name out of the store and removing the file.
        EvictedTrash::new(&self.config.store_dir()).empty_leftovers();
        let walk_started = std::time::Instant::now();
        let mut stats = GcStats::default();
        let mut eviction_writes = std::time::Duration::ZERO;
        let (slice, pause) = self.eviction_pacing;
        let mut pacer = EvictionWritePacer::new(slice, pause);
        let (mut current_size, target) = match stop_at {
            Some((current, target)) => (current, Some(target)),
            None => (0, None),
        };
        let mut evicted = std::collections::HashSet::new();
        // Entries a walk without the up-front probe has checked for a live
        // file's hold.
        let mut probed: std::collections::HashSet<&str> = std::collections::HashSet::new();
        // When free space was last read only to see whether the ranking
        // should be made again.
        let mut space_read: Option<std::time::Instant> = None;
        // What the up-front probe found is counted here; what a walk without
        // it finds later is added as it is found. An entry held only in part
        // that the walk removes gives its held bytes back (`held_released`).
        // The up-front probe's held bytes left `current_size` as the budget
        // leaves them out; the late probe's left it whole.
        let held_upfront = !probe_held_per_entry;
        stats.bytes_held = held.total();
        stats.entries_unreclaimable = held.refused.len();
        let mut held_released = 0u64;
        // The shadow's victims are stamped with the sweep's start, so the
        // sweep's own tombstones are never older than them.
        let swept_at: Option<String> = (shadow.is_some() || late_shadow.is_some())
            .then(|| {
                self.db()
                    .query_row("SELECT datetime('now')", [], |row| row.get(0))
                    .ok()
            })
            .flatten();
        // A shadow ranked after the walk (`late_shadow`: a disk recovery
        // pass, whose byte budget is what it removed) stamps its verdict on
        // the walk's tombstones once it has ranked.
        let mut late_tombstones: Vec<&crate::eviction::EntryFeatures> = Vec::new();
        // Entries the walk's own per-entry probe found held whole.
        let mut refused_late: std::collections::HashSet<&str> = std::collections::HashSet::new();

        for key in order {
            if stop(walk_started.elapsed()) {
                break;
            }
            if let Some(target) = target {
                // Without the up-front probe, `current_size` still counts
                // what target directories hold among the entries not
                // reached yet: free space alone decides until the disk has
                // room again, and then the probe runs on those entries.
                let unprobed = probe_held_per_entry;
                // On a low disk an aged ranking is made again, once this
                // walk has removed something (so each walk makes progress).
                // Free space is read for that alone at most once a second.
                let aged =
                    stats.entries_evicted > 0 && walk_started.elapsed() >= self.ranking_fresh_for;
                // A walk past its budget stops unless the disk is short,
                // once it has removed something, as an aged ranking does.
                let spent = walk_budget.is_some_and(|budget| {
                    stats.entries_evicted > 0 && walk_started.elapsed() >= budget
                });
                let read_for_age = (aged || spent)
                    && space_read.is_none_or(|read| read.elapsed() >= Duration::from_secs(1));
                if unprobed || current_size <= target || read_for_age {
                    let short = short_of_space();
                    space_read = Some(std::time::Instant::now());
                    if unprobed && !short {
                        probe_held_per_entry = false;
                        match self.held_by_live_files(
                            by_key.keys().copied().filter(|key| !probed.contains(key)),
                        ) {
                            Ok(rest) => {
                                let rest_bytes = rest.total();
                                stats.bytes_held += rest_bytes;
                                stats.entries_unreclaimable += rest.refused.len();
                                current_size = current_size.saturating_sub(rest_bytes);
                                held.extend(rest);
                            }
                            Err(e) => {
                                // The target cannot be trusted without it;
                                // stop rather than evict for held bytes.
                                tracing::warn!("gc: probing for held entries failed: {e:#}");
                                break;
                            }
                        }
                    }
                    if !short && current_size <= target {
                        break;
                    }
                    if short && aged {
                        *rank_again = true;
                        break;
                    }
                    if !short && spent {
                        stats.cut_short = true;
                        break;
                    }
                }
            }
            if durable_upload_keys.contains(key) {
                stats.entries_pinned += 1;
                tracing::debug!(
                    key = key.as_str(),
                    "gc: retaining entry that backs a durable upload intent"
                );
                continue;
            }
            let features = by_key.get(key.as_str()).copied();
            if features.is_some_and(|f| f.recently_accessed) {
                stats.entries_pinned += 1;
                stats.entries_recent_prefiltered += 1;
                continue;
            }
            if features.is_some_and(|f| f.recently_imported) {
                stats.entries_pinned += 1;
                stats.entries_import_pinned += 1;
                continue;
            }
            // Found held by this sweep's probe, and counted there: its
            // removal would be refused.
            if held.refused.contains_key(key) {
                continue;
            }
            // The removal would refuse it too, but only after waiting for
            // the index's write lock, which builds hold most of the time on
            // a disk filling up; a read finds it without the lock.
            // An entry that also owns a blob nothing else keeps goes ahead,
            // as the removal lets it.
            if probe_held_per_entry {
                probed.insert(key.as_str());
                let found = self.held_by_live_file(key).unwrap_or_default();
                if found.refused {
                    refused_late.insert(key.as_str());
                    stats.entries_unreclaimable += 1;
                    stats.bytes_held += found.bytes;
                    current_size = current_size.saturating_sub(found.bytes);
                    continue;
                }
            }
            let write_started = std::time::Instant::now();
            let removal = self.remove_entry_guarded(key, Some(EVICTION_IDLE_GRACE));
            let took = write_started.elapsed();
            eviction_writes += took;
            // Every removal that returns Ok held the index write lock, also
            // when it kept the entry (pinned, or still linked into a target
            // directory), so each one counts toward the write slice.
            if removal.is_ok()
                && let Some(pause) = pacer.after_write(took)
            {
                std::thread::sleep(pause);
            }
            match removal {
                Ok(GuardedRemoval::Reclaimed(reclaim)) => {
                    stats.entries_evicted += 1;
                    evicted.insert(key.as_str());
                    // Budget on bytes the removal *actually* freed on disk, not
                    // the entry's logical size: evicting an entry whose blobs
                    // are all shared frees nothing, and the sweep must keep
                    // going rather than stop believing it reached the target
                    // (#608).
                    stats.bytes_freed += reclaim.freed_bytes;
                    stats.disk_bytes_reclaimed += reclaim.disk_bytes_reclaimed;
                    stats.blobs_removed += reclaim.blobs_unlinked;
                    stats.evict_lock_max_ms = stats
                        .evict_lock_max_ms
                        .max(reclaim.lock_held.as_millis() as u64);
                    stats.evict_lock_ms += reclaim.lock_held_total.as_millis() as u64;
                    let held_part = held.partly.get(key).copied().unwrap_or(0);
                    held_released += held_part;
                    // Only bytes left out of `current_size` on entry must be
                    // left out of the removal credit as well: as the budget
                    // leaves them out for the up-front probe, whole for the
                    // late one.
                    let excluded = if held_upfront {
                        self.config.held_bytes_budget.left_out(held_part)
                    } else {
                        held_part
                    };
                    current_size =
                        current_size.saturating_sub(reclaim.freed_bytes.saturating_sub(excluded));
                    // Telemetry, deliberately outside remove_entry_guarded so
                    // the removal mechanism stays free of it (#595). Recorded
                    // after the fact rather than in the delete transaction: a
                    // tombstone lost to a crash costs one observation, not
                    // correctness.
                    if let Some(f) = features {
                        if late_shadow.is_some() {
                            // At the removal, so a build that asks for it
                            // again meanwhile is counted; the verdict follows.
                            self.record_tombstone(f, policy, None);
                            late_tombstones.push(f);
                        } else {
                            let verdict =
                                shadow.map(|s| (s.policy, s.victims.contains(key.as_str())));
                            self.record_tombstone(f, policy, verdict);
                        }
                    }
                }
                // Pinned by a recent access — a live build may be mid-restore
                // on it (kunobi-ninja/kache#326, #182) — or lost the removal
                // race to a concurrent remover. Leave it for next round, but
                // count it so the caller can say *why* nothing was evicted
                // instead of reporting a bare "0" (#509).
                Ok(GuardedRemoval::Skipped) => {
                    stats.entries_pinned += 1;
                    continue;
                }
                Ok(GuardedRemoval::Unreclaimable) => {
                    stats.entries_unreclaimable += 1;
                    continue;
                }
                Err(e) => {
                    // A corrupt entry (unloadable meta.json) refuses removal to
                    // avoid leaking blob refcounts (#276); skip it and keep
                    // evicting the rest rather than aborting the whole sweep.
                    record_eviction_failure(&mut stats, &e);
                    tracing::warn!("gc: skipping eviction of {key}: {e:#}");
                    if is_sqlite_contention(&e) {
                        std::thread::sleep(pacer.after_contention());
                    }
                    continue;
                }
            }
        }
        stats.evict_write_ms = eviction_writes.as_millis() as u64;
        stats.bytes_held = stats.bytes_held.saturating_sub(held_released);
        if let Some(late) = late_shadow {
            self.record_late_shadow(
                late,
                &late_tombstones,
                policy,
                swept_at.as_deref(),
                &evicted,
                by_key,
                durable_upload_keys,
                held,
                &probed,
                &refused_late,
            );
        } else if let (Some(shadow), Some(swept_at)) = (shadow, swept_at) {
            let kept =
                shadow_only_victims(shadow, &evicted, by_key, durable_upload_keys, &held.refused);
            self.record_shadow_victims(shadow.policy, &swept_at, &kept);
        }
        stats
    }

    /// Run one eviction policy over the current store.
    ///
    /// `stop_at` is `Some((current_size, target))` for size-driven sweeps and
    /// `None` when the policy's whole selection should be removed.
    ///
    /// Size-driven sweeps are shadowed by a candidate policy
    /// ([`crate::eviction::SHADOW_POLICY`], after #594's value-density):
    /// it ranks the same candidate set for the same byte budget, and each
    /// tombstone records whether it agreed — while the live policy alone
    /// decides what actually goes. The demand stream then compares the two
    /// on real reuse, the evidence step 5 of #594 is gated on.
    fn evict_with(
        &self,
        policy: &dyn crate::eviction::EvictionPolicy,
        stop_at: Option<(u64, u64)>,
        probe_held_bytes: bool,
        origin: SweepOrigin,
    ) -> Result<GcStats> {
        let held_probe = if probe_held_bytes {
            HeldProbe::Upfront
        } else {
            HeldProbe::AtRemoval
        };
        self.evict_with_stop(
            policy,
            stop_at,
            None,
            held_probe,
            origin,
            None,
            &mut |_| false,
            &mut || false,
            &mut false,
            false,
            false,
        )
    }

    fn evict_with_stop(
        &self,
        policy: &dyn crate::eviction::EvictionPolicy,
        stop_at: Option<(u64, u64)>,
        evict_over: Option<u64>,
        held_probe: HeldProbe,
        origin: SweepOrigin,
        walk_budget: Option<Duration>,
        stop: &mut dyn FnMut(Duration) -> bool,
        short_of_space: &mut dyn FnMut() -> bool,
        rank_again: &mut bool,
        shadow_after_walk: bool,
        rank_outdated: bool,
    ) -> Result<GcStats> {
        let candidates = if rank_outdated {
            let (candidates, live) = self.eviction_candidates_ranking_outdated(origin)?;
            log_outdated_ranking(&candidates, &live);
            candidates
        } else {
            self.eviction_candidates_for(origin)?
        };
        let order = policy.select(&candidates);
        if order.is_empty() {
            return Ok(GcStats::default());
        }
        // Rebuild cost about to be destroyed. The current policy does not
        // consider this when ranking (#594) — surfacing it is how we find out
        // whether that matters in practice, on real stores, before changing
        // any behavior. `0` for entries not yet backfilled.
        let selected: std::collections::HashSet<&str> = order.iter().map(|k| k.as_str()).collect();
        let cost_ms: i64 = candidates
            .iter()
            .filter(|e| selected.contains(e.key.as_str()))
            .map(|e| e.compile_time_ms)
            .sum();
        tracing::debug!(
            policy = policy.name(),
            candidates = candidates.len(),
            selected = order.len(),
            selected_compile_time_ms = cost_ms,
            "gc: eviction selection"
        );
        // Duplicate eviction has a byte budget too, but only the size pass
        // probes the whole store for external retainers.
        let mut held = if held_probe == HeldProbe::Upfront {
            self.held_by_live_files(candidates.iter().map(|entry| entry.key.as_str()))?
        } else {
            HeldByLiveFiles::default()
        };
        let bytes_held = held.total();
        let left_out = self.config.held_bytes_budget.left_out(bytes_held);
        let stop_at = stop_at.map(|(current, target)| (current.saturating_sub(left_out), target));
        // The caller asked because the store less what target directories
        // held at the last sweep was over `evict_over`; that figure is up to
        // a sweep old, and they take and let go of tens of GB between sweeps.
        // Measured again, a store whose own part is not over it any more
        // has nothing to give back: evicting down to the target there only
        // throws away entries early (on the build machine, 2026-11-18, 16 of
        // 32 automatic sweeps were such, evicting 8-34 GB each).
        if let (Some(over), Some((own, _))) = (evict_over, stop_at)
            && held_probe == HeldProbe::Upfront
            && own <= over
        {
            tracing::info!(
                "gc: the store's own part is {own} bytes once {bytes_held} held by target \
                 directories are left out, not over the trigger ({over}): nothing evicted"
            );
            return Ok(GcStats {
                bytes_held,
                entries_unreclaimable: held.refused.len(),
                ..GcStats::default()
            });
        }
        // The shadow ranks for the byte budget, which a walk without the
        // up-front probe does not know yet.
        let shadow = match stop_at {
            Some((current, target)) if held_probe == HeldProbe::Upfront => {
                use crate::eviction::EvictionPolicy as _;
                let candidate = crate::eviction::SizePressureSparingFreshPolicy {
                    young_hours: self.config.gc_spare_young_hours,
                };
                let shadow_order = candidate.select(&candidates);
                Some(ShadowSelection {
                    policy: candidate.name(),
                    victims: crate::eviction::would_evict_for_budget(
                        &candidates,
                        &shadow_order,
                        current.saturating_sub(target),
                    ),
                })
            }
            _ => None,
        };
        // A walk with no byte budget up front (a disk recovery pass) is
        // shadowed for the bytes it removed, ranked once it is done so the
        // ranking never delays a removal on a short disk.
        let late_rank = |budget: u64| {
            use crate::eviction::EvictionPolicy as _;
            let candidate = crate::eviction::SizePressureSparingFreshPolicy {
                young_hours: self.config.gc_spare_young_hours,
            };
            let shadow_order = candidate.select(&candidates);
            ShadowSelection {
                policy: candidate.name(),
                victims: crate::eviction::would_evict_for_budget(
                    &candidates,
                    &shadow_order,
                    budget,
                ),
            }
        };
        let late_shadow: Option<&dyn Fn(u64) -> ShadowSelection> =
            (shadow.is_none() && shadow_after_walk).then_some(&late_rank);
        let by_key: std::collections::HashMap<&str, &crate::eviction::EntryFeatures> =
            candidates.iter().map(|e| (e.key.as_str(), e)).collect();
        let durable_upload_keys = self.durable_upload_keys()?;
        Ok(self.apply_eviction(
            &order,
            &by_key,
            policy.name(),
            stop_at,
            shadow.as_ref(),
            late_shadow,
            &durable_upload_keys,
            &mut held,
            held_probe == HeldProbe::PerEntry,
            walk_budget,
            stop,
            short_of_space,
            rank_again,
        ))
    }

    /// Per entry, the bytes of blobs it holds the last reference to that a
    /// live file outside the store (a clone or hardlink in a target
    /// directory) holds as well. Unlinking those names frees no disk blocks.
    /// An entry that also owns private blobs can still reclaim their bytes.
    ///
    /// Empty under `gc_evict_shared`, which evicts such entries anyway.
    fn held_by_live_files<'k>(
        &self,
        keys: impl Iterator<Item = &'k str>,
    ) -> Result<HeldByLiveFiles> {
        let mut held = HeldByLiveFiles::default();
        if self.config.gc_evict_shared {
            return Ok(held);
        }
        let keys: std::collections::HashSet<&str> = keys.collect();
        // Read every row first: the probes below touch the filesystem, and a
        // read statement left open across them would pin the WAL snapshot.
        let last_refs = {
            let db = self.db();
            let mut stmt = db.prepare(
                // The filter is holds_last_reference's: most rows fail it,
                // and each one read costs two 64-character strings.
                "SELECT eb.cache_key, b.hash, b.size, b.refcount, eb.refs
                 FROM entry_blobs eb JOIN blobs b ON b.hash = eb.hash
                 WHERE b.refcount > 0 AND b.refcount <= eb.refs",
            )?;
            stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|(key, _, _, refcount, refs)| {
                keys.contains(key.as_str()) && holds_last_reference(*refcount, *refs)
            })
            .collect::<Vec<_>>()
        };
        let paths: Vec<PathBuf> = last_refs
            .iter()
            .map(|(_, hash, _, _, _)| self.blob_path(hash))
            .collect();
        let retained = probe_external_retainers(&paths);
        // Only entries with external retainers need a map entry. A large
        // store may have many private blobs and no retained ones.
        for ((key, _, size, _, _), retained) in last_refs.iter().zip(&retained) {
            if *retained {
                *held.refused.entry(key.clone()).or_default() += (*size).max(0) as u64;
            }
        }
        for ((key, _, size, _, _), retained) in last_refs.into_iter().zip(retained) {
            if !retained
                && size > 0
                && let Some(bytes) = held.refused.remove(&key)
            {
                held.partly.insert(key, bytes);
            }
        }
        Ok(held)
    }

    /// The bytes of the blobs `cache_key` holds the last reference to that
    /// a live file outside the store (a hardlink or clone in a target
    /// directory) holds as well, as [`Self::held_by_live_files`] counts
    /// them, and whether that is every last reference it holds: then
    /// evicting it frees nothing, the check `remove_entry_guarded` makes
    /// under the write lock, read without it. An entry that also holds the
    /// last reference to a blob nothing else keeps is not refused.
    /// Nothing under `gc_evict_shared` and for an entry with no blob rows.
    fn held_by_live_file(&self, cache_key: &str) -> Result<HeldByLiveFile> {
        if self.config.gc_evict_shared {
            return Ok(HeldByLiveFile::default());
        }
        // Read every row first, as in held_by_live_files: no read statement
        // stays open across the filesystem probes.
        let last_refs = {
            let db = self.db();
            let mut stmt = db.prepare_cached(
                "SELECT b.hash, b.size, b.refcount, eb.refs
                 FROM entry_blobs eb JOIN blobs b ON b.hash = eb.hash
                 WHERE eb.cache_key = ?1",
            )?;
            stmt.query_map(params![cache_key], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut found = HeldByLiveFile::default();
        let mut any_retained = false;
        let mut owns_private = false;
        for (hash, size, refcount, refs) in last_refs {
            if !holds_last_reference(refcount, refs) {
                continue;
            }
            if crate::filesystem::blob_has_external_retainer(&self.blob_path(&hash)) {
                any_retained = true;
                found.bytes += size.max(0) as u64;
            } else if size > 0 {
                owns_private = true;
            }
        }
        found.refused = any_retained && !owns_private;
        Ok(found)
    }

    /// Weighted eviction: remove entries with lowest priority score until under the size limit.
    /// Prefers evicting old, rarely-accessed entries that actually free bytes.
    ///
    /// Fires at `max_size` and evicts down to 90% of it — a real hysteresis
    /// band, not the single 90% line that used to serve as both trigger and
    /// target. An automatic sweep ([`Self::evict_for_free_space`]) fires at
    /// 88% and evicts down to 78%, so that the cap holds while builds write
    /// (see [`crate::eviction::automatic_trigger`]).
    pub fn evict(&self) -> Result<GcStats> {
        self.evict_for(SweepOrigin::Requested)
    }

    /// [`Self::evict`] for a sweep started by `origin`.
    pub fn evict_for(&self, origin: SweepOrigin) -> Result<GcStats> {
        // Trigger, budget, and stop condition are all physical bytes on disk
        // (`SUM(blobs.size)`), not the logical `SUM(entries.size)`: on a
        // dedup-heavy store the logical figure over-reports by exactly the
        // dedup savings, firing GC while the disk is comfortable and
        // destroying rebuild value without reclaiming space (#608).
        //
        // The ranking is computed once and walked while deleting: each entry's
        // score is independent of the others, so the order stays valid as rows
        // disappear. The walk subtracts the bytes each removal actually freed
        // (last-reference blobs), so the stop condition tracks the physical
        // store without re-querying. A removal that frees less than its
        // ranked `reclaimable_bytes` promised (a twin evicted earlier in the
        // same sweep) only makes the sweep continue longer — never stop early.
        self.evict_for_free_space(origin, || false)
    }

    /// [`Self::evict_for`] on a volume builds keep filling while it runs.
    /// `short_of_space` says whether the volume is short of free space
    /// now; the sweep asks it each time it reaches its byte target and
    /// goes on evicting while it is. The target counts only the bytes the
    /// sweep freed, not those builds wrote meanwhile: on 2026-10-26 a
    /// sweep reached it while the disk fell from 91 to 15 GiB free.
    ///
    /// A sweep that starts short of space removes at once: it checks each
    /// entry for a target directory's hold as it reaches it instead of
    /// probing every candidate first, which took about three minutes
    /// before the first removal on a 12 GB index. It asks
    /// `short_of_space` at each entry until the space is back, then
    /// probes the entries it has not reached and stops at the target a
    /// sweep with the up-front probe stops at.
    ///
    /// While the volume is short, a sweep ranks the store again once its
    /// ranking is [`RANKING_FRESH_FOR`] old and it has removed something:
    /// the entries builds wrote since the ranking are not in it.
    ///
    /// An automatic sweep that is not short of space stops once it has
    /// walked its ranking for [`SIZE_SWEEP_WALK_BUDGET`], and when it removed
    /// something says so in [`GcStats::cut_short`].
    pub fn evict_for_free_space(
        &self,
        origin: SweepOrigin,
        mut short_of_space: impl FnMut() -> bool,
    ) -> Result<GcStats> {
        self.refuse_write("evict")?;
        let max_size = self.config.max_size;
        let (over, target) = match origin {
            SweepOrigin::Automatic => (
                crate::eviction::automatic_trigger(max_size),
                crate::eviction::automatic_target(max_size),
            ),
            SweepOrigin::Requested => (max_size, crate::eviction::eviction_target(max_size)),
        };
        let mut size = self.physical_size()?;
        if size <= over {
            return Ok(GcStats::default());
        }
        let walk_budget = (origin == SweepOrigin::Automatic).then_some(self.size_sweep_walk_budget);
        // An automatic sweep values young entries slow to compile more.
        let sparing_young = crate::eviction::SizePressureSparingYoungPolicy {
            hours: self.config.gc_spare_young_hours,
        };
        let policy: &dyn crate::eviction::EvictionPolicy =
            if origin == SweepOrigin::Automatic && sparing_young.hours > 0 {
                &sparing_young
            } else {
                &crate::eviction::SizePressurePolicy
            };
        let mut stats = GcStats::default();
        // An automatic sweep's first pass evicts only while the store's own
        // part, measured by its probe, is over the trigger. A later pass
        // follows a short disk, which goes on to the target.
        let mut evict_over = (origin == SweepOrigin::Automatic).then_some(over);
        loop {
            let held_probe = if short_of_space() {
                HeldProbe::PerEntry
            } else {
                HeldProbe::Upfront
            };
            let mut rank_again = false;
            let pass = self.evict_with_stop(
                policy,
                Some((size, target)),
                evict_over.take(),
                held_probe,
                origin,
                walk_budget,
                &mut |_| false,
                &mut short_of_space,
                &mut rank_again,
                // A pass on a short disk walks without the up-front probe,
                // so its shadow ranks after it.
                true,
                // Size pressure takes outdated registry versions first
                // (kunobi-ninja/kache#2107), unless the disk is short: that
                // pass removes as it walks, for a time budget, and many small
                // outdated entries would spend it freeing little.
                held_probe != HeldProbe::PerEntry,
            )?;
            stats.add(&pass);
            if !rank_again {
                return Ok(stats);
            }
            size = self.physical_size()?;
        }
    }

    /// Reclaim eligible entries even below the cache size budget. The caller
    /// holds `gc.lock` and stops on measured free space or a work deadline.
    /// `stop` gets the time spent removing entries so far: the candidate scan
    /// before the first removal (a minute on a large index) is not counted,
    /// or a deadline of seconds would end the pass before it removed
    /// anything. Recent accesses, imports, upload intents and external
    /// retainers keep the same protection as other automatic sweeps.
    pub fn evict_for_disk_pressure(
        &self,
        mut stop: impl FnMut(Duration) -> bool,
    ) -> Result<GcStats> {
        self.refuse_write("evict")?;
        if stop(Duration::ZERO) {
            return Ok(GcStats::default());
        }
        self.evict_with_stop(
            &crate::eviction::SizePressurePolicy,
            None,
            None,
            HeldProbe::PerEntry,
            SweepOrigin::Automatic,
            None,
            &mut stop,
            &mut || false,
            &mut false,
            true,
            // A disk recovery pass removes for at most a minute: it ranks by
            // score alone, so many small outdated entries never go before
            // the large cold ones that free the disk.
            false,
        )
    }

    /// Evict entries older than the given duration.
    pub fn evict_older_than(&self, hours: u64) -> Result<GcStats> {
        self.refuse_write("evict")?;
        self.evict_with(
            &crate::eviction::OlderThanPolicy { hours },
            None,
            false,
            SweepOrigin::Requested,
        )
    }

    /// Remove entries written by a different (or unknown legacy) cache-key
    /// recipe while retaining every entry from the running recipe.
    ///
    /// This is deliberately explicit rather than part of ordinary GC: rows
    /// created before key-schema recording use `0`, and an upgrade must not
    /// discard a still-reachable cache merely because its metadata predates
    /// this field. `kache gc --stale-schema` is the user's opt-in boundary.
    ///
    /// The running recipe is each row's own component's
    /// ([`kache_format::KeyComponent`]): a C compile or build-script run a
    /// rustc key bump left alone stays. A row of an earlier version in
    /// `bridged` (one a key bridge of this release adopts on a miss) stays
    /// until it has been idle for `bridge_grace`: removing it would turn the
    /// adoption the bridge exists for into a compile (lane KACHE-W22).
    ///
    /// `limit` caps the rows one run removes, the longest unused first, so
    /// a store with hundreds of thousands of them (a key bump's leftovers)
    /// can be emptied in short runs (lane KACHE-W24).
    pub fn evict_stale_key_schemas(
        &self,
        bridged: &[u32],
        bridge_grace: Duration,
        limit: Option<usize>,
    ) -> Result<GcStats> {
        self.refuse_write("evict")?;
        let mut keys = self.stale_key_schema_keys(bridged, bridge_grace)?;
        if let Some(limit) = limit {
            keys.truncate(limit);
        }
        let candidates = self.eviction_candidates()?;
        let by_key = candidates
            .iter()
            .map(|entry| (entry.key.as_str(), entry))
            .collect::<std::collections::HashMap<_, _>>();
        let durable_upload_keys = self.durable_upload_keys()?;
        Ok(self.apply_eviction(
            &keys,
            &by_key,
            "stale_schema",
            None,
            None,
            None,
            &durable_upload_keys,
            &mut HeldByLiveFiles::default(),
            false,
            None,
            &mut |_| false,
            &mut || false,
            &mut false,
        ))
    }

    /// The rows [`Self::evict_stale_key_schemas`] removes, the longest unused
    /// first.
    pub fn stale_key_schema_keys(
        &self,
        bridged: &[u32],
        bridge_grace: Duration,
    ) -> Result<Vec<String>> {
        let bridged = bridged
            .iter()
            .filter(|version| **version > 0 && **version < kache_format::CACHE_KEY_VERSION)
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let rustc = kache_format::CACHE_KEY_VERSION;
        let component = kache_format::KeyComponent::key_version_sql();
        // Kept within the grace: a rustc row (its component's version is
        // the current one) of a bridged version.
        let kept_by_bridge = if bridged.is_empty() {
            "0".to_string()
        } else {
            format!(
                "({component} = {rustc} AND key_schema IN ({bridged}) \
                 AND last_accessed >= datetime('now', ?1))"
            )
        };
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT cache_key FROM entries
             WHERE committed = 1
               AND (key_schema = 0 OR key_schema > {rustc} OR key_schema < {component})
               AND NOT {kept_by_bridge}
             ORDER BY last_accessed, cache_key"
        ))?;
        let grace = format!("-{} seconds", bridge_grace.as_secs());
        let keys = if bridged.is_empty() {
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            stmt.query_map(params![grace], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(keys)
    }

    /// Evict duplicate entries that share the same content_hash.
    /// Keeps the most recently accessed entry for each content_hash group
    /// (consistent with LRU eviction policy).
    /// Returns GcStats with eviction metrics.
    ///
    /// Gated on the same size-pressure trigger as [`Self::evict`]. Reclaiming
    /// space is the only justification for spending a duplicate key's hit
    /// history, so a comfortable store declines the sweep. Once triggered,
    /// the same physical-byte target bounds this pass; the following ordinary
    /// size sweep recomputes pressure if duplicate removal was insufficient.
    pub fn evict_duplicate_entries(&self) -> Result<GcStats> {
        self.evict_duplicate_entries_for(SweepOrigin::Requested)
    }

    /// [`Self::evict_duplicate_entries`] for a sweep started by `origin`.
    pub fn evict_duplicate_entries_for(&self, origin: SweepOrigin) -> Result<GcStats> {
        self.refuse_write("evict")?;
        let size_before = self.physical_size()?;
        if !crate::eviction::over_eviction_trigger(size_before, self.config.max_size) {
            return Ok(GcStats {
                skipped: true,
                ..Default::default()
            });
        }
        self.evict_with(
            &crate::eviction::DuplicatePolicy,
            Some((
                size_before,
                crate::eviction::eviction_target(self.config.max_size),
            )),
            false,
            origin,
        )
    }

    /// Reclaim orphaned blob files — content-addressed files on disk with no
    /// row in the `blobs` table. They accumulate when a crash interrupts a
    /// `put`/import between materialize (Phase 1) and the commit transaction
    /// (Phase 2), or when `remove_entry` runs against an entry whose
    /// `meta.json` is gone (so its blob hashes can't be decremented). Nothing
    /// else reclaims them: `evict*`/`remove_entry` only touch blobs reachable
    /// from an entry, and `total_size()` doesn't count them — so they leak
    /// invisibly to size-based eviction.
    ///
    /// Only blobs whose file mtime is older than `min_age` are swept, so a blob
    /// a concurrent `put` is materializing (it renames the file into place just
    /// before inserting its row) is never reclaimed out from under it. Unlinks
    /// run while holding the SQLite write lock (`BEGIN IMMEDIATE`), upholding
    /// the store invariant that a blob is only ever removed under that lock —
    /// so even if this races a `put` adopting a long-lived orphan, that put's
    /// Phase 2 re-materializes the blob before committing a reference to it.
    pub fn sweep_orphan_blobs(&self, min_age: Duration) -> Result<OrphanSweepStats> {
        self.refuse_write("sweep orphan blobs")?;
        let blobs_dir = self.config.store_dir().join("blobs");
        if !blobs_dir.exists() {
            return Ok(OrphanSweepStats::default());
        }

        // Phase A (no lock): enumerate blob-shaped files old enough to sweep.
        // The directory walk is the slow part and holds no lock.
        let now = std::time::SystemTime::now();
        let mut candidates: Vec<(String, PathBuf, u64)> = Vec::new();
        let mut scanned = 0usize;
        for shard in fs::read_dir(&blobs_dir)?.flatten() {
            if !shard.path().is_dir() {
                continue;
            }
            let Ok(files) = fs::read_dir(shard.path()) else {
                continue;
            };
            for file in files.flatten() {
                let path = file.path();
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !is_blob_hash_name(name) {
                    continue;
                }
                let Ok(meta) = file.metadata() else { continue };
                if !meta.is_file() {
                    continue;
                }
                scanned += 1;
                let old_enough = meta
                    .modified()
                    .ok()
                    .and_then(|m| now.duration_since(m).ok())
                    .map(|age| age >= min_age)
                    .unwrap_or(false);
                if old_enough {
                    candidates.push((name.to_string(), path, meta.len()));
                }
            }
        }

        let mut stats = OrphanSweepStats {
            scanned,
            ..Default::default()
        };
        if candidates.is_empty() {
            return Ok(stats);
        }

        // Phase B (write lock held): re-check each candidate against the live
        // `blobs` table and unlink the unreferenced ones. `BEGIN IMMEDIATE`
        // takes the write lock up front so the unlinks serialize with any
        // `put`/`remove_entry` mutating the same blob.
        self.db().execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| -> Result<()> {
            let referenced: std::collections::HashSet<String> = {
                let db = self.db();
                let mut stmt = db.prepare("SELECT hash FROM blobs")?;
                stmt.query_map([], |row| row.get::<_, String>(0))?
                    .collect::<Result<_, _>>()?
            };
            for (hash, path, size) in &candidates {
                if referenced.contains(hash) {
                    continue;
                }
                unlink_blob(path);
                stats.removed += 1;
                stats.bytes_reclaimed += *size;
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.db().execute_batch("COMMIT")?;
                Ok(stats)
            }
            Err(e) => {
                let _ = self.db().execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// Backfill content_hash for entries that don't have one.
    /// Reads meta.json from each entry to get file hashes.
    /// Returns the number of entries updated.
    pub fn backfill_content_hashes(&self) -> Result<usize> {
        self.refuse_write("backfill content hashes")?;
        let keys: Vec<String> = {
            let db = self.db();
            let mut stmt = db.prepare(
                "SELECT cache_key FROM entries WHERE content_hash IS NULL AND committed = 1",
            )?;
            stmt.query_map([], |row| row.get(0))?
                .collect::<Result<Vec<_>, _>>()?
        };

        let mut updated = 0;
        for key in &keys {
            let meta_path = self.entry_dir(key).join("meta.json");
            if let Ok(content) = fs::read_to_string(&meta_path)
                && let Ok(meta) = serde_json::from_str::<EntryMeta>(&content)
            {
                let content_hash = compute_content_hash(&meta.files);
                self.db().execute(
                    "UPDATE entries SET content_hash = ?1 WHERE cache_key = ?2",
                    params![content_hash, key],
                )?;
                updated += 1;
            }
        }
        Ok(updated)
    }

    /// Recover positive rebuild costs from legacy entry metadata.
    ///
    /// A separate marker records successful metadata reads, including zero
    /// costs, so processed rows leave the pending index. Zero retains its
    /// existing meaning of unknown cost to eviction ranking. Unreadable or
    /// invalid metadata is retried after one minute, doubling to one hour.
    ///
    /// Each pass selects at most 10,000 entries and checks a one-second soft budget
    /// between reads. At least one selected entry is attempted. Filesystem
    /// reads and SQLite lock waits may exceed that budget. Metadata is read
    /// outside write transactions; updates commit in groups of at most 128.
    /// Returns the number of positive costs recovered, not processed zeros.
    pub fn backfill_compile_times(&self) -> Result<usize> {
        self.backfill_compile_times_bounded()
    }

    /// Backfill `entry_blobs` rows for entries written before the table
    /// existed (kunobi-ninja/kache#608), reading each entry's `meta.json` —
    /// the same shape and GC-sweep call site as
    /// [`Self::backfill_compile_times`], and bounded the same way so a
    /// first-GC-after-upgrade never stalls on a 50k-entry store.
    ///
    /// Converges: an entry gains rows once and is never re-read. Eviction
    /// ranks a not-yet-backfilled entry on its logical size, exactly as it
    /// did before the table existed. Entries whose meta.json is unreadable
    /// (or lists no files) can never gain rows and stay in the pre-#608
    /// ranking regime; they are the same entries `remove_entry` already
    /// refuses to touch (#276). Selection is randomized so a batch of such
    /// entries cannot permanently starve the valid keys behind it.
    pub fn backfill_entry_blobs(&self) -> Result<usize> {
        self.backfill_entry_blobs_limited(COMPILE_TIME_BACKFILL_BATCH)
    }

    /// [`Self::backfill_entry_blobs`] with an explicit per-call bound.
    fn backfill_entry_blobs_limited(&self, limit: i64) -> Result<usize> {
        self.refuse_write("backfill blob references")?;
        let keys: Vec<String> = {
            let db = self.db();
            let mut stmt = db.prepare(
                "SELECT cache_key FROM entries
                 WHERE committed = 1
                   AND cache_key NOT IN (SELECT cache_key FROM entry_blobs)
                 ORDER BY RANDOM()
                 LIMIT ?1",
            )?;
            stmt.query_map(params![limit], |row| row.get(0))?
                .collect::<Result<Vec<_>, _>>()?
        };

        let mut updated = 0;
        for key in &keys {
            let meta_path = self.entry_dir(key).join("meta.json");
            if let Ok(content) = fs::read_to_string(&meta_path)
                && let Ok(meta) = serde_json::from_str::<EntryMeta>(&content)
                && !meta.files.is_empty()
            {
                let db = self.db();
                let tx = db.unchecked_transaction()?;
                // Re-check under the write lock: a concurrent put/import may
                // have registered this entry's rows since the SELECT above —
                // and the entry row must still exist, or a concurrent removal
                // would leave a ghost mapping for a dead entry.
                let still_wanted: i64 = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM entries WHERE cache_key = ?1)
                            AND NOT EXISTS(SELECT 1 FROM entry_blobs WHERE cache_key = ?1)",
                    params![key],
                    |row| row.get(0),
                )?;
                // An entry whose artifacts still sit beside meta.json has
                // references nobody counted yet, and a mapping would claim
                // they were. `migrate_entry_to_blobs` counts them and moves
                // the artifacts out; a later pass maps the entry.
                if still_wanted != 0 && !has_unmigrated_artifacts(&self.entry_dir(key), &meta) {
                    record_entry_blobs(&tx, key, &meta.files)?;
                    updated += 1;
                }
                tx.commit()?;
            }
        }
        Ok(updated)
    }

    /// Record that an entry was evicted, with the features the decision was
    /// made on (kunobi-ninja/kache#594). `shadow` carries the shadow policy's
    /// verdict on the same entry — `(policy_name, it_would_evict_this_too)` —
    /// so later demand on the key splits by whether the candidate policy
    /// agreed with the live one.
    ///
    /// Best-effort: telemetry must never fail or slow an eviction, so errors
    /// are logged at debug and swallowed.
    fn record_tombstone(
        &self,
        features: &crate::eviction::EntryFeatures,
        policy: &str,
        shadow: Option<(&str, bool)>,
    ) {
        let result = self.db().execute(
            "INSERT OR REPLACE INTO eviction_tombstones
                (cache_key, evicted_at, policy, size, hit_count, idle_hours, compile_time_ms,
                 demanded_at, shadow_policy, shadow_would_evict)
             VALUES (?1, datetime('now'), ?2, ?3, ?4, ?5, ?6, NULL, ?7, ?8)",
            params![
                features.key,
                policy,
                features.size,
                features.hit_count,
                features.idle_hours,
                features.compile_time_ms,
                shadow.map(|(name, _)| name),
                shadow.map(|(_, would)| would),
            ],
        );
        if let Err(e) = result {
            tracing::debug!("gc: could not record tombstone: {e}");
        }
    }

    /// Stamp `shadow`'s verdict on the tombstones a walk recorded without
    /// one. Best-effort, as [`Self::record_tombstone`].
    fn stamp_shadow_verdicts(
        &self,
        shadow: &ShadowSelection,
        policy: &str,
        tombstones: &[&crate::eviction::EntryFeatures],
    ) {
        let result = (|| -> rusqlite::Result<()> {
            let db = self.db();
            let tx = db.unchecked_transaction()?;
            {
                let mut update = tx.prepare(
                    "UPDATE eviction_tombstones SET shadow_policy = ?2, shadow_would_evict = ?3
                     WHERE cache_key = ?1 AND policy = ?4 AND shadow_policy IS NULL",
                )?;
                for f in tombstones {
                    update.execute(params![
                        f.key,
                        shadow.policy,
                        shadow.victims.contains(f.key.as_str()),
                        policy,
                    ])?;
                }
            }
            tx.commit()
        })();
        if let Err(e) = result {
            tracing::debug!("gc: could not stamp the shadow's verdicts: {e}");
        }
    }

    /// The shadow of a walk that had no byte budget up front (a disk recovery
    /// pass, a size sweep on a short disk): ranked now for the bytes the walk
    /// removed (by the measure [`crate::eviction::would_evict_for_budget`]
    /// sums), it stamps the walk's tombstones with its verdict and records
    /// its own victims the walk left. A victim of the shadow the walk never
    /// probed is probed now, so one a live file holds whole (removing it
    /// would be refused under either policy) is not counted as the shadow's.
    #[allow(clippy::too_many_arguments)]
    fn record_late_shadow(
        &self,
        late: &dyn Fn(u64) -> ShadowSelection,
        tombstones: &[&crate::eviction::EntryFeatures],
        policy: &str,
        swept_at: Option<&str>,
        evicted: &std::collections::HashSet<&str>,
        by_key: &std::collections::HashMap<&str, &crate::eviction::EntryFeatures>,
        durable_upload_keys: &std::collections::HashSet<String>,
        held: &HeldByLiveFiles,
        probed: &std::collections::HashSet<&str>,
        refused_late: &std::collections::HashSet<&str>,
    ) {
        if tombstones.is_empty() {
            return;
        }
        let started = std::time::Instant::now();
        let budget: u64 = tombstones
            .iter()
            .map(|f| f.reclaimable_bytes.unwrap_or(f.size).max(0) as u64)
            .sum();
        let shadow = late(budget);
        let agreed = tombstones
            .iter()
            .filter(|f| shadow.victims.contains(f.key.as_str()))
            .count();
        self.stamp_shadow_verdicts(&shadow, policy, tombstones);
        let mut refused: std::collections::HashMap<String, u64> = held.refused.clone();
        refused.extend(refused_late.iter().map(|key| ((*key).to_owned(), 0)));
        let unprobed: Vec<&str> = shadow
            .victims
            .iter()
            .map(String::as_str)
            .filter(|key| {
                !evicted.contains(key) && !probed.contains(key) && !refused.contains_key(*key)
            })
            .collect();
        match self.held_by_live_files(unprobed.iter().copied()) {
            Ok(found) => refused.extend(found.refused),
            Err(e) => {
                // Without it the shadow's own victims cannot be told from
                // entries no policy could remove: leave them unrecorded.
                tracing::warn!("gc: probing the shadow's victims failed: {e:#}");
                return;
            }
        }
        let kept = shadow_only_victims(&shadow, evicted, by_key, durable_upload_keys, &refused);
        if let Some(swept_at) = swept_at {
            self.record_shadow_victims(shadow.policy, swept_at, &kept);
        }
        tracing::info!(
            shadow = shadow.policy,
            evicted = tombstones.len(),
            budget_bytes = budget,
            shadow_agreed = agreed,
            shadow_only = kept.len(),
            probed_after = unprobed.len(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "gc: shadow of a walk without a byte budget (#594)"
        );
    }

    /// Record the entries the shadow policy would have evicted in this sweep
    /// that the live one kept (kunobi-ninja/kache#594). A key already
    /// recorded keeps its first sweep. Best-effort, like
    /// [`Self::record_tombstone`].
    fn record_shadow_victims(
        &self,
        policy: &str,
        swept_at: &str,
        victims: &[&crate::eviction::EntryFeatures],
    ) {
        if victims.is_empty() {
            return;
        }
        let result = (|| -> rusqlite::Result<()> {
            let db = self.db();
            let tx = db.unchecked_transaction()?;
            {
                let mut insert = tx.prepare(
                    // A key keeps its first sweep under one shadow; a row of
                    // an earlier shadow gives way to this one's.
                    "INSERT INTO shadow_victims
                        (cache_key, swept_at, shadow_policy, size, hit_count, compile_time_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(cache_key) DO UPDATE SET
                        swept_at = excluded.swept_at,
                        shadow_policy = excluded.shadow_policy,
                        size = excluded.size,
                        hit_count = excluded.hit_count,
                        compile_time_ms = excluded.compile_time_ms
                     WHERE shadow_victims.shadow_policy <> excluded.shadow_policy",
                )?;
                for victim in victims {
                    insert.execute(params![
                        victim.key,
                        swept_at,
                        policy,
                        victim.size,
                        victim.hit_count,
                        victim.compile_time_ms,
                    ])?;
                }
            }
            tx.commit()
        })();
        if let Err(e) = result {
            tracing::debug!("gc: could not record shadow victims: {e}");
        }
    }

    /// What each policy's evictions cost in later recompilation, over the
    /// sweeps both sides were recorded for (kunobi-ninja/kache#594).
    ///
    /// The live side is every shadowed tombstone since the first recorded
    /// shadow victim. The shadow side is the tombstones it agreed with plus
    /// its own victims the live policy kept; a key it took earlier is not
    /// counted again when the live policy evicts it later. A shadow victim
    /// was demanded when its hit count rose after the sweep, on the entry or
    /// on its later tombstone, or when its tombstone saw a request. Rows of
    /// unknown cost are left out, as in [`Self::shadow_demand_split`].
    pub fn shadow_counterfactual(&self) -> Result<ShadowCounterfactual> {
        let row = self.db().query_row(
            "WITH since AS (SELECT MIN(swept_at) AS t FROM shadow_victims WHERE shadow_policy = ?1),
             live AS (
                SELECT * FROM eviction_tombstones
                 WHERE shadow_policy = ?1 AND compile_time_ms > 0
                   AND evicted_at >= (SELECT t FROM since)
             ),
             own AS (
                SELECT sv.size, sv.compile_time_ms,
                       (COALESCE(e.hit_count, 0) > sv.hit_count
                        OR COALESCE(t.hit_count, 0) > sv.hit_count
                        OR t.demanded_at IS NOT NULL) AS demanded
                  FROM shadow_victims sv
                  LEFT JOIN entries e ON e.cache_key = sv.cache_key
                  LEFT JOIN eviction_tombstones t
                         ON t.cache_key = sv.cache_key AND t.evicted_at >= sv.swept_at
                 WHERE sv.shadow_policy = ?1 AND sv.compile_time_ms > 0
             )
             SELECT
                (SELECT COUNT(*) FROM live),
                (SELECT COALESCE(SUM(size), 0) FROM live),
                (SELECT COALESCE(SUM(compile_time_ms), 0) FROM live WHERE demanded_at IS NOT NULL),
                (SELECT COUNT(*) FROM live
                  WHERE shadow_would_evict = 1
                    AND cache_key NOT IN (SELECT cache_key FROM shadow_victims WHERE shadow_policy = ?1))
                  + (SELECT COUNT(*) FROM own),
                (SELECT COALESCE(SUM(size), 0) FROM live
                  WHERE shadow_would_evict = 1
                    AND cache_key NOT IN (SELECT cache_key FROM shadow_victims WHERE shadow_policy = ?1))
                  + (SELECT COALESCE(SUM(size), 0) FROM own),
                (SELECT COALESCE(SUM(compile_time_ms), 0) FROM live
                  WHERE shadow_would_evict = 1 AND demanded_at IS NOT NULL
                    AND cache_key NOT IN (SELECT cache_key FROM shadow_victims WHERE shadow_policy = ?1))
                  + (SELECT COALESCE(SUM(compile_time_ms), 0) FROM own WHERE demanded)",
            [crate::eviction::SHADOW_POLICY],
            |row| {
                let count = |i: usize| row.get::<_, i64>(i).map(|v| v.max(0) as u64);
                Ok(ShadowCounterfactual {
                    live: PolicyCost {
                        evicted: count(0)?,
                        bytes: count(1)?,
                        demanded_compile_time_ms: count(2)?,
                    },
                    shadow: PolicyCost {
                        evicted: count(3)?,
                        bytes: count(4)?,
                        demanded_compile_time_ms: count(5)?,
                    },
                })
            },
        )?;
        Ok(row)
    }

    /// Fixed-horizon observations from the latest live tombstone and first
    /// shadow-only decision per key. Does not change eviction or access state.
    pub fn eviction_horizon_evidence(
        &self,
        as_of_unix_secs: i64,
        horizon_secs: u64,
    ) -> Result<crate::EvictionHorizonEvidence> {
        crate::eviction_evidence::read(&self.db(), as_of_unix_secs, horizon_secs)
    }

    /// Note that a key was requested after being evicted — the observation the
    /// live store cannot provide, since the entries it evicted are precisely
    /// the ones missing from it (kunobi-ninja/kache#594).
    ///
    /// Sits on the cache-miss path, so the common case (a key that was never
    /// cached at all) must stay read-only: the existence probe is a primary-key
    /// lookup, and only a hit on a not-yet-demanded tombstone takes the write.
    /// Only the *first* demand is recorded — that is the interval the reuse
    /// question is about.
    fn note_tombstone_demand(&self, cache_key: &str) {
        let pending: Result<i64, _> = self.db().query_row(
            "SELECT EXISTS(SELECT 1 FROM eviction_tombstones
                           WHERE cache_key = ?1 AND demanded_at IS NULL)",
            params![cache_key],
            |row| row.get(0),
        );
        if !matches!(pending, Ok(1)) {
            return;
        }
        let updated = self.db().execute(
            "UPDATE eviction_tombstones SET demanded_at = datetime('now')
             WHERE cache_key = ?1 AND demanded_at IS NULL",
            params![cache_key],
        );
        match updated {
            Ok(_) => tracing::debug!(
                cache_key = &cache_key[..16.min(cache_key.len())],
                "gc: evicted entry was demanded again"
            ),
            Err(e) => tracing::debug!("gc: could not record tombstone demand: {e}"),
        }
    }

    /// Drop tombstones older than `keep_days`, bounding the table.
    ///
    /// Run from the GC sweep. A tombstone's value is the demand signal in the
    /// window after eviction; past that it is only taking up space.
    ///
    /// Neither table has an SQL index on its stamp, so finding the old rows
    /// reads the whole table. That read runs outside a write transaction,
    /// and the rows then go by key, a short transaction at a time
    /// ([`PRUNE_LOCK_HOLD`]), each after the write lock was left free for
    /// [`PRUNE_LOCK_GAP`], so puts get the lock while a long prune runs.
    pub fn prune_tombstones(&self, keep_days: u64) -> Result<usize> {
        self.refuse_write("prune tombstones")?;
        let cutoff = format!("-{keep_days} days");
        let removed = self.prune_rows_older_than("eviction_tombstones", "evicted_at", &cutoff)?;
        self.prune_rows_older_than("shadow_victims", "swept_at", &cutoff)?;
        Ok(removed)
    }

    /// Delete the rows of `table` whose `stamp` is older than `cutoff` (an
    /// SQLite date modifier). One `DELETE ... WHERE stamp < ...` held the
    /// write lock for its whole scan of 1.3 million tombstones: 10-12 s on a
    /// quiet copy of the build machine's index with a cold page cache, 32-57 s
    /// under load, and every store queued behind it failed (KACHE-NEXT103).
    fn prune_rows_older_than(&self, table: &str, stamp: &str, cutoff: &str) -> Result<usize> {
        let keys = self.keys_older_than(table, stamp, cutoff)?;
        self.delete_old_rows_by_key(table, stamp, &keys, cutoff)
    }

    /// The keys of `table` whose `stamp` is older than `cutoff`, read
    /// without the write lock.
    fn keys_older_than(&self, table: &str, stamp: &str, cutoff: &str) -> Result<Vec<String>> {
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT cache_key FROM {table} WHERE {stamp} < datetime('now', ?1)"
        ))?;
        let keys = stmt
            .query_map(params![cutoff], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(keys)
    }

    /// Delete `keys` from `table`, each only while its `stamp` is still older
    /// than `cutoff`: a key evicted again since the read has a fresh row,
    /// which stays. Leaves the write lock free for [`PRUNE_LOCK_GAP`] before
    /// each transaction and commits after [`PRUNE_LOCK_HOLD`]; the index
    /// connection goes back to the pool between transactions.
    fn delete_old_rows_by_key(
        &self,
        table: &str,
        stamp: &str,
        keys: &[String],
        cutoff: &str,
    ) -> Result<usize> {
        let delete =
            format!("DELETE FROM {table} WHERE cache_key = ?1 AND {stamp} < datetime('now', ?2)");
        let mut removed = 0;
        let mut keys = keys.iter().peekable();
        while keys.peek().is_some() {
            std::thread::sleep(PRUNE_LOCK_GAP);
            let db = self.db();
            let tx = begin_write_waiting(&db, "pruning tombstones")?;
            let started = std::time::Instant::now();
            {
                let mut stmt = tx.prepare_cached(&delete)?;
                for key in keys.by_ref() {
                    removed += stmt.execute(params![key, cutoff])?;
                    if started.elapsed() >= PRUNE_LOCK_HOLD {
                        break;
                    }
                }
            }
            tx.commit()?;
        }
        Ok(removed)
    }

    /// `(tracked, demanded)` — how many evictions are being observed, and how
    /// many of those keys were later asked for again.
    ///
    /// The ratio is the headline number for #594: a high rate means eviction is
    /// discarding entries the build still wants.
    pub fn tombstone_stats(&self) -> Result<(usize, usize)> {
        let row = self.db().query_row(
            "SELECT COUNT(*), COUNT(demanded_at) FROM eviction_tombstones",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )?;
        Ok((row.0.max(0) as usize, row.1.max(0) as usize))
    }

    /// Post-eviction demand split by the shadow policy's verdict
    /// (kunobi-ninja/kache#594): of the entries the live policy evicted, how
    /// often was each cohort — "shadow agreed" vs "shadow would have kept" —
    /// later asked for again? A markedly higher demand rate on the
    /// would-have-kept cohort flags live-policy mistakes the shadow avoids.
    /// Both cohorts come from the same evicted population, so the comparison
    /// avoids the inventory-value circularity the issue warns about.
    ///
    /// This is a **live-victim diagnostic**, not flip evidence on its own:
    /// the shadow's own victims that the live policy KEPT are invisible here
    /// (their reuse shows up only as ordinary hits), rates are right-censored
    /// by tombstone age, and a flip decision needs the cost-weighted
    /// objective, not raw demand counts. Rows whose `compile_time_ms` is
    /// still 0 are recorded but excluded from the headline numbers: the
    /// density shadow ranks unknown-cost entries as worthless by
    /// construction, and freshness correlates with not-yet-backfilled, so
    /// counting them would bias the kept cohort with young, high-demand
    /// keys.
    pub fn shadow_demand_split(&self) -> Result<ShadowDemandSplit> {
        let row = self.db().query_row(
            "SELECT
                COUNT(CASE WHEN shadow_would_evict = 1 THEN 1 END),
                COUNT(CASE WHEN shadow_would_evict = 1 AND demanded_at IS NOT NULL THEN 1 END),
                COUNT(CASE WHEN shadow_would_evict = 0 THEN 1 END),
                COUNT(CASE WHEN shadow_would_evict = 0 AND demanded_at IS NOT NULL THEN 1 END)
             FROM eviction_tombstones
             WHERE shadow_policy = ?1 AND compile_time_ms > 0",
            [crate::eviction::SHADOW_POLICY],
            |row| {
                Ok(ShadowDemandSplit {
                    agreed: row.get::<_, i64>(0)?.max(0) as usize,
                    agreed_demanded: row.get::<_, i64>(1)?.max(0) as usize,
                    shadow_kept: row.get::<_, i64>(2)?.max(0) as usize,
                    shadow_kept_demanded: row.get::<_, i64>(3)?.max(0) as usize,
                })
            },
        )?;
        Ok(row)
    }

    /// Remove a single cache entry (files + DB record).
    ///
    /// The entry row, its blob refcounts, **and** the unlink of any blob whose
    /// last reference is gone all happen inside one transaction. Because a blob
    /// file is only ever mutated while holding the SQLite write lock (here, and
    /// in `put`/`import`'s materialize step), the unlink can't race a concurrent
    /// adopter: either we run first (the adopter re-materializes the file under
    /// the same lock) or it runs first (our decrement won't reach zero).
    pub fn remove_entry(&self, cache_key: &str) -> Result<()> {
        self.remove_entry_guarded(cache_key, None).map(|_| ())
    }

    /// Like [`remove_entry`](Self::remove_entry), but when `skip_if_idle_lt` is
    /// `Some(grace)` the removal is abandoned — returning `Ok(false)` without
    /// touching the DB or any blob — if the entry was last accessed within
    /// `grace` of now.
    ///
    /// This is the active-pin guard for eviction (kunobi-ninja/kache#326, #182):
    /// a cache hit bumps `last_accessed` (`get`, store.rs) right before the
    /// wrapper hardlinks the entry's blobs into the build, so a "recently
    /// accessed" entry is one a live build may be **mid-restore** on. The
    /// recency check runs INSIDE the same write-locked transaction that unlinks
    /// the blobs, so it serializes against that `last_accessed` bump: either the
    /// bump commits first (and we skip the eviction), or we delete first (and
    /// the racing restore reads a now-gone blob → ENOENT → clean recompile,
    /// never a false hit). Returns [`GuardedRemoval::Reclaimed`] when this
    /// call removed the entry, with the *physical* bytes and blob files
    /// actually reclaimed — zero when every blob is still referenced by
    /// another entry (#608).
    ///
    /// `None` (the plain `remove_entry` path) always removes — explicit purge /
    /// `doctor` must not be blocked by recency or by external clones.
    ///
    /// Concurrent same-key *publication* is guarded too (#670): the entry's
    /// references are decremented only if `meta.json` is byte-identical, under
    /// the write transaction, to what was read before it — a republication in
    /// between rolls the removal back — and a remover that deleted no row
    /// never touches the entry directory, since a fresh `meta.json` there may
    /// belong to a publisher whose row registration has not committed yet.
    fn remove_entry_guarded(
        &self,
        cache_key: &str,
        skip_if_idle_lt: Option<Duration>,
    ) -> Result<GuardedRemoval> {
        self.remove_entry_guarded_with_hook(cache_key, skip_if_idle_lt, || {})
    }

    /// [`Self::remove_entry_guarded`] with a test seam: `after_meta_read` runs
    /// between the pre-transaction `meta.json` read and the write transaction,
    /// which is exactly the window the #670 republication guard defends.
    fn remove_entry_guarded_with_hook(
        &self,
        cache_key: &str,
        skip_if_idle_lt: Option<Duration>,
        after_meta_read: impl FnOnce(),
    ) -> Result<GuardedRemoval> {
        self.remove_entry_guarded_with_hooks(cache_key, skip_if_idle_lt, after_meta_read, || {})
    }

    /// [`Self::remove_entry_guarded_with_hook`] with a second seam:
    /// `before_dir_cleanup` runs inside the cleanup transaction — after the
    /// logical removal has committed, holding the write lock, immediately
    /// before the republication check and directory removal. That is the
    /// residual #670 window where a publisher's fresh `meta.json` used to be
    /// deleted out from under its registration.
    fn remove_entry_guarded_with_hooks(
        &self,
        cache_key: &str,
        skip_if_idle_lt: Option<Duration>,
        after_meta_read: impl FnOnce(),
        before_dir_cleanup: impl FnOnce(),
    ) -> Result<GuardedRemoval> {
        self.remove_entry_guarded_with_all_hooks(
            cache_key,
            skip_if_idle_lt,
            after_meta_read,
            || {},
            before_dir_cleanup,
        )
    }

    /// [`Self::remove_entry_guarded_with_hooks`] with a third seam:
    /// `after_logical_commit` runs once the row's removal has committed and
    /// before the cleanup pass asks for the write lock again.
    fn remove_entry_guarded_with_all_hooks(
        &self,
        cache_key: &str,
        skip_if_idle_lt: Option<Duration>,
        after_meta_read: impl FnOnce(),
        after_logical_commit: impl FnOnce(),
        before_dir_cleanup: impl FnOnce(),
    ) -> Result<GuardedRemoval> {
        self.refuse_write("remove an entry")?;
        // Boxed so the republication-retry loop below stays non-generic; the
        // production closures are zero-sized, so no allocation happens.
        let mut after_meta_read: Option<Box<dyn FnOnce() + '_>> = Some(Box::new(after_meta_read));
        let mut after_logical_commit: Option<Box<dyn FnOnce() + '_>> =
            Some(Box::new(after_logical_commit));
        let mut before_dir_cleanup: Option<Box<dyn FnOnce() + '_>> =
            Some(Box::new(before_dir_cleanup));
        loop {
            match self.remove_entry_attempt(
                cache_key,
                skip_if_idle_lt,
                after_meta_read.take(),
                after_logical_commit.take(),
                before_dir_cleanup.take(),
            )? {
                RemovalAttempt::Done(Some(reclaim)) => {
                    return Ok(GuardedRemoval::Reclaimed(reclaim));
                }
                RemovalAttempt::Done(None) => return Ok(GuardedRemoval::Skipped),
                RemovalAttempt::Unreclaimable => return Ok(GuardedRemoval::Unreclaimable),
                // A republication landed while this attempt waited out a
                // concurrent removal: the row belongs to a fresh generation
                // whose meta is back. The caller asked to remove whatever is
                // currently published, so run again against the new
                // generation. Each pass requires another full republication
                // inside the window, so this cannot spin on its own.
                RemovalAttempt::Republished => {}
            }
        }
    }

    /// Each blob reference `cache_key`'s `entry_blobs` mapping records, one
    /// hash per reference, as `meta.files` would list them. Empty for an
    /// entry never mapped (a legacy entry not yet backfilled).
    fn mapped_blob_references(&self, cache_key: &str) -> Result<Vec<String>> {
        let db = self.db();
        let mut stmt =
            db.prepare_cached("SELECT hash, refs FROM entry_blobs WHERE cache_key = ?1")?;
        let rows = stmt
            .query_map(params![cache_key], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .flat_map(|(hash, refs)| std::iter::repeat_n(hash, refs.max(0) as usize))
            .collect())
    }

    fn remove_entry_attempt(
        &self,
        cache_key: &str,
        skip_if_idle_lt: Option<Duration>,
        after_meta_read: Option<Box<dyn FnOnce() + '_>>,
        after_logical_commit: Option<Box<dyn FnOnce() + '_>>,
        before_dir_cleanup: Option<Box<dyn FnOnce() + '_>>,
    ) -> Result<RemovalAttempt> {
        let entry_dir = self.entry_dir(cache_key);
        let meta_path = entry_dir.join("meta.json");

        // Load the blob hashes this entry references. If `meta.json` can't be
        // parsed (a crash can leave it zero-filled) or is settled missing, the
        // index's `entry_blobs` mapping still names every reference the entry
        // holds, and the removal releases those. Without a mapping we CANNOT know
        // which blobs to decrement — deleting the entry row anyway permanently
        // orphans those refcounts (the blobs keep their DB row and evade
        // size-based eviction forever). Refuse the removal so a corrupt entry
        // never silently leaks (#276); callers (GC / purge / `doctor
        // --repair`) log and move on, and the entry stays accounted-for until
        // a fresh `put` (INSERT OR REPLACE) overwrites it.
        let meta_content: MetaAtRemoval;
        let hashes: Vec<String> = match fs::read_to_string(&meta_path) {
            Ok(content) => {
                let hashes = match serde_json::from_str::<EntryMeta>(&content) {
                    Ok(meta) => meta.files.iter().map(|f| f.hash.clone()).collect(),
                    Err(parse_error) => {
                        let mapped = self.mapped_blob_references(cache_key)?;
                        if mapped.is_empty() {
                            return Err(parse_error).with_context(|| {
                                format!(
                                    "entry {cache_key}: meta.json unparseable — refusing \
                                     removal so blob refcounts are not leaked (#276)"
                                )
                            });
                        }
                        tracing::warn!(
                            "entry {cache_key}: meta.json unparseable ({parse_error}); \
                             releasing the {} blob references its index mapping names",
                            mapped.len()
                        );
                        mapped
                    }
                };
                meta_content = MetaAtRemoval::Content(content);
                hashes
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || crate::atomic::is_transient_rename_error(&e) =>
            {
                // No readable meta.json. A same-key operation may be
                // mid-flight: a publisher materializes meta inside its
                // registration transaction, and a removal's cleanup pass runs
                // in its own locked transaction (#670) — so "meta missing, row
                // present" can be a healthy transient, not only the
                // stranded-entry shape. Bounce off the write lock — the no-op
                // write statement waits (busy_timeout) until any in-flight
                // writer commits or rolls back — then judge the settled state.
                // Both the row and the meta are checked while the lock is
                // still held: after dropping it another writer could move the
                // pairing again and a healthy already-absent state would
                // misreport as #276 corruption.
                //
                // A concurrent remover that already unlinked this meta.json
                // arrives here too. On Unix that read returns NotFound; on
                // Windows the name lingers delete-pending and the read fails
                // with ERROR_ACCESS_DENIED instead, which used to fall through
                // to the unreadable-meta arm and report #276 corruption for two
                // healthy removers. Both shapes mean the same thing — someone
                // else is mid-operation — so both settle on the write lock
                // rather than on a sleep.
                let db = self.db();
                let tx = db.unchecked_transaction()?;
                tx.execute("UPDATE entries SET cache_key = cache_key WHERE 1 = 0", [])?;
                let row_exists: i64 = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM entries WHERE cache_key = ?1)",
                    params![cache_key],
                    |row| row.get(0),
                )?;
                if row_exists == 0 {
                    // The concurrent removal won (or the key never existed);
                    // nothing left to remove, and the meta's state cannot
                    // change that — so decide before probing it, which on
                    // Windows may still be delete-pending and unstattable.
                    return Ok(RemovalAttempt::Done(None));
                }
                // fs::metadata, not Path::exists: exists() swallows every
                // error as false, and a permission failure must refuse like
                // the unreadable-meta arm below, not report already-absent.
                let meta_is_back = match fs::metadata(&meta_path) {
                    Ok(_) => true,
                    Err(e) => {
                        if e.kind() != std::io::ErrorKind::NotFound {
                            return Err(e).with_context(|| {
                                format!(
                                    "entry {cache_key}: checking republished meta.json — \
                                     refusing removal so blob refcounts are not leaked (#276)"
                                )
                            });
                        }
                        false
                    }
                };
                drop(tx);
                if meta_is_back {
                    // A republication landed while we waited: the row belongs
                    // to a fresh generation whose meta is back. The caller
                    // asked to remove whatever is currently published, so
                    // retry against the new generation. Each retry requires
                    // another full republication in the window, so this
                    // cannot spin on its own.
                    return Ok(RemovalAttempt::Republished);
                }
                // Settled: a row with no meta.json. Its mapping names its
                // references; without one its blob list is unknown and
                // deleting the row would leak the refcounts — refuse, so a
                // corrupt entry never silently leaks (#276).
                let mapped = self.mapped_blob_references(cache_key)?;
                if mapped.is_empty() {
                    anyhow::bail!(
                        "entry {cache_key}: meta.json missing but DB row present — refusing \
                         removal so blob refcounts are not leaked (#276)"
                    );
                }
                tracing::warn!(
                    "entry {cache_key}: meta.json missing; releasing the {} blob references \
                     its index mapping names",
                    mapped.len()
                );
                meta_content = MetaAtRemoval::Absent;
                mapped
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!(
                        "entry {cache_key}: reading meta.json — refusing removal so blob \
                         refcounts are not leaked (#276)"
                    )
                });
            }
        };

        if let Some(hook) = after_meta_read {
            hook();
        }

        // Eviction only: refuse to drop an entry whose last-ref blobs are all
        // still cloned into a worktree (kunobi-ninja/kache#725). Unlinking
        // those names frees no disk and destroys a still-usable hit. An entry
        // that also holds the last reference to a blob nothing else keeps is
        // removed: refusing it would strand those bytes, and a size sweep
        // over its budget would find nothing to evict.
        // Explicit `remove_entry` (purge / doctor) passes `skip_if_idle_lt =
        // None` and still unlinks. The filesystem probe runs before the write
        // lock is taken: the lock does not stop a restore from linking a
        // blob, so probing under it adds no safety and keeps builds waiting.
        let probed_blobs: Vec<(&str, i64, bool)> = if skip_if_idle_lt.is_some()
            && !self.config.gc_evict_shared
        {
            let mut refs: std::collections::HashMap<&str, i64> = std::collections::HashMap::new();
            for hash in &hashes {
                *refs.entry(hash.as_str()).or_insert(0) += 1;
            }
            let probed: Vec<(&str, i64, bool)> = refs
                .into_iter()
                .map(|(hash, refs)| {
                    let retained =
                        crate::filesystem::blob_has_external_retainer(&self.blob_path(hash));
                    (hash, refs, retained)
                })
                .collect();
            if probed.iter().any(|(_, _, retained)| *retained) {
                probed
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };

        // IMMEDIATE takes the write lock before the first read. A DEFERRED
        // transaction would read first and upgrade to a writer at the DELETE,
        // and SQLite fails that upgrade at once with SQLITE_BUSY (or
        // SQLITE_BUSY_SNAPSHOT) without calling the busy handler. A build
        // writing to the index at that moment then made the sweep skip the
        // entry instead of waiting a few milliseconds for it.
        let db = self.db();
        let tx =
            rusqlite::Transaction::new_unchecked(&db, rusqlite::TransactionBehavior::Immediate)?;
        let locked_at = std::time::Instant::now();

        // Active-pin guard (kunobi-ninja/kache#326, #182): bail out — under
        // the write lock, before any decrement or unlink — if the entry was
        // accessed within the grace window. Serializes against `get`'s
        // `last_accessed` bump so an in-flight restore is never deleted out
        // from under itself. Dropping `tx` here rolls back (nothing ran yet).
        if let Some(grace) = skip_if_idle_lt {
            let recently_accessed: i64 = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM entries \
                     WHERE cache_key = ?1 AND last_accessed >= datetime('now', ?2))",
                params![cache_key, format!("-{} seconds", grace.as_secs())],
                |row| row.get(0),
            )?;
            // A stamp taken and not yet written pins the entry the same way.
            if recently_accessed != 0
                || self
                    .pending_pins
                    .as_ref()
                    .is_some_and(|pending| pending(cache_key))
            {
                return Ok(RemovalAttempt::Done(None));
            }
        }

        // Which last references this entry holds needs the lock: the removal
        // is refused only when every one of them is retained outside.
        if !probed_blobs.is_empty() {
            let mut refs_and_size =
                tx.prepare_cached("SELECT refcount, size FROM blobs WHERE hash = ?1")?;
            let mut only_retained = false;
            for (hash, refs, retained) in probed_blobs {
                let Some((rc, size)) = refs_and_size
                    .query_row([hash], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                    })
                    .optional()?
                else {
                    continue;
                };
                if holds_last_reference(rc, refs) {
                    if !retained && size > 0 {
                        only_retained = false;
                        break;
                    }
                    only_retained |= retained;
                }
            }
            if only_retained {
                return Ok(RemovalAttempt::Unreclaimable);
            }
        }

        // Delete the entry row first. If rows_affected is 0, another remover
        // already released this entry's references; we skip the decrements so
        // two removers can never double-decrement a shared blob's refcount
        // and unlink a blob a live entry still points at (#510). This gate —
        // not `gc.lock` — is what makes concurrent removal safe; the lock is
        // defence in depth for bulk sweeps.
        let rows_affected = tx.execute(
            "DELETE FROM entries WHERE cache_key = ?1",
            params![cache_key],
        )?;

        // A remover that deleted no row releases nothing and must not touch
        // the directory either (#670): a fresh `meta.json` there may belong
        // to a publisher whose registration has not committed yet. Reporting
        // `None` also keeps callers (eviction stats, tombstones) from
        // double-counting one entry as two removals (#510).
        if rows_affected == 0 {
            return Ok(RemovalAttempt::Done(None));
        }

        // Republication guard (#670): the row just deleted may belong to a
        // NEWER publication than the meta.json this removal read its hash
        // list from — decrementing the old hashes against the new row's
        // refcounts corrupts the store. `put` materializes meta.json inside
        // its own registration transaction, so under the write lock this
        // transaction holds the pairing cannot move: any difference means a
        // republication won, and the removal rolls back untouched. A
        // meta.json that vanished or went corrupt in the window takes the
        // same rollback; the NEXT removal attempt reports it properly
        // through the #276 guards above.
        let still_ours = match (fs::read_to_string(&meta_path), &meta_content) {
            (Ok(now), MetaAtRemoval::Content(read)) => now == *read,
            (Err(e), MetaAtRemoval::Absent) => e.kind() == std::io::ErrorKind::NotFound,
            _ => false,
        };
        if !still_ours {
            return Ok(RemovalAttempt::Done(None));
        }
        // A mapping nobody counted must not spend another entry's reference
        // and unlink a blob that entry still serves from. The loop below
        // subtracts one per file meta.json lists.
        let mut releases: std::collections::BTreeMap<&str, i64> = std::collections::BTreeMap::new();
        for hash in &hashes {
            *releases.entry(hash.as_str()).or_insert(0) += 1;
        }
        floor_blob_refs_before_release(&tx, cache_key, releases)?;
        tx.execute(
            "DELETE FROM entry_blobs WHERE cache_key = ?1",
            params![cache_key],
        )?;
        // Decrement in the DB but defer every physical unlink to the cleanup
        // pass after commit: while this transaction can still roll back, the
        // blob files its refcounts describe must remain on disk.
        let mut reclaim = RemovalReclaim::default();
        let mut unlink = Vec::new();
        for hash in &hashes {
            tx.execute(
                "UPDATE blobs SET refcount = refcount - 1 WHERE hash = ?1",
                params![hash],
            )?;
            let row: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT refcount, size FROM blobs WHERE hash = ?1",
                    params![hash],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .ok();
            if let Some((rc, size)) = row
                && rc <= 0
            {
                tx.execute("DELETE FROM blobs WHERE hash = ?1", params![hash])?;
                unlink.push((hash.clone(), size));
            }
        }

        // Commit the LOGICAL removal before touching the filesystem (#670).
        // SQLite can roll back SQL; it cannot restore a deleted meta.json or
        // an unlinked blob — so any structure that deletes files inside this
        // transaction turns a crash or commit failure after the deletions
        // into a committed row whose artifacts are gone, the exact phantom
        // this function exists to prevent. Committing first inverts every
        // crash window into the recoverable direction: a crash from here on
        // leaves at worst an unindexed directory (a later put or index
        // rebuild reclaims it) or orphaned blob files (the orphan sweep
        // reclaims those), never a live row without its files.
        tx.commit()?;
        let first_hold = locked_at.elapsed();

        if let Some(hook) = after_logical_commit {
            hook();
        }

        // Cleanup pass: a second short transaction whose only purpose is the
        // write lock. Serializing the filesystem deletions against same-key
        // writers is what closes the original #670 window — an unlocked
        // cleanup could delete a meta.json that a publisher materialized
        // (inside its own registration transaction) between our commit above
        // and this pass.
        //
        // The row is gone from here on, so nothing else removes the entry's
        // directory or the blobs it held last, and no size counts them. The
        // pass therefore waits for the lock as a registration does instead
        // of giving up after one busy timeout: a sweep on a busy index used
        // to log "skipping eviction ... database is locked" here and leave
        // both on disk.
        let db = self.db();
        let cleanup_tx = begin_write_waiting(&db, "removing an evicted entry's files")
            .with_context(|| {
                format!(
                    "entry {cache_key}: removed from the index, but its directory and \
                     unreferenced blobs stay on disk"
                )
            })?;
        let cleanup_locked_at = std::time::Instant::now();

        if let Some(hook) = before_dir_cleanup {
            hook();
        }

        // A publisher may have republished this key between the commit above
        // and this lock. The directory then belongs to the new generation:
        // leave it untouched. Its blob adoption also re-inserted any of our
        // zero-ref rows it needed, which the per-blob guard below observes.
        let republished: i64 = cleanup_tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM entries WHERE cache_key = ?1)",
            params![cache_key],
            |row| row.get(0),
        )?;

        // What the pass takes out of the store's names, removed from disk once
        // the lock is free again (see [`EvictedTrash`]).
        let mut trash = EvictedTrash::new(&self.config.store_dir());
        if republished == 0 && !trash.take(&entry_dir) {
            // Remove the entry directory (just meta.json in new format, may
            // have artifacts in legacy entries). Windows can surface external
            // interference as delete-pending errors (sharing violations from
            // readers mid-hardlink), so on any error re-check whether the
            // directory is actually gone, with a brief bounded retry (worst
            // case 50ms of extra lock hold). A directory that persists past
            // the retries is a real failure (permissions, open handles): it
            // propagates (#510). The logical removal is already committed, so
            // the failure leaves only an unindexed directory — recoverable —
            // never a live row whose files are gone.
            if let Ok(entries) = fs::read_dir(&entry_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if let Ok(meta) = fs::metadata(&path) {
                        let mut perms = meta.permissions();
                        perms.set_readonly(false);
                        let _ = fs::set_permissions(&path, perms);
                    }
                }
            }
            let mut result = Ok(());
            for _ in 0..5 {
                result = match fs::remove_dir_all(&entry_dir) {
                    Ok(()) => Ok(()),
                    Err(e) => {
                        // Benign exactly when the directory is gone: NotFound
                        // is the Unix shape of losing the race, and Windows
                        // surfaces a competitor's in-flight delete as
                        // delete-pending errors instead.
                        if !entry_dir.exists() { Ok(()) } else { Err(e) }
                    }
                };
                if result.is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            result.with_context(|| format!("entry {cache_key}: removing entry directory"))?;
        }

        // Unlink dead blobs under the write lock so a concurrent adopter
        // can't commit a reference to a file we're deleting — re-checked
        // per blob, because a publisher that won the lock between our two
        // transactions may have re-inserted some of the rows the first
        // transaction deleted. Only bytes whose last reference went away are
        // physically freed — that, not the entry's logical size, is what
        // eviction budgets on (#608).
        for (hash, size) in unlink {
            let readopted: i64 = cleanup_tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM blobs WHERE hash = ?1)",
                params![hash],
                |row| row.get(0),
            )?;
            if readopted == 0 {
                let blob = self.blob_path(&hash);
                let disk =
                    crate::filesystem::blob_reclaimable_bytes(&blob).unwrap_or(size.max(0) as u64);
                if !trash.take(&blob) {
                    unlink_blob(&blob);
                }
                reclaim.freed_bytes += size.max(0) as u64;
                reclaim.disk_bytes_reclaimed += disk;
                reclaim.blobs_unlinked += 1;
            }
        }
        cleanup_tx.commit()?;
        let cleanup_hold = cleanup_locked_at.elapsed();
        reclaim.lock_held = first_hold.max(cleanup_hold);
        reclaim.lock_held_total = first_hold + cleanup_hold;
        trash.empty();

        // The key's lock file outlives its entry: nothing but the full GC's
        // capped sweep removed it, and evicted keys left nearly all of a
        // shared store's lock files without an entry. Remove it here by the
        // sweep's own rules, outside the index lock: only an idle file
        // (unclaimed for the sweep's grace), only while holding its lock,
        // only if it is still the file at the path. A claimant that opened
        // it before the unlink finds the path changed and reopens.
        if republished == 0 {
            let lock_path = self.entry_dir(cache_key).with_extension("lock");
            remove_stale_lock_file(
                &lock_path,
                KEY_LOCK_SWEEP_GRACE,
                std::time::SystemTime::now(),
                || {},
            );
        }
        Ok(RemovalAttempt::Done(Some(reclaim)))
    }

    /// Test-only: insert a bare committed entry row, for tests that stage a
    /// synthetic `meta.json` and need removal to own the directory (#670
    /// made directory cleanup conditional on owning the row).
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn insert_entry_row_for_test(&self, cache_key: &str) {
        self.db()
            .execute(
                "INSERT OR REPLACE INTO entries (cache_key, crate_name, size, committed) \
                 VALUES (?1, 'test', 1, 1)",
                params![cache_key],
            )
            .expect("test entry row insert");
    }

    /// Test-only: how long this connection waits for a lock held elsewhere.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_busy_timeout_for_test(&self, wait: Duration) {
        crate::index_turns::set_index_busy_wait(&self.db(), wait).unwrap();
        self.busy_wait.set(wait);
    }

    /// Test-only: backdate an entry's `last_accessed` (via a SQLite datetime
    /// modifier like `"-1 hour"`) so eviction tests can move an entry past the
    /// active-pin grace without sleeping (kunobi-ninja/kache#326).
    /// Test-only: make `cache_key`'s entry look stored by key version
    /// `version` (its row and its meta.json), as a key bridge finds it.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_key_schema_for_test(&self, cache_key: &str, version: u32) {
        self.db()
            .execute(
                "UPDATE entries SET key_schema = ?2 WHERE cache_key = ?1",
                params![cache_key, version],
            )
            .unwrap();
        let mut meta = self.stored_meta(cache_key).unwrap();
        meta.key_schema = version;
        fs::write(
            self.entry_dir(cache_key).join("meta.json"),
            serde_json::to_vec_pretty(&meta).unwrap(),
        )
        .unwrap();
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_last_accessed_for_test(&self, cache_key: &str, sql_modifier: &str) {
        self.db()
            .execute(
                "UPDATE entries SET last_accessed = datetime('now', ?2) WHERE cache_key = ?1",
                params![cache_key, sql_modifier],
            )
            .unwrap();
    }

    /// Test-only: delete a file that may share a blob's blocks (a `put`
    /// source, a stand-in target) and wait until the sweep's retainer check
    /// no longer sees it holding them.
    ///
    /// A reflinked ingest shares the source's blocks. XFS frees an unlinked
    /// inode's blocks in a background worker, so FIEMAP still reports the
    /// blob as a clone for a moment after the unlink, and a sweep in that
    /// window skips the entry as unreclaimable (kunobi-ninja/kache#1241).
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn remove_clone_for_test(&self, path: &Path) {
        let blob = self.blob_path(&crate::file_hash::hash_file(path).unwrap());
        fs::remove_file(path).unwrap();
        for _ in 0..2000 {
            if !crate::filesystem::blob_has_external_retainer(&blob) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!(
            "{} still shares blocks 10s after {} was removed",
            blob.display(),
            path.display()
        );
    }

    /// Clear the entire store, including retained corrupt index copies.
    /// Tracked target directories stay registered: they live outside the
    /// store, and `kache clean` finds them through the registry.
    ///
    /// Index rows drop first, in one transaction: once it commits no
    /// reader can begin a restore from a purged entry, and the
    /// filesystem wipe then runs against a store the index no longer
    /// references — a crash mid-wipe strands at worst orphan files for
    /// the sweep, never the pre-existing rows dangling over deleted
    /// blobs that the old wipe-then-delete order could leave.
    ///
    /// Publishers don't take `gc.lock`, so a put can still commit a
    /// fresh row while the wipe is deleting the files it just staged.
    /// The second row-deletion pass reduces that to the store's
    /// tolerated shapes: a row committed before the pass is dropped
    /// (its files become sweepable orphans), and one committed after it
    /// at worst lands stranded — the refuse-removal / miss / re-put
    /// path that already recovers it.
    pub fn clear(&self) -> Result<()> {
        self.refuse_write("clear the store")?;
        let drop_index_rows = || -> Result<()> {
            let db = self.db();
            let tx = db.unchecked_transaction()?;
            tx.execute("DELETE FROM entries", [])?;
            tx.execute("DELETE FROM entry_blobs", [])?;
            tx.execute("DELETE FROM blobs", [])?;
            tx.execute("DELETE FROM incremental_dirs", [])?;
            tx.commit()?;
            Ok(())
        };
        drop_index_rows()?;
        let store_dir = self.config.store_dir();
        if store_dir.exists() {
            // Make everything writable recursively, then remove all subdirs
            for entry in fs::read_dir(&store_dir)?.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    Self::make_writable_recursive(&path);
                    let _ = fs::remove_dir_all(&path);
                }
            }
        }
        drop_index_rows()?;
        remove_quarantined_index_files(&quarantined_index_files(&self.config.index_db_path())?)
    }

    /// Recursively make all files in a directory writable so they can be deleted.
    fn make_writable_recursive(dir: &Path) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    Self::make_writable_recursive(&path);
                } else if let Ok(meta) = fs::metadata(&path) {
                    let mut perms = meta.permissions();
                    perms.set_readonly(false);
                    let _ = fs::set_permissions(&path, perms);
                }
            }
        }
    }

    /// List all entries for display.
    pub fn list_entries(&self, sort_by: &str) -> Result<Vec<EntryInfo>> {
        let order_clause = match sort_by {
            "size" => "size DESC",
            "hits" => "hit_count DESC",
            "age" => "created_at ASC",
            _ => "crate_name ASC",
        };

        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT cache_key, crate_name, crate_type, profile, size, created_at, last_accessed, hit_count, content_hash FROM entries WHERE committed = 1 ORDER BY {order_clause}"
        ))?;

        let entries = stmt
            .query_map([], |row| {
                Ok(EntryInfo {
                    cache_key: row.get(0)?,
                    crate_name: row.get(1)?,
                    crate_type: row.get(2)?,
                    profile: row.get(3)?,
                    size: row.get::<_, i64>(4)? as u64,
                    created_at: row.get(5)?,
                    last_accessed: row.get(6)?,
                    hit_count: row.get::<_, i64>(7)? as u64,
                    content_hash: row.get(8)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(entries)
    }

    /// Migrate a single legacy entry's artifacts into the blob store.
    /// Returns `false`, touching nothing, when no committed row owns the key.
    ///
    /// An artifact beside meta.json is not proof of a legacy entry: a remote
    /// download extracts into the same directory before its import, and a
    /// daemon killed in that window leaves the same shape. Counting
    /// references for it strands them, because no entry, and so no eviction,
    /// ever gives them back.
    ///
    /// A committed entry with a leftover import artifact still gains a
    /// reference it already held. That errs high only, and the daemon's
    /// blob-index reconcile repairs it.
    fn migrate_entry_to_blobs(&self, meta: &EntryMeta) -> Result<bool> {
        self.migrate_entry_to_blobs_after_preflight(meta, || {})
    }

    fn migrate_entry_to_blobs_after_preflight(
        &self,
        meta: &EntryMeta,
        after_preflight: impl FnOnce(),
    ) -> Result<bool> {
        let db = self.db();
        let tx =
            rusqlite::Transaction::new_unchecked(&db, rusqlite::TransactionBehavior::Immediate)?;
        let committed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM entries WHERE cache_key = ?1 AND committed = 1)",
            params![meta.cache_key],
            |row| row.get(0),
        )?;
        if !committed {
            return Ok(false);
        }
        let entry_dir = self.entry_dir(&meta.cache_key);
        let mut metadata_file = open_published_file(&entry_dir.join("meta.json"))?;
        let mut metadata_bytes = Vec::new();
        std::io::Read::read_to_end(&mut metadata_file, &mut metadata_bytes)?;
        anyhow::ensure!(
            serde_json::from_slice::<EntryMeta>(&metadata_bytes)? == *meta,
            "legacy metadata changed before migration"
        );
        let mut sync_file = sync_durability_file;
        // Validate every selected inode before discarding any legacy source.
        // All cooperating CAS publishers share the writer lock held here.
        for cached in &meta.files {
            anyhow::ensure!(
                kache_format::is_blob_hash(&cached.hash)
                    && kache_format::is_safe_stored_artifact_name(&cached.name),
                "legacy entry has unsafe artifact metadata"
            );
            let artifact = entry_dir.join(&cached.name);
            if artifact.exists() {
                let blob = self.blob_path(&cached.hash);
                let selected = if blob.is_file() { &blob } else { &artifact };
                verify_durability_file(selected, cached, &mut sync_file, |path| {
                    Ok(open_published_file(path)?)
                })?;
            }
        }
        after_preflight();
        let progress = (|| -> Result<()> {
            for cached_file in &meta.files {
                let artifact_path = entry_dir.join(&cached_file.name);
                if !artifact_path.exists() {
                    continue; // Already migrated
                }
                let blob = self.blob_path(&cached_file.hash);
                let blob_dir = blob.parent().unwrap();
                fs::create_dir_all(blob_dir)?;

                if blob.is_file() {
                    // An unindexed blob can already belong to a publisher. Keep
                    // its inode and discard the duplicate legacy artifact.
                    let mut permissions = fs::metadata(&artifact_path)?.permissions();
                    permissions.set_readonly(false);
                    fs::set_permissions(&artifact_path, permissions)?;
                    fs::remove_file(&artifact_path)?;
                    set_blob_readonly(&blob);
                } else {
                    self.move_verified_blob(&entry_dir, cached_file)?;
                }
                tx.execute(
                    "INSERT OR IGNORE INTO blobs (hash, size, refcount) VALUES (?1, ?2, 1)",
                    params![cached_file.hash, cached_file.size as i64],
                )?;
                if tx.changes() == 0 {
                    tx.execute(
                        "UPDATE blobs SET refcount = refcount + 1 WHERE hash = ?1",
                        params![cached_file.hash],
                    )?;
                }
                crate::atomic::fsync_dir(blob_dir)?;
            }
            sync_durability_file(&metadata_file)?;
            crate::atomic::fsync_dir(&entry_dir)?;
            Ok(())
        })();
        // Renames cannot roll back. Keep references for files already migrated
        // if a later filesystem operation fails.
        match (progress, tx.commit()) {
            (Ok(()), Ok(())) => Ok(true),
            (Err(error), Ok(())) => Err(error),
            (Ok(()), Err(error)) => Err(error.into()),
            (Err(error), Err(commit_error)) => Err(error.context(format!(
                "also failed to commit completed migration progress: {commit_error}"
            ))),
        }
    }

    /// Bulk-migrate all legacy entries' artifacts into the blob store.
    pub fn migrate_to_blobs(&self, progress: impl Fn(usize, usize)) -> Result<MigrationStats> {
        self.refuse_write("migrate entries")?;
        let store_dir = self.config.store_dir();
        let mut stats = MigrationStats::default();

        let mut entry_dirs = Vec::new();
        if let Ok(entries) = fs::read_dir(&store_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() && path.file_name().is_some_and(|n| n != "blobs") {
                    let meta_path = path.join("meta.json");
                    if meta_path.exists() {
                        let has_artifacts = fs::read_dir(&path)
                            .into_iter()
                            .flatten()
                            .flatten()
                            .any(|e| e.file_name() != "meta.json");
                        if has_artifacts {
                            entry_dirs.push(path);
                        }
                    }
                }
            }
        }

        let total = entry_dirs.len();
        for (i, entry_dir) in entry_dirs.iter().enumerate() {
            progress(i, total);
            stats.entries_scanned += 1;

            let meta_path = entry_dir.join("meta.json");
            let content = match fs::read_to_string(&meta_path) {
                Ok(c) => c,
                Err(_) => {
                    stats.entries_skipped += 1;
                    continue;
                }
            };
            let meta: EntryMeta = match serde_json::from_str(&content) {
                Ok(m) => m,
                Err(_) => {
                    stats.entries_skipped += 1;
                    continue;
                }
            };

            match self.migrate_entry_to_blobs(&meta) {
                Ok(true) => stats.entries_migrated += 1,
                Ok(false) | Err(_) => stats.entries_skipped += 1,
            }
        }

        progress(total, total);
        Ok(stats)
    }

    /// Return content-dedup statistics: unique blobs, physical vs logical size.
    pub fn blob_stats(&self) -> Result<BlobStats> {
        let total_blobs: i64 = self
            .db()
            .query_row("SELECT COUNT(*) FROM blobs", [], |row| row.get(0))?;
        let total_blob_size: i64 =
            self.db()
                .query_row("SELECT COALESCE(SUM(size), 0) FROM blobs", [], |row| {
                    row.get(0)
                })?;
        let total_logical_size: i64 =
            self.db()
                .query_row("SELECT COALESCE(SUM(size), 0) FROM entries", [], |row| {
                    row.get(0)
                })?;
        Ok(BlobStats {
            total_blobs: total_blobs as usize,
            total_blob_size: total_blob_size as u64,
            total_logical_size: total_logical_size as u64,
            savings: (total_logical_size as u64).saturating_sub(total_blob_size as u64),
        })
    }
}

/// Does an entry holding `held` references to a blob hold all of the blob's
/// `rc` remaining ones? An `rc` of zero or less means the index no longer
/// counts the blob at all.
fn holds_last_reference(rc: i64, held: i64) -> bool {
    rc > 0 && rc <= held
}

/// Content-dedup statistics.
pub use kache_format::BlobStats;

/// Statistics from a blob migration run.
#[derive(Debug, Default)]
pub struct MigrationStats {
    pub entries_scanned: usize,
    pub entries_migrated: usize,
    pub entries_skipped: usize,
    pub blobs_created: usize,
    pub blobs_reused: usize,
    pub bytes_saved: u64,
}

#[derive(Debug, Clone)]
pub struct EntryInfo {
    pub cache_key: String,
    pub crate_name: String,
    pub crate_type: String,
    pub profile: String,
    pub size: u64,
    pub created_at: String,
    pub last_accessed: String,
    pub hit_count: u64,
    pub content_hash: Option<String>,
}

/// Commit a transaction this code began, or roll it back. A failed `COMMIT`
/// can leave it open, so that is rolled back too.
fn finish_transaction(db: &rusqlite::Connection, succeeded: bool) -> Result<()> {
    if !succeeded {
        let _ = db.execute_batch("ROLLBACK");
        return Ok(());
    }
    if let Err(error) = db.execute_batch("COMMIT") {
        let _ = db.execute_batch("ROLLBACK");
        return Err(error.into());
    }
    Ok(())
}

/// How an eviction walk finds entries whose removal frees nothing, because
/// a live file outside the store holds their blobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldProbe {
    /// Left to the removal, which refuses them under the write lock.
    AtRemoval,
    /// Every candidate probed before the walk, the held bytes counted apart
    /// (the size pass).
    Upfront,
    /// Each entry probed as the walk reaches it, before the write lock:
    /// disk recovery and a size pass on a low disk, which cannot wait for a
    /// probe of the whole store.
    PerEntry,
}

/// Stores whose eviction candidate scan a test made slow, by cache dir.
#[cfg(any(test, feature = "test-support"))]
static SLOW_EVICTION_SCANS: std::sync::Mutex<Vec<(PathBuf, Duration)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(any(test, feature = "test-support"))]
fn slow_eviction_scan_for_test(cache_dir: &Path) {
    let delay = SLOW_EVICTION_SCANS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find_map(|(dir, delay)| (dir == cache_dir).then_some(*delay));
    if let Some(delay) = delay {
        std::thread::sleep(delay);
    }
}

/// Test hook: while alive, the eviction candidate scan of the store in
/// `cache_dir` takes at least `delay` longer, as the scan of a large index
/// does.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub struct SlowEvictionScanGuard(PathBuf);

#[cfg(any(test, feature = "test-support"))]
impl SlowEvictionScanGuard {
    pub fn new(cache_dir: &Path, delay: Duration) -> Self {
        SLOW_EVICTION_SCANS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((cache_dir.to_path_buf(), delay));
        Self(cache_dir.to_path_buf())
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for SlowEvictionScanGuard {
    fn drop(&mut self) {
        SLOW_EVICTION_SCANS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|(dir, _)| dir != &self.0);
    }
}

/// Probe each blob for a live file outside the store holding its blocks.
/// A sweep probes every last-reference blob of the store, each probe a
/// filesystem round trip; spread over a few threads the sweep holds
/// `gc.lock` for a fraction of the time.
fn probe_external_retainers(paths: &[PathBuf]) -> Vec<bool> {
    const MAX_PROBE_THREADS: usize = 8;
    const MIN_PROBES_PER_THREAD: usize = 256;
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MAX_PROBE_THREADS)
        .min(paths.len().div_ceil(MIN_PROBES_PER_THREAD))
        .max(1);
    if threads == 1 {
        return paths
            .iter()
            .map(|path| crate::filesystem::blob_has_external_retainer(path))
            .collect();
    }
    let chunk = paths.len().div_ceil(threads);
    std::thread::scope(|scope| {
        let workers: Vec<_> = paths
            .chunks(chunk)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|path| crate::filesystem::blob_has_external_retainer(path))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| {
                worker
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    })
}

#[cfg(test)]
mod tests;

#[path = "store/compiler_gc.rs"]
mod compiler_gc;
pub use compiler_gc::CompilerEntries;
