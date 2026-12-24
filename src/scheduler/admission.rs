//! What the compiles that run now will still take of the machine's memory.
//!
//! A started compile leaves a record, `scheduler/admitted/<name>`, for as
//! long as it runs. The memory gate of every other compile reads the records
//! ([`survey`]) and leaves room for each one's expected peak less what its
//! compiler has already taken, which the available memory shows by itself.
//!
//! The name is `<expected bytes>-<pid>-<counter>-l`, with
//! [`MEASURED_SUFFIX`] when the peak was measured. The owner holds an
//! exclusive lock on the file until its compile ends and writes the pid of
//! each compiler it starts into it ([`note_child`]), one per line.
//!
//! Releases from before the lock leave names without `-l`. Theirs count as
//! they did: falling to nothing over [`ADMISSION_RAMP`], and removed after
//! [`ADMISSION_STALE`]. Those releases read a record of this one the same
//! way.

use std::cell::{Cell, RefCell};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

/// How long the expected peak of a compile whose compiler cannot be looked
/// at (none started yet, another system, an older release's record) counts,
/// falling linearly to nothing.
pub(super) const ADMISSION_RAMP: Duration = Duration::from_secs(60);
/// An older release's record of this age belongs to a compile that died, or
/// to one that long ago stopped counting: whoever reads it removes it.
pub(super) const ADMISSION_STALE: Duration = Duration::from_secs(600);
/// A record is created and then locked. One written to this recently counts
/// as held without a look at its lock.
const LOCK_GRACE: Duration = Duration::from_secs(2);

/// Marks a record whose owner holds its lock while the compile runs.
const LIVE_FIELD: &str = "l";
/// Ends the record of a compile admitted on a measured peak. A record
/// without it (a guessed peak) counts as unmeasured.
const MEASURED_SUFFIX: &str = "-m";

thread_local! {
    /// The record of the compile this thread runs, for [`note_child`].
    static CURRENT: RefCell<Weak<fs::File>> = const { RefCell::new(Weak::new()) };
    /// The last process this thread started. A compile that gives its permit
    /// back while it waits, frozen, and then takes a new one still runs it.
    static CHILD: Cell<Option<u32>> = const { Cell::new(None) };
}

pub(super) fn admitted_dir(root: &Path) -> PathBuf {
    root.join("admitted")
}

/// The record of a compile that runs. Dropping it removes the record.
pub(super) struct Admission {
    path: PathBuf,
    // The lock lives as long as this handle.
    _file: Arc<fs::File>,
}

impl Admission {
    pub(super) fn record(root: &Path, expected: u64, measured: bool) -> Option<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = admitted_dir(root);
        fs::create_dir_all(&dir).ok()?;
        for _ in 0..4 {
            let path = dir.join(format!(
                "{expected}-{}-{}-{LIVE_FIELD}{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
                if measured { MEASURED_SUFFIX } else { "" }
            ));
            match fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(file) => {
                    if file.try_lock().is_err() {
                        let _ = fs::remove_file(&path);
                        return None;
                    }
                    let file = Arc::new(file);
                    CURRENT.with(|current| *current.borrow_mut() = Arc::downgrade(&file));
                    if let Some(pid) = CHILD.get()
                        && matches!(memory_of(pid), Taken::Bytes { .. })
                    {
                        note_child(pid);
                    }
                    return Some(Self { path, _file: file });
                }
                // A dead process's record under a reused pid.
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Write the pid of a process this thread's compile started into its record.
/// On a thread that runs no recorded compile it is only remembered.
pub(crate) fn note_child(pid: u32) {
    CHILD.set(Some(pid));
    let file = CURRENT.with(|current| current.borrow().upgrade());
    if let Some(file) = file {
        let _ = writeln!(&*file, "{pid}");
    }
}

/// What the compiles running under one scheduler take and will take.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Survey {
    /// Bytes they are expected to take that the available memory does not
    /// show yet.
    pub(super) pending: u64,
    /// Bytes their end would give back: what their compilers hold now.
    pub(super) held: u64,
    /// Whether one of them runs on a guessed peak.
    pub(super) guessed: bool,
    /// Whether one of them holds its record's lock.
    pub(super) running: bool,
}

/// Read every record under `root` as of `now`, removing those whose compile
/// is gone. An unreadable directory counts nothing.
pub(super) fn survey(root: &Path, now: SystemTime) -> Survey {
    survey_with(root, now, memory_of)
}

fn survey_with(root: &Path, now: SystemTime, memory: impl Fn(u32) -> Taken) -> Survey {
    let mut survey = Survey::default();
    let Ok(entries) = fs::read_dir(admitted_dir(root)) else {
        return survey;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(record) = name.to_str().and_then(Record::parse) else {
            continue;
        };
        let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) else {
            continue;
        };
        // A record from the future (a clock step) counts in full.
        let age = now.duration_since(modified).unwrap_or_default();
        let ramped = Counted {
            pending: ramp_down(record.expected, age),
            held: 0,
        };
        let counted = if record.live {
            running(&entry.path(), record.expected, age, ramped, &memory)
        } else {
            (age < ADMISSION_STALE).then_some(ramped)
        };
        let Some(counted) = counted else {
            let _ = fs::remove_file(entry.path());
            continue;
        };
        survey.pending = survey.pending.saturating_add(counted.pending);
        survey.held = survey.held.saturating_add(counted.held);
        survey.guessed |= !record.measured;
        survey.running |= record.live;
    }
    survey
}

