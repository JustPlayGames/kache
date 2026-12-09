use super::imp::Queue;
use super::{hold_index_place, set_index_busy_wait};
use rusqlite::{Connection, TransactionBehavior};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn index(dir: &Path) -> PathBuf {
    let path = dir.join("index.db");
    let db = crate::open_index_db(&path).unwrap();
    db.execute_batch("CREATE TABLE IF NOT EXISTS t (who INTEGER)")
        .unwrap();
    path
}

/// A connection holding the index's write lock until dropped.
fn holder(path: &Path) -> Connection {
    let db = crate::open_index_db(path).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    db
}

/// Wait until `n` tickets were taken from the index's turns.
fn tickets_taken(path: &Path, n: u64) {
    let queue = Queue::of(path).expect("the turns are on in tests");
    let deadline = Instant::now() + Duration::from_secs(10);
    while queue.counters().0 < n {
        assert!(Instant::now() < deadline, "a waiter never took its ticket");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A writer on a thread of its own: waits `wait` for the lock, writes its
/// id, commits; `got` lists who got the lock, in order. It returns when it
/// got the lock (None: it gave up), which its commit's disk flushes, slow
/// on a loaded disk, come after.
fn writer(
    path: &Path,
    id: i64,
    wait: Duration,
    got: &Arc<Mutex<Vec<i64>>>,
) -> std::thread::JoinHandle<Option<Instant>> {
    let (path, got) = (path.to_path_buf(), Arc::clone(got));
    std::thread::spawn(move || {
        let db = crate::open_index_db(&path).unwrap();
        set_index_busy_wait(&db, wait).unwrap();
        let tx = rusqlite::Transaction::new_unchecked(&db, TransactionBehavior::Immediate).ok()?;
        let locked = Instant::now();
        got.lock().unwrap().push(id);
        tx.execute("INSERT INTO t (who) VALUES (?1)", [id]).unwrap();
        tx.commit().unwrap();
        Some(locked)
    })
}

/// Writers that found the lock held get it in the order they asked, once
/// it frees: SQLite's own busy handler hands it to whoever polls first,
/// which favours the latest arrivals (they poll every few ms, the oldest
/// every 100 ms).
#[test]
fn waiters_get_the_lock_in_the_order_they_asked() {
    let dir = tempfile::tempdir().unwrap();
    let path = index(dir.path());
    let held = holder(&path);
    let got = Arc::new(Mutex::new(Vec::new()));
    let mut writers = Vec::new();
    for id in 0..12 {
        writers.push(writer(&path, id, Duration::from_secs(20), &got));
        tickets_taken(&path, id as u64 + 1);
        // The early ones settle into SQLite's long sleeps.
        std::thread::sleep(Duration::from_millis(if id < 4 { 120 } else { 5 }));
    }
    drop(held);
    for writer in writers {
        assert!(
            writer.join().unwrap().is_some(),
            "every writer gets the lock in its wait"
        );
    }
    assert_eq!(*got.lock().unwrap(), (0..12).collect::<Vec<_>>());
    let (next, serving) = Queue::of(&path).unwrap().counters();
    assert_eq!(next, serving, "a line that emptied serves no one");
}

/// A waiter that gives up hands its turn on at once (the one behind it is
/// served as it leaves), not after the stale-head wait: the quitter asked
/// every millisecond until it left, so only its leaving moved the line.
#[test]
fn a_waiter_that_gives_up_hands_its_turn_on_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = index(dir.path());
    let held = holder(&path);
    let got = Arc::new(Mutex::new(Vec::new()));
    let quitter = writer(&path, 1, Duration::from_millis(150), &got);
    tickets_taken(&path, 1);
    let patient = writer(&path, 2, Duration::from_secs(20), &got);
    tickets_taken(&path, 2);
    assert!(
        quitter.join().unwrap().is_none(),
        "the short wait gives up while the lock is held"
    );
    assert_eq!(
        Queue::of(&path).unwrap().counters(),
        (2, 1),
        "the quitter's leaving serves the patient writer's ticket"
    );
    drop(held);
    assert!(patient.join().unwrap().is_some());
    assert_eq!(*got.lock().unwrap(), vec![2]);
}

/// A writer that asks in short tries (the daemon's batch) keeps its place
/// between them while it holds one, instead of going to the end of the
/// line at every try.
#[test]
fn a_held_place_survives_short_tries() {
    let dir = tempfile::tempdir().unwrap();
    let path = index(dir.path());
    let held = holder(&path);
    let got = Arc::new(Mutex::new(Vec::new()));
    let batch = {
        let (path, got) = (path.clone(), Arc::clone(&got));
        std::thread::spawn(move || {
            let db = crate::open_index_db(&path).unwrap();
            let _place = hold_index_place(&db);
            let started = Instant::now();
            loop {
                set_index_busy_wait(&db, Duration::from_millis(20)).unwrap();
                match rusqlite::Transaction::new_unchecked(&db, TransactionBehavior::Immediate) {
                    Ok(tx) => {
                        got.lock().unwrap().push(0);
                        tx.commit().unwrap();
                        return;
                    }
                    Err(_) => assert!(started.elapsed() < Duration::from_secs(20)),
                }
            }
        })
    };
    tickets_taken(&path, 1);
    std::thread::sleep(Duration::from_millis(60));
    let other = writer(&path, 1, Duration::from_secs(20), &got);
    tickets_taken(&path, 2);
    std::thread::sleep(Duration::from_millis(60));
    drop(held);
    batch.join().unwrap();
    assert!(other.join().unwrap().is_some());
    assert_eq!(*got.lock().unwrap(), vec![0, 1], "the batch asked first");
    let (next, serving) = Queue::of(&path).unwrap().counters();
    assert_eq!(next, 2, "the batch kept one ticket through its tries");
    assert_eq!(serving, 2);
}

/// A dead head whose next in line already gave up is still passed over: a
/// writer further back watches the head too. Before 12-03 only the next in
/// line did, and the build machine's line stood at one ticket for a day.
#[test]
fn a_silent_head_is_passed_over_when_the_next_in_line_left() {
    let dir = tempfile::tempdir().unwrap();
    let path = index(dir.path());
    let held = holder(&path);
    let silent = crate::open_index_db(&path).unwrap();
    let place = hold_index_place(&silent);
    set_index_busy_wait(&silent, Duration::from_millis(10)).unwrap();
    assert!(silent.execute_batch("BEGIN IMMEDIATE").is_err());
    // The next in line waits once and leaves (its ticket is done).
    let quitter = crate::open_index_db(&path).unwrap();
    set_index_busy_wait(&quitter, Duration::from_millis(10)).unwrap();
    assert!(quitter.execute_batch("BEGIN IMMEDIATE").is_err());
    let got = Arc::new(Mutex::new(Vec::new()));
    let patient = writer(&path, 1, Duration::from_secs(20), &got);
    tickets_taken(&path, 3);
    let freed = Instant::now();
    drop(held);
    let locked = patient
        .join()
        .unwrap()
        .expect("the writer two behind a silent head still gets the lock");
    let waited = locked.duration_since(freed);
    assert!(
        waited < Duration::from_secs(2),
        "a writer two behind a silent head waited for its whole wait ({waited:?})"
    );
    drop(place);
}

/// A turns file left with its served ticket more than the ring behind the
/// next one (the build machine's of 12-03: 63,920 tickets behind one that was
/// never served): the tickets whose slots later ones took are passed over at
/// once, not one stale-head wait each, so the next writer gets the lock.
#[test]
fn a_line_whose_head_lost_its_slot_moves_at_once() {
    let dir = tempfile::tempdir().unwrap();
    // The file's layout (index_turns.rs): word 0 the magic, 1 the next
    // ticket, 2 the served one, 3 when it was served (0: long ago), slots
    // from word 64, one per ticket modulo the ring (976): `ticket << 1 | done`.
    let (ring, next) = (976u64, 100_000u64);
    let mut words = vec![0u64; 16 * 1024 / 8];
    words[0] = 0x6b74_7572_6e73_0001;
    words[1] = next;
    words[2] = next - ring - 200;
    for ticket in next - ring..next {
        words[64 + (ticket % ring) as usize] = ticket << 1 | 1;
    }
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_ne_bytes()).collect();
    std::fs::write(dir.path().join("index.db-turns"), bytes).unwrap();
    let path = index(dir.path());
    let held = holder(&path);
    let got = Arc::new(Mutex::new(Vec::new()));
    let patient = writer(&path, 1, Duration::from_secs(20), &got);
    tickets_taken(&path, next + 1);
    let freed = Instant::now();
    drop(held);
    let locked = patient
        .join()
        .unwrap()
        .expect("the writer behind tickets that lost their slots still gets the lock");
    let waited = locked.duration_since(freed);
    assert!(
        waited < Duration::from_secs(2),
        "the tickets that lost their slots cost a stale-head wait each ({waited:?})"
    );
}

/// A turns file of another layout turns the turns off for that index; its
/// connections still open, write and wait as SQLite's busy timeout does.
#[test]
fn an_unknown_turns_file_leaves_sqlite_waiting() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("index.db-turns"), [0xEEu8; 64]).unwrap();
    let path = index(dir.path());
    assert!(Queue::of(&path).is_none());
    let db = crate::open_index_db(&path).unwrap();
    set_index_busy_wait(&db, Duration::from_millis(300)).unwrap();
    assert_eq!(super::busy_wait(&db), Some(Duration::from_millis(300)));
    let held = holder(&path);
    let asked = Instant::now();
    assert!(db.execute_batch("BEGIN IMMEDIATE").is_err());
    assert!(
        asked.elapsed() >= Duration::from_millis(250),
        "it still waited"
    );
    drop(held);
    db.execute("INSERT INTO t (who) VALUES (1)", []).unwrap();
}
