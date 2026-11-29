//! A memo row for a file that kache hard-linked from its store, taken back
//! after only the file's change time moved.
//!
//! A memo row ([`FileHashCache::get`]) stands for a file's bytes while the
//! file's whole stamp (size, mtime, ctime, inode) is the one it was recorded
//! under. A store hard-links build outputs into targets: every target's link
//! and the store's blob are one inode, so making or removing any link to it
//! (a worktree seeded or removed, a blob evicted) moves the change time that
//! all of them share. On a busy machine that re-dates thousands of shared
//! `rlib`/`rmeta` files a minute, and the next key hashes each large extern
//! again (hundreds of megabytes and seconds per unit), though no byte moved.
//!
//! [`FileHashCache::lookup_cached_proving_blob`] accepts such a row when the
//! file itself proves its bytes: it is the content-addressed blob that the
//! row's hash names (`store/blobs/<2>/<hash>`), the same device and inode,
//! read-only, with the size, mtime and inode the row was recorded under. A
//! blob is written once under the hash of its bytes and never rewritten, so
//! the file's bytes are the hash's.
//!
//! The one stale answer this admits that the exact stamp would refuse: bytes
//! written in place through a read-only link (by root, or after a chmod that
//! is put back) of the same size, with the mtime put back afterwards. That
//! write corrupts the store's blob itself, which every restore then serves,
//! and blob healing is what finds it. Unix only: NTFS and ReFS links and
//! read-only bits are a proof of their own.

use crate::file_hash::{FileFingerprint, FileHashCache, FileHashLookup};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// What happened to the memo misses [`FileHashCache::lookup_cached_proving_blob`]
/// looked at, since [`take_memo_miss_counts`] last took them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MemoMissCounts {
    /// No row for the path in this boot.
    pub no_row: u64,
    /// A row that differs only by the ctime, taken: the file is its blob.
    pub ctime_only_proved: u64,
    /// The bytes those proved files did not read again.
    pub ctime_only_proved_bytes: u64,
    /// A row that differs only by the ctime, refused: the file is not the
    /// blob of the row's hash (a private copy, another inode, no blob).
    pub ctime_only_not_blob: u64,
    /// A row that differs only by the ctime, refused: the file is writable.
    pub ctime_only_writable: u64,
    /// A row that differs only by the ctime, refused: the file's stamp moved
    /// again between the lookup's stat and the proof's, or no store to look in.
    pub ctime_only_other: u64,
    /// Same size and inode, another mtime, on a read-only file with more
    /// than one link (Cargo re-dating a shared output moves every link's).
    pub mtime_moved_linked: u64,
    /// Any other difference.
    pub other: u64,
}

static NO_ROW: AtomicU64 = AtomicU64::new(0);
static PROVED: AtomicU64 = AtomicU64::new(0);
static PROVED_BYTES: AtomicU64 = AtomicU64::new(0);
static NOT_BLOB: AtomicU64 = AtomicU64::new(0);
static WRITABLE: AtomicU64 = AtomicU64::new(0);
static CTIME_OTHER: AtomicU64 = AtomicU64::new(0);
static MTIME_MOVED_LINKED: AtomicU64 = AtomicU64::new(0);
static OTHER: AtomicU64 = AtomicU64::new(0);

/// The process's memo-miss counts since the last call, which starts them
/// again from zero.
pub fn take_memo_miss_counts() -> MemoMissCounts {
    let take = |counter: &AtomicU64| counter.swap(0, Ordering::Relaxed);
    MemoMissCounts {
        no_row: take(&NO_ROW),
        ctime_only_proved: take(&PROVED),
        ctime_only_proved_bytes: take(&PROVED_BYTES),
        ctime_only_not_blob: take(&NOT_BLOB),
        ctime_only_writable: take(&WRITABLE),
        ctime_only_other: take(&CTIME_OTHER),
        mtime_moved_linked: take(&MTIME_MOVED_LINKED),
        other: take(&OTHER),
    }
}

fn count(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

/// At most this many [`WritableSample`]s are kept between two
/// [`take_writable_samples`] calls.
pub const WRITABLE_SAMPLES_KEPT: usize = 4;

/// One writable file whose memo row differed only by the ctime: what the
/// daemon logs so that whatever moves those files' ctime can be named (a
/// measurement; nothing takes such a row back).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WritableSample {
    /// The file.
    pub path: String,
    /// Its permission bits.
    pub mode: u32,
    /// Its link count.
    pub nlink: u64,
    /// How far its ctime is past the row's, in milliseconds.
    pub ctime_past_row_ms: i64,
    /// How far its ctime is past its own mtime, in milliseconds.
    pub ctime_past_mtime_ms: i64,
}

static WRITABLE_SAMPLES: std::sync::Mutex<Vec<WritableSample>> = std::sync::Mutex::new(Vec::new());

/// The writable samples kept since the last call (at most
/// [`WRITABLE_SAMPLES_KEPT`]), which starts them again from none.
pub fn take_writable_samples() -> Vec<WritableSample> {
    WRITABLE_SAMPLES
        .lock()
        .map(|mut samples| std::mem::take(&mut *samples))
        .unwrap_or_default()
}

/// Keep `fingerprint` as a writable sample while fewer than
/// [`WRITABLE_SAMPLES_KEPT`] are kept: one stat, only then.
#[cfg(unix)]
fn keep_writable_sample(fingerprint: &FileFingerprint, row_ctime_ns: i64) {
    use std::os::unix::fs::MetadataExt;
    let Ok(mut samples) = WRITABLE_SAMPLES.lock() else {
        return;
    };
    if samples.len() >= WRITABLE_SAMPLES_KEPT {
        return;
    }
    let Ok(metadata) = std::fs::metadata(&fingerprint.path) else {
        return;
    };
    samples.push(WritableSample {
        path: fingerprint.path.clone(),
        mode: metadata.mode() & 0o7777,
        nlink: metadata.nlink(),
        ctime_past_row_ms: (fingerprint.ctime_ns - row_ctime_ns) / 1_000_000,
        ctime_past_mtime_ms: (fingerprint.ctime_ns - fingerprint.mtime_ns) / 1_000_000,
    });
}

