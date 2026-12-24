use super::*;
use crate::scheduler::{Scheduler, Unit, admission::admitted_dir, count_compile, write_weight};
use crate::store::StoreLock;
use std::sync::mpsc;

const GIB: u64 = 1024 * 1024 * 1024;

/// Pin this thread's memory reading until drop.
struct Memory;

impl Memory {
    fn pin(available_gib: u64, total_gib: u64) -> Self {
        pressure::force(Some(pressure::Level::Calm));
        pressure::force_memory(Some(MemoryReading {
            available: available_gib * GIB,
            total: total_gib * GIB,
            reclaimable: None,
        }));
        Self
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        pressure::force_memory(None);
        pressure::force(None);
    }
}

fn scheduler(dir: &Path, wait: Duration) -> Scheduler {
    Scheduler::open_with(dir, 8, wait, Duration::from_millis(5)).unwrap()
}

fn tickets(scheduler: &Scheduler) -> usize {
    queue::list(&line_dir(&scheduler.root)).unwrap().len()
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "waited for {what}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A second compile that wants `expected` bytes of a pinned memory. It says
/// when it was admitted and runs until told to end.
struct Waiter {
    admitted: mpsc::Receiver<bool>,
    end: mpsc::Sender<()>,
    thread: std::thread::JoinHandle<()>,
}

impl Waiter {
    fn start(dir: &Path, expected: u64, (available, total): (u64, u64)) -> Self {
        let (say, admitted) = mpsc::channel();
        let (end, ended) = mpsc::channel();
        let dir = dir.to_path_buf();
        let thread = std::thread::spawn(move || {
            let _memory = Memory::pin(available, total);
            let permit =
                scheduler(&dir, Duration::from_secs(20)).acquire_permit_expecting(1, expected);
            say.send(permit.is_some()).unwrap();
            let _ = ended.recv();
        });
        Self {
            admitted,
            end,
            thread,
        }
    }

    fn is_admitted(&self, within: Duration) -> bool {
        self.admitted.recv_timeout(within).unwrap_or(false)
    }

    fn finish(self) {
        drop(self.end);
        self.thread.join().unwrap();
    }
}

/// The first of the three holes: a compile stopped counting a minute after
/// its start, however much it had still to take.
#[test]
fn a_running_compile_counts_until_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let _memory = Memory::pin(40, 64);
    let scheduler = scheduler(dir.path(), Duration::ZERO);
    let first = scheduler.acquire_permit_expecting(1, 20 * GIB).unwrap();
    // Its compiler: a process that holds next to nothing yet.
    crate::scheduler::note_child(std::process::id());
    let record = std::fs::read_dir(admitted_dir(&scheduler.root))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let long_ago = SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::open(&record)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(long_ago))
        .unwrap();
    // 40 - 20 - 10 = 10 GiB left, under the reserve of 12.8.
    let second = scheduler.acquire_permit_expecting(1, 10 * GIB);
    #[cfg(target_os = "linux")]
    assert!(second.is_none(), "the first still has its 20 GiB to take");
    drop((first, second));
    assert!(!record.exists());
    assert!(scheduler.acquire_permit_expecting(1, 10 * GIB).is_some());
}

/// The second: one figure per crate, whichever compile of it ended last.
#[test]
fn a_crate_keeps_one_peak_for_each_kind_of_compile() {
    let dir = tempfile::tempdir().unwrap();
    let scheduler = scheduler(dir.path(), Duration::ZERO);
    let weights = scheduler.root.join("weights");
    let unit = |kind: &str| Unit::new("app", kind.to_owned());
    let expects = |kind: &str| scheduler.expected_bytes(unit(kind), false);
    crate::scheduler::write_peak(&weights, &unit("test"), 12 * GIB, true);
    crate::scheduler::write_peak(&weights, &unit("check"), GIB, true);
    assert_eq!(expects("test"), 12 * GIB);
    assert_eq!(expects("check"), GIB);
    assert!(scheduler.is_measured(&unit("test")));
    // Another kind's figure stands in for one never measured.
    assert_eq!(expects("lint"), GIB);
    assert!(!scheduler.is_measured(&unit("lint")));
    // A compile that failed stopped anywhere: it lowers nothing.
    crate::scheduler::write_peak(&weights, &unit("test"), GIB / 4, false);
    assert_eq!(expects("test"), 12 * GIB);
    crate::scheduler::write_peak(&weights, &unit("test"), 14 * GIB, false);
    assert_eq!(expects("test"), 14 * GIB);
    crate::scheduler::write_peak(&weights, &unit("test"), 9 * GIB, true);
    assert_eq!(expects("test"), 9 * GIB);
}

