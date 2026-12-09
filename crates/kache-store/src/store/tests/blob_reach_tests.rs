//! `Store::blob_reach` (KACHE-1208ZC4): which blobs a seeding may copy, asked
//! one blob at a time through the blob index, never by reading every row.

use super::*;

/// A blob counts once an entry holding it was committed and stored or hit
/// in the epoch's second or later; an older entry's blob, a blob no entry
/// holds, and an uncommitted entry's blob do not.
#[test]
fn a_blob_is_reached_only_through_a_committed_entry_accessed_since_the_epoch() {
    let dir = tempfile::tempdir().unwrap();
    let config = test_config(dir.path());
    let store = Store::open(&config).unwrap();
    let blob = |key: &str, bytes: &[u8]| {
        let source = dir.path().join(format!("lib{key}.rlib"));
        fs::write(&source, bytes).unwrap();
        store
            .put(
                key,
                key,
                &["lib".to_string()],
                &[],
                "host",
                "dev",
                &[(source.clone(), format!("lib{key}.rlib"))],
                "",
                "",
            )
            .unwrap();
        crate::file_hash::hash_file(&source).unwrap()
    };
    let (fresh, older, pending) = (
        blob("fresh", b"fresh bytes"),
        blob("older", b"older bytes"),
        blob("pending", b"pending bytes"),
    );
    store.set_last_accessed_for_test("older", "-2 hours");
    store
        .db()
        .execute(
            "UPDATE entries SET committed = 0 WHERE cache_key = 'pending'",
            [],
        )
        .unwrap();
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        - 3600;
    let reach = store.blob_reach(since).unwrap();
    assert!(reach.accessed(&fresh).unwrap());
    assert!(!reach.accessed(&older).unwrap());
    assert!(!reach.accessed(&pending).unwrap());
    assert!(!reach.accessed("0000").unwrap());
}

/// The question searches the blob index, newest rows first, and then the
/// entries' key: it never scans a table or sorts (a sort would read every
/// row before the first came back, past any budget). The whole-index read it
/// replaces walked every blob row and took 35-60 s on the build machine's
/// 5 GiB index, past the deadline that lets a seeding read its donor's unit
/// graph.
#[test]
fn asking_whether_a_blob_was_reached_searches_the_blob_index() {
    let dir = tempfile::tempdir().unwrap();
    let db = open_index_db(&dir.path().join("index.db")).unwrap();
    let plan: Vec<String> = db
        .prepare(&format!("EXPLAIN QUERY PLAN {BLOB_REACH_SQL}"))
        .unwrap()
        .query_map(params!["hash", 0], |row| {
            row.get::<_, String>(3)
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    let tables = |step: &&String| step.starts_with("SEARCH") || step.starts_with("SCAN");
    assert!(
        plan.iter()
            .filter(tables)
            .all(|step| step.starts_with("SEARCH")),
        "{plan:?}"
    );
    assert!(
        plan.iter()
            .any(|step| step.contains("idx_entry_blobs_hash")),
        "{plan:?}"
    );
    assert!(
        !plan.iter().any(|step| step.contains("TEMP B-TREE")),
        "{plan:?}"
    );
}

/// Puts one entry per key, each holding the same blob, in key order (the
/// last key's row is the newest), and returns the blob's hash. All but
/// `fresh` are then made last accessed two hours ago.
fn one_blob_many_entries(store: &Store, dir: &Path, count: usize, fresh: usize) -> String {
    let source = dir.join("libshared.rlib");
    fs::write(&source, b"bytes many entries hold").unwrap();
    let keys: Vec<String> = (0..count).map(|n| format!("k{n:04}")).collect();
    for key in &keys {
        store
            .put(
                key,
                key,
                &["lib".to_string()],
                &[],
                "host",
                "dev",
                &[(source.clone(), "libshared.rlib".to_string())],
                "",
                "",
            )
            .unwrap();
    }
    store
        .db()
        .execute(
            "UPDATE entries SET last_accessed = datetime('now', '-2 hours') WHERE cache_key != ?1",
            params![keys[fresh]],
        )
        .unwrap();
    crate::file_hash::hash_file(&source).unwrap()
}

fn an_hour_ago() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        - 3600
}

/// A blob that many entries hold counts as reached through any of them the
/// question gets to in its time, not only the newest few: a bound of 256
/// rows left out a blob whose one reaching entry was stored before them,
/// and with it a unit the seeding could have copied.
#[test]
fn a_blob_is_reached_through_an_entry_stored_before_its_newest_rows() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(test_config(dir.path())).unwrap();
    let hash = one_blob_many_entries(&store, dir.path(), 300, 0);
    assert!(store.blob_reach(an_hour_ago()).unwrap().accessed(&hash).unwrap());
}

/// The question stops at its budget: rows past it are not read, and a blob
/// not found reached by then counts as not reached. A reaching row found
/// first answers at once, budget or not.
#[test]
fn asking_about_a_blob_stops_at_its_budget() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(test_config(dir.path())).unwrap();
    let hash = one_blob_many_entries(&store, dir.path(), 8, 0);
    let mut reach = store.blob_reach(an_hour_ago()).unwrap();
    reach.budget = Duration::ZERO;
    assert!(!reach.accessed(&hash).unwrap());
    store.set_last_accessed_for_test("k0007", "+0 seconds");
    assert!(reach.accessed(&hash).unwrap());
}
