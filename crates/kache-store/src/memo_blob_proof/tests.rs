use super::*;
use crate::file_hash::hash_file;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;

/// A store with one blob of `len` bytes, linked into a target as `lib.rlib`
/// the way a restore or seeding links it, and a memo row for the link's stamp.
struct Linked {
    _dir: tempfile::TempDir,
    store_dir: PathBuf,
    cache: FileHashCache<'static>,
    blob: PathBuf,
    file: PathBuf,
    hash: String,
}

fn linked() -> Linked {
    let dir = tempfile::tempdir().unwrap();
    let store_dir = dir.path().join("store");
    let staged = dir.path().join("staged");
    fs::write(&staged, vec![7u8; 128 * 1024]).unwrap();
    let hash = hash_file(&staged).unwrap();
    let blob = crate::store::blob_path_in_store_dir(&store_dir, &hash);
    fs::create_dir_all(blob.parent().unwrap()).unwrap();
    fs::rename(&staged, &blob).unwrap();
    fs::set_permissions(&blob, fs::Permissions::from_mode(0o444)).unwrap();
    let target = dir.path().join("target");
    fs::create_dir_all(&target).unwrap();
    let file = target.join("lib.rlib");
    fs::hard_link(&blob, &file).unwrap();
    let cache = FileHashCache::open(&dir.path().join("index.db")).unwrap();
    cache
        .put(&FileFingerprint::from_path(&file).unwrap(), &hash)
        .unwrap();
    Linked {
        _dir: dir,
        store_dir,
        cache,
        blob,
        file,
        hash,
    }
}

/// Past the coarse clock's tick, so the next link change gets a new ctime.
fn tick() {
    std::thread::sleep(Duration::from_millis(30));
}

fn lookup(linked: &Linked) -> FileHashLookup {
    linked
        .cache
        .lookup_cached_proving_blob(&linked.file, &linked.store_dir)
}

fn assert_hit(found: FileHashLookup, hash: &str) {
    assert!(
        matches!(&found, FileHashLookup::Hit(found) if found == hash),
        "a store link whose ctime alone moved is its blob's bytes"
    );
}

fn assert_hashed(found: FileHashLookup, why: &str) {
    assert!(matches!(found, FileHashLookup::NeedsHash(_)), "{why}");
}

#[test]
fn a_link_made_or_removed_elsewhere_keeps_the_row() {
    let linked = linked();
    tick();
    let other = linked.file.with_file_name("other.rlib");
    fs::hard_link(&linked.blob, &other).unwrap();
    assert_hashed(
        linked.cache.lookup_cached(&linked.file),
        "the exact lookup stays exact: its other callers verify blobs with it",
    );
    take_memo_miss_counts();
    assert_hit(lookup(&linked), &linked.hash);
    let counts = take_memo_miss_counts();
    assert_eq!(counts.ctime_only_proved, 1, "{counts:?}");
    assert_eq!(counts.ctime_only_proved_bytes, 128 * 1024, "{counts:?}");
    tick();
    fs::remove_file(&other).unwrap();
    assert_hit(lookup(&linked), &linked.hash);
}

#[test]
fn a_private_copy_whose_ctime_moved_is_hashed() {
    let linked = linked();
    // The target's file becomes a copy of the blob's bytes with its own
    // inode; the row is for the copy's stamp.
    fs::remove_file(&linked.file).unwrap();
    fs::copy(&linked.blob, &linked.file).unwrap();
    fs::set_permissions(&linked.file, fs::Permissions::from_mode(0o444)).unwrap();
    linked
        .cache
        .put(
            &FileFingerprint::from_path(&linked.file).unwrap(),
            &linked.hash,
        )
        .unwrap();
    tick();
    fs::set_permissions(&linked.file, fs::Permissions::from_mode(0o444)).unwrap();
    assert_hashed(
        lookup(&linked),
        "only the blob's own inode proves the bytes; a copy's ctime may hide a write",
    );
}

#[test]
fn a_writable_link_is_hashed() {
    let linked = linked();
    tick();
    fs::set_permissions(&linked.file, fs::Permissions::from_mode(0o644)).unwrap();
    take_writable_samples();
    assert_hashed(
        lookup(&linked),
        "a writable inode may have been written in place",
    );
    let samples = take_writable_samples();
    assert_eq!(
        samples.len(),
        1,
        "the refusal is sampled for the daemon's log: {samples:?}"
    );
    let sample = &samples[0];
    assert_eq!(sample.path, linked.file.to_string_lossy(), "{sample:?}");
    assert_eq!((sample.mode, sample.nlink), (0o644, 2), "{sample:?}");
    assert!(
        sample.ctime_past_row_ms >= 0,
        "the chmod came after the row: {sample:?}"
    );
    for _ in 0..WRITABLE_SAMPLES_KEPT + 2 {
        tick();
        fs::set_permissions(&linked.file, fs::Permissions::from_mode(0o664)).unwrap();
        fs::set_permissions(&linked.file, fs::Permissions::from_mode(0o644)).unwrap();
        lookup(&linked);
    }
    assert_eq!(
        take_writable_samples().len(),
        WRITABLE_SAMPLES_KEPT,
        "the log keeps a few samples per window, not every refusal"
    );
}

#[test]
fn a_moved_mtime_is_hashed() {
    let linked = linked();
    tick();
    let handle = fs::File::open(&linked.file).unwrap();
    handle
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
    assert_hashed(
        lookup(&linked),
        "the proof keeps every stamp field but the ctime",
    );
}

#[test]
fn a_row_naming_another_blob_is_hashed() {
    let linked = linked();
    let other_hash = "ab".repeat(32);
    let other = crate::store::blob_path_in_store_dir(&linked.store_dir, &other_hash);
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    fs::write(&other, vec![1u8; 128 * 1024]).unwrap();
    linked
        .cache
        .put(
            &FileFingerprint::from_path(&linked.file).unwrap(),
            &other_hash,
        )
        .unwrap();
    tick();
    fs::hard_link(&linked.blob, linked.file.with_file_name("other.rlib")).unwrap();
    assert_hashed(
        lookup(&linked),
        "the row's hash must name the file's own inode",
    );
}

#[test]
fn a_row_from_before_the_boot_is_hashed() {
    let linked = linked();
    tick();
    fs::hard_link(&linked.blob, linked.file.with_file_name("other.rlib")).unwrap();
    let after_now = chrono_free_now_secs() + 3600;
    crate::file_hash::with_boot_time_for_tests(after_now, || {
        assert_hashed(lookup(&linked), "a row older than the boot proves nothing");
    });
}

fn chrono_free_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}