struct Record {
    expected: u64,
    live: bool,
    measured: bool,
}

impl Record {
    fn parse(name: &str) -> Option<Self> {
        let expected = name.split('-').next()?.parse().ok()?;
        Some(Self {
            expected,
            live: name.split('-').any(|field| field == LIVE_FIELD),
            measured: name.ends_with(MEASURED_SUFFIX),
        })
    }
}

/// One record's share of a [`Survey`].
struct Counted {
    pending: u64,
    held: u64,
}

/// What the compile whose locked record is at `path` counts, or `None` when
/// its owner is gone.
fn running(
    path: &Path,
    expected: u64,
    age: Duration,
    ramped: Counted,
    memory: impl Fn(u32) -> Taken,
) -> Option<Counted> {
    let Ok(mut file) = fs::File::open(path) else {
        return Some(ramped);
    };
    // Younger, a probe could keep the owner from its lock.
    if age >= LOCK_GRACE {
        match file.try_lock_shared() {
            Err(fs::TryLockError::WouldBlock) => {}
            Ok(()) => return None,
            Err(fs::TryLockError::Error(_)) => return Some(ramped),
        }
    }
    let mut text = String::new();
    if file.read_to_string(&mut text).is_err() {
        // Windows: the owner's lock keeps readers out.
        return Some(ramped);
    }
    let children: Vec<u32> = text.lines().filter_map(|pid| pid.parse().ok()).collect();
    if children.is_empty() {
        return Some(ramped);
    }
    let (mut peak, mut held) = (None, 0_u64);
    for pid in children {
        match memory(pid) {
            Taken::Bytes { peak: most, now } => {
                peak = Some(peak.unwrap_or(0).max(most));
                held = held.saturating_add(now);
            }
            Taken::Gone => {}
            Taken::Unknown => return Some(ramped),
        }
    }
    // Every compiler ended: what is left is storing its output.
    let pending = peak.map_or(0, |peak| expected.saturating_sub(peak));
    Some(Counted { pending, held })
}

fn ramp_down(expected: u64, age: Duration) -> u64 {
    let ramp = ADMISSION_RAMP.as_millis();
    let left = ramp.saturating_sub(age.as_millis());
    u64::try_from(u128::from(expected) * left / ramp.max(1)).unwrap_or(u64::MAX)
}

/// The memory of a process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Taken {
    /// The most it held so far, and what it holds now. The expected peak is
    /// a peak too, so a compile past its own counts for nothing more.
    #[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
    Bytes { peak: u64, now: u64 },
    /// It ended.
    #[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
    Gone,
    /// This system does not say.
    #[cfg_attr(all(not(test), target_os = "linux"), allow(dead_code))]
    Unknown,
}

#[cfg(target_os = "linux")]
fn memory_of(pid: u32) -> Taken {
    match fs::read_to_string(format!("/proc/{pid}/status")) {
        Ok(status) => taken_from_status(&status),
        Err(_) => Taken::Gone,
    }
}

#[cfg(not(target_os = "linux"))]
fn memory_of(_pid: u32) -> Taken {
    Taken::Unknown
}