/// The third: a compile that runs without a permit was never counted.
#[test]
fn a_compile_that_takes_no_permit_counts_too() {
    let dir = tempfile::tempdir().unwrap();
    let _memory = Memory::pin(40, 64);
    let scheduler = scheduler(dir.path(), Duration::ZERO);
    write_weight(&scheduler.root.join("weights"), "app", 20 * GIB).unwrap();
    let executable = count_compile(dir.path(), true, "app", true, None);
    assert!(!executable.is_empty());
    assert!(
        scheduler.acquire_permit_expecting(1, 10 * GIB).is_none(),
        "the executable has 20 GiB to take, and 10 GiB would be left"
    );
    drop(executable);
    assert!(scheduler.acquire_permit_expecting(1, 10 * GIB).is_some());
    assert!(count_compile(dir.path(), false, "app", true, None).is_empty());
}

#[test]
fn a_compile_whose_wait_ran_out_is_counted() {
    let dir = tempfile::tempdir().unwrap();
    let _memory = Memory::pin(20, 64);
    let scheduler = scheduler(dir.path(), Duration::ZERO);
    let weights = scheduler.root.join("weights");
    write_weight(&weights, "big", 10 * GIB).unwrap();
    let running = scheduler.acquire_compile_permit("big", false).unwrap();
    // 20 - 10 - 10 is under the reserve: it gives up at once and compiles.
    let gave_up = scheduler.acquire_compile_permit("big", false).unwrap();
    assert!(gave_up._slots.is_empty());
    let survey = admission::survey(&scheduler.root, SystemTime::now());
    assert!(survey.pending > 19 * GIB, "both count: {survey:?}");
    drop((running, gave_up));
    let survey = admission::survey(&scheduler.root, SystemTime::now());
    assert_eq!(survey, Survey::default());
}

/// 100 GiB with 90 available, a compile running that still takes 30, and one
/// of 45 held back: it needs the running one to end.
fn one_held(dir: &Path) -> (Scheduler, StoreLock, Admission, Waiter) {
    let scheduler = scheduler(dir, Duration::from_secs(20));
    let slot = StoreLock::try_acquire(&scheduler.permit_path(7))
        .unwrap()
        .unwrap();
    let running = Admission::record(&scheduler.root, 30 * GIB, true).unwrap();
    let held = Waiter::start(dir, 45 * GIB, (90, 100));
    wait_until("the compile to queue", || tickets(&scheduler) == 1);
    (scheduler, slot, running, held)
}

fn admitted_at_once(scheduler: &Scheduler, expected: u64, available: u64) -> bool {
    let _memory = Memory::pin(available, 100);
    MemoryGate::at_once(&scheduler.root, 8, expected, true).admits()
}

#[test]
fn a_held_compile_keeps_its_place_in_line() {
    let dir = tempfile::tempdir().unwrap();
    let (scheduler, _slot, running, held) = one_held(dir.path());
    // 90 - 30 - 20 = 40 GiB would be left, but not with the first one's 45.
    assert!(!admitted_at_once(&scheduler, 20 * GIB, 90));
    // One of a single slot (12.5 GiB here) holds nothing back.
    assert!(admitted_at_once(&scheduler, GIB, 90));
    assert!(!held.is_admitted(Duration::ZERO));
    drop(running);
    assert!(held.is_admitted(Duration::from_secs(10)));
    assert_eq!(tickets(&scheduler), 0, "it left the line");
    held.finish();
}

/// Memory something else holds: the end of every compile would not let the
/// first one in, so it does not stop the others.
#[test]
fn a_compile_that_no_end_lets_in_holds_nobody_back() {
    let dir = tempfile::tempdir().unwrap();
    let (scheduler, _slot, running, held) = one_held(dir.path());
    drop(running);
    assert!(held.is_admitted(Duration::from_secs(10)));
    held.finish();
    let held = Waiter::start(dir.path(), 45 * GIB, (50, 100));
    wait_until("the compile to queue", || tickets(&scheduler) == 1);
    assert!(admitted_at_once(&scheduler, 20 * GIB, 50));
    assert!(!held.is_admitted(Duration::ZERO));
    // It goes on when nothing else runs, whatever the memory.
    drop(_slot);
    assert!(held.is_admitted(Duration::from_secs(10)));
    held.finish();
}

#[test]
fn a_compile_that_gives_up_leaves_the_line() {
    let dir = tempfile::tempdir().unwrap();
    let scheduler = scheduler(dir.path(), Duration::ZERO);
    let _slot = StoreLock::try_acquire(&scheduler.permit_path(7))
        .unwrap()
        .unwrap();
    let _memory = Memory::pin(10, 100);
    assert!(scheduler.acquire_permit_expecting(1, 20 * GIB).is_none());
    assert_eq!(tickets(&scheduler), 0);
    assert!(!admitted_dir(&scheduler.root).exists());
}