#[cfg(not(unix))]
fn keep_writable_sample(_: &FileFingerprint, _: i64) {}

/// Why a file was not taken as the blob of a row's hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(unix), allow(dead_code))]
enum Refusal {
    NotBlob,
    Writable,
    Moved,
}

impl FileHashCache<'_> {
    /// [`Self::lookup_cached`], which also takes a row that differs from the
    /// file's stamp only by the ctime when the file is the store blob of the
    /// row's hash in `store_dir` (the module's documentation says why).
    /// Content-hash rows only: a caller whose rows hold another digest under
    /// a namespaced path (static libraries) must not use it.
    pub fn lookup_cached_proving_blob(&self, path: &Path, store_dir: &Path) -> FileHashLookup {
        match self.lookup_cached(path) {
            FileHashLookup::NeedsHash(fingerprint) => {
                match self.proved_by_blob(&fingerprint, store_dir) {
                    Some(hash) => FileHashLookup::Hit(hash),
                    None => FileHashLookup::NeedsHash(fingerprint),
                }
            }
            found => found,
        }
    }

    /// The hash of the path's row when it differs from `fingerprint` only by
    /// the ctime and the file is that hash's blob; counts what it found.
    fn proved_by_blob(&self, fingerprint: &FileFingerprint, store_dir: &Path) -> Option<String> {
        let recorded = match self.recorded_at(&[fingerprint.path.as_str()]) {
            Ok(mut rows) => rows.remove(&fingerprint.path),
            Err(error) => {
                tracing::debug!("file hash memo row lookup failed: {error}");
                return None;
            }
        };
        let Some((row, hash)) = recorded else {
            count(&NO_ROW);
            return None;
        };
        let same_bytes_stamp = row.size == fingerprint.size
            && row.inode == fingerprint.inode
            && row.refs_id == fingerprint.refs_id;
        if !same_bytes_stamp {
            count(&OTHER);
            return None;
        }
        if row.mtime_ns != fingerprint.mtime_ns {
            if is_linked_read_only(Path::new(&fingerprint.path)) {
                count(&MTIME_MOVED_LINKED);
            } else {
                count(&OTHER);
            }
            return None;
        }
        if row.ctime_ns == fingerprint.ctime_ns {
            // The exact lookup refused a row with this whole stamp: an older
            // rule or a pre-boot row. Not ours to take.
            count(&OTHER);
            return None;
        }
        match file_is_blob(fingerprint, &hash, store_dir) {
            Ok(()) => {
                count(&PROVED);
                PROVED_BYTES.fetch_add(fingerprint.size.max(0) as u64, Ordering::Relaxed);
                Some(hash)
            }
            Err(Refusal::NotBlob) => {
                count(&NOT_BLOB);
                None
            }
            Err(Refusal::Writable) => {
                count(&WRITABLE);
                keep_writable_sample(fingerprint, row.ctime_ns);
                None
            }
            Err(Refusal::Moved) => {
                count(&CTIME_OTHER);
                None
            }
        }
    }
}

/// Whether the file at `fingerprint` is the store blob named `hash`: one
/// stat of each, the same device and inode, both regular, the file
/// read-only, and the size and mtime the fingerprint (and so the row) has.
/// The two stats must also agree on the ctime, so no link was made, removed
/// or written between them.
#[cfg(unix)]
fn file_is_blob(
    fingerprint: &FileFingerprint,
    hash: &str,
    store_dir: &Path,
) -> Result<(), Refusal> {
    use crate::file_hash::{metadata_ctime_ns, metadata_mtime_ns};
    use std::os::unix::fs::MetadataExt;

    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Refusal::NotBlob);
    }
    let file = std::fs::metadata(&fingerprint.path).map_err(|_| Refusal::Moved)?;
    if !file.is_file()
        || i64::try_from(file.len()).ok() != Some(fingerprint.size)
        || i64::try_from(file.ino()).ok() != Some(fingerprint.inode)
        || metadata_mtime_ns(&file) != fingerprint.mtime_ns
    {
        return Err(Refusal::Moved);
    }
    if !file.permissions().readonly() {
        return Err(Refusal::Writable);
    }
    let blob = crate::store::blob_path_in_store_dir(store_dir, hash);
    let Ok(blob) = std::fs::metadata(blob) else {
        return Err(Refusal::NotBlob);
    };
    if !blob.is_file() || blob.dev() != file.dev() || blob.ino() != file.ino() {
        return Err(Refusal::NotBlob);
    }
    if blob.len() != file.len()
        || metadata_mtime_ns(&blob) != metadata_mtime_ns(&file)
        || metadata_ctime_ns(&blob) != metadata_ctime_ns(&file)
    {
        return Err(Refusal::Moved);
    }
    Ok(())
}

#[cfg(not(unix))]
fn file_is_blob(_: &FileFingerprint, _: &str, _: &Path) -> Result<(), Refusal> {
    Err(Refusal::NotBlob)
}

#[cfg(unix)]
fn is_linked_read_only(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.nlink() > 1 && metadata.permissions().readonly())
}

#[cfg(not(unix))]
fn is_linked_read_only(_: &Path) -> bool {
    false
}

#[cfg(all(test, unix))]
mod tests;