/// `VmHWM` and `VmRSS` of a `/proc/<pid>/status`. A process that ended and
/// was not waited for yet has neither.
#[cfg(any(test, target_os = "linux"))]
fn taken_from_status(status: &str) -> Taken {
    let bytes = |name: &str| {
        let line = status.lines().find_map(|line| line.strip_prefix(name))?;
        let kib: u64 = line.split_whitespace().next()?.parse().ok()?;
        kib.checked_mul(1024)
    };
    match (bytes("VmHWM:"), bytes("VmRSS:")) {
        (Some(peak), Some(now)) => Taken::Bytes { peak, now },
        _ => Taken::Gone,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn aged(root: &Path, name: &str, text: &str, now: SystemTime, age: Duration) -> PathBuf {
        let path = admitted_dir(root).join(name);
        fs::create_dir_all(admitted_dir(root)).unwrap();
        fs::write(&path, text).unwrap();
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(now - age).unwrap();
        path
    }

    #[test]
    fn an_older_releases_records_count_less_as_they_age_and_stale_ones_go() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let now = SystemTime::now();
        aged(root, "1000-1-0-m", "", now, Duration::ZERO);
        aged(root, "1000-1-1-m", "", now, ADMISSION_RAMP / 2);
        let done = aged(root, "1000-1-2-m", "", now, ADMISSION_RAMP);
        let stale = aged(root, "1000-1-3", "", now, ADMISSION_STALE);
        aged(root, "junk", "", now, Duration::ZERO);
        let expected = Survey {
            pending: 1500,
            ..Survey::default()
        };
        assert_eq!(survey(root, now), expected);
        assert!(!stale.exists(), "a stale record goes");
        assert!(done.exists());
        aged(root, "0-1-4", "", now, Duration::ZERO);
        assert!(survey(root, now).guessed);
        assert_eq!(survey(&root.join("missing"), now), Survey::default());
    }

    #[test]
    fn a_locked_record_counts_what_its_compiler_has_yet_to_take() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let running = Admission::record(root, 20 * GIB, true).unwrap();
        let later = SystemTime::now() + Duration::from_secs(1200);
        let seen = |memory: fn(u32) -> Taken| survey_with(root, later, memory);
        // No compiler yet: it counts as one nobody can look at.
        assert_eq!(seen(|_| Taken::Gone).pending, 0);
        note_child(7);
        note_child(8);
        let survey = seen(|pid| match pid {
            7 => Taken::Bytes {
                peak: 5 * GIB,
                now: 2 * GIB,
            },
            _ => Taken::Bytes {
                peak: GIB,
                now: GIB,
            },
        });
        if cfg!(windows) {
            return; // The lock keeps readers out: the ramp counts instead.
        }
        let expected = Survey {
            pending: 15 * GIB,
            held: 3 * GIB,
            guessed: false,
            running: true,
        };
        assert_eq!(survey, expected);
        // Past its expected peak, and after its end, it takes nothing more.
        let past = seen(|_| Taken::Bytes {
            peak: 21 * GIB,
            now: 9 * GIB,
        });
        assert_eq!((past.pending, past.held), (0, 18 * GIB));
        assert_eq!(seen(|_| Taken::Gone).pending, 0);
        // A system that does not say: the ramp, long run out.
        assert_eq!(seen(|_| Taken::Unknown).pending, 0);
        drop(running);
        note_child(9);
        assert_eq!(seen(|_| Taken::Gone), Survey::default());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_record_takes_over_the_compiler_that_still_runs() {
        let dir = tempfile::tempdir().unwrap();
        let read = |record: &Admission| fs::read_to_string(&record.path).unwrap();
        let first = Admission::record(dir.path(), GIB, true).unwrap();
        note_child(std::process::id());
        drop(first);
        let second = Admission::record(dir.path(), GIB, true).unwrap();
        assert_eq!(read(&second), format!("{}\n", std::process::id()));
        // One that ended is not taken over: the next compile has none yet.
        note_child(u32::MAX);
        let third = Admission::record(dir.path(), GIB, true).unwrap();
        assert_eq!(read(&third), "");
    }

    #[test]
    fn a_record_whose_owner_died_goes_once_it_is_not_new() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let new = aged(dir.path(), "1000-1-0-l-m", "", now, Duration::ZERO);
        let dead = aged(dir.path(), "1000-1-1-l-m", "", now, LOCK_GRACE);
        let expected = Survey {
            pending: 1000,
            held: 0,
            guessed: false,
            running: true,
        };
        assert_eq!(survey(dir.path(), now), expected);
        assert!(new.exists());
        assert!(!dead.exists());
    }

    #[test]
    fn a_process_status_gives_its_peak_and_what_it_holds() {
        let status = "Name:\trustc\nVmHWM:\t    2048 kB\nVmRSS:\t    1024 kB\n";
        let taken = Taken::Bytes {
            peak: 2 << 20,
            now: 1 << 20,
        };
        assert_eq!(taken_from_status(status), taken);
        assert_eq!(
            taken_from_status("Name:\trustc\nState:\tZ (zombie)\n"),
            Taken::Gone
        );
    }
}
