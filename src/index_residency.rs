//! Keeps the store's index in the page cache while the machine has room.
//!
//! Every hit reads the index several times before its compiler would have
//! started: the unit's input prediction, its entry, the file-hash memo. Each
//! read is a page or two of a file that grows to gigabytes, and on a machine
//! whose builds stream hundreds of gigabytes through the page cache those
//! pages are the first to go: they are read once per unit, long ago, while
//! the builds' own files are fresh. On a 196 GB build machine with 175 GB
//! available, three quarters of a 6.7 GB index had left the cache in a busy
//! hour. A read of an evicted page waits for the disk, and on a disk busy
//! with the builds' writes that wait is 100-300 ms, for every unit reading
//! at that moment: a warm build of 900 units spent 6.1 s in 1,967 prediction
//! reads (p99 121 ms), against 0.1 s (p99 0.3 ms) with the index cached.
//!
//! So the daemon looks at which of the index's pages are resident
//! (`mincore` on a read-only mapping, which reads nothing) and reads the
//! missing ones back, a bounded amount per pass, below normal priority. It
//! reads each twice: a page read once lands on the kernel's inactive list,
//! which the builds' streaming turns over in minutes (a 6.7 GB index read
//! once was a third resident two minutes later), while a second read moves
//! it to the active list, which ages far more slowly. It does so only while
//! the machine's available memory is many times the index's size: on a
//! machine with little room the builds need the memory more than the index
//! needs the speed, and the kernel's choice stands.
//!
//! The active list does not keep a page for good, though. The kernel moves
//! file pages off its tail whatever their use (only mapped executables are
//! spared), and a page that is not read twice during its minute or two on
//! the inactive list then goes. Pages read back in one pass reach that tail
//! together, one turnover of the active list later (15-25 minutes on a busy
//! evening of the same machine), so the keeper found 3-6 GB of the index
//! gone at once several times an hour and read 18-24 GB an hour back from
//! the disk. So each pass also marks every page that is still resident
//! used, twice, from memory: a page the builds pushed to the inactive
//! list moves back to the active list before it is evicted, and the disk is
//! read only for what slipped out anyway. (Faulting the pages into a fresh mapping with
//! `MADV_POPULATE_READ` costs a third as much but did not keep them: on the
//! same machine a 1 GiB file marked that way lost 97 % in its wave, one read
//! a page 5 %.)
//!
//! Once a pass was not often enough. A page the active list lets go of
//! keeps its referenced mark, so one read on the inactive list takes it
//! back, but an unmapped page that reaches the inactive list's tail goes
//! whatever its marks, and on the build machine that list held about 12 GB
//! of a 160 GB page cache: in a wave it turns over in less than a pass. Over
//! 25 h of a 3.9 GB index the keeper read 471 GiB back, and 322 of its
//! passes found 1 GiB or more gone 30-60 s after the one before. So between
//! passes the keeper touches the resident pages every [`TOUCH_INTERVAL`],
//! reading nothing back; with `sendfile` to `/dev/null`, which marks the
//! pages without copying them, that costs less than one pass's touches by a
//! byte a page did. (Five 1 GiB files on the same machine, KACHE-1202HF: a
//! touch every 30 s, by either way, lost 2-3 times what one every 10 s lost
//! over 151 passes, 16 of them in waves.)
//!
//! The keeper holds each file open for the daemon's life. Closing any
//! descriptor of a file drops every POSIX lock the process holds on it,
//! SQLite's own included, so a descriptor of a file since replaced is kept
//! too, never closed.
//!
//! When what one pass read back is missing again at the next (a host taking
//! back an idle guest's memory), the keeper doubles its wait, up to
//! [`MAX_INTERVAL`], until what a pass read back stays again. It asks about
//! the pages it read itself, not the index as a whole: a build machine's
//! waves push other parts of the index out while what a pass read back
//! stays, and judged by the whole index (missing bytes that shrank by less
//! than half the read-back) the keeper backed off 14 times in 2.4 busy
//! hours, waiting 35 minutes more, 25 of them with less than 85 % of the
//! index in memory (a hit's key took 2.2x as long then as with 95 % at the
//! same CPU load, though a wave's disk traffic slows its hashing too). Only
//! the pages a pass found missing count: the resident gaps a merged span
//! reads as well would count as kept whatever became of the rest. And
//! while no build has
//! asked the daemon anything for [`QUIET_FOR`] it reads nothing back at all:
//! the index is read only for hits, and on a quiet machine a missing page
//! costs a quiet disk's read, not a busy one's. On the build machine a host
//! that took an idle guest's page cache back (all but 1 GiB of it) took each
//! pass's read-back again before the next, 7.5 GiB an hour at the longest
//! wait, read for no hit. The first pass after a build asks again reads.
//!
//! That first pass starts a catch-up: it runs as soon as the build asks
//! (the keeper looks every [`QUIET_POLL`] while quiet), not at its next
//! tick, and while each pass reads a whole budget the next follows as long
//! after it as it took (at least [`CATCH_UP_INTERVAL`], at most
//! [`CATCH_UP_WAIT_MAX`]), up to one index's
//! worth in all (the index and its write-ahead log, dead frames included;
//! the last pass may read up to one budget past it), then the usual pace
//! again. A quiet spell on the build machine leaves the index
//! nearly all out of memory (3,509 of 3,517 MiB after 162 quiet minutes on
//! 12-04), and at a budget every [`CHECK_INTERVAL`] the first builds
//! waited a median 93 s (up to 194 s for 6.8 GB with a large log) for it:
//! 11 such starts in 2.5 days, the first pass 7-31 s in, and in 3 of them
//! the hits' keys took 62-66 ms on average for their first 90 s against
//! 6-21 ms with the index in memory. On the same machine under load (3.5
//! and 6.8 GiB scratch files evicted, simulated hits reading random pages)
//! a catch-up had them back in 13-23 and 34-46 s, against 112-124 and
//! 215-222 s at the usual pace, and held a hit at most 1.0 s (up to 3.8 s
//! at the usual pace). Passes of a budget rather than one pass of
//! everything: one pass of 6.8 GiB took 18-77 s and held a hit up to
//! 2.3 s, and each pass reads its budget twice while the first read is
//! still fresh. The daemon's first pass starts one too (after a reboot the
//! index is cold). A host that takes the pages straight back shows in the
//! next pass's recheck: the back-off above applies and ends the catch-up.
//! So does a pass refused for room; the catch-up then starts again with the
//! first pass that has room, however long after the quiet spell, since the
//! index went cold meanwhile all the same. The wait between its passes is
//! the pass's own time, up to [`CATCH_UP_WAIT_MAX`], so that a fast disk
//! is kept at most about half busy: with no I/O scheduler (the build
//! machine's) the keeper's nice does not lower its reads below the
//! builds', whose first hits read their blobs from the same disk. Not
//! longer: on a disk busy enough that a pass takes many seconds the index
//! is what the hits wait for. With the wait as long as each pass (3.5 GiB
//! evicted, the same load, 15 runs each, KACHE-1204BD) the catch-up took a
//! median 35 s and up to 93 s, against 27 s and 41 s with 1 s waits: its
//! waits alone added 16 s at the median and 44 s at the 90th percentile,
//! against 4 s and 4 s, more than its reads saved (19 s of passes at the
//! median against 24 s), and the hits waited 72 s in all over the first
//! minute against 41 s. The long waits did spare the disk: random reads of
//! another cold file on it (6 runs each) took 13 ms on average against
//! 24 ms (p99 207 against 273 ms), and that is what the cap gives up.
//! Capped at 2 s the waits added 7 s at most; the capped runs' warm-up
//! itself drew the busiest disk of the three and says little. (The
//! 13-46 s figures further up waited 1 s after every pass;
//! each pass's time is in its line, `pass_ms`.)

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How often the daemon looks.
pub(crate) const CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// How often the daemon marks the index's resident pages used between
/// passes (module docs: touched every 10 s rather than every 30 s, a file
/// lost a third to a half as much in waves).
pub(crate) const TOUCH_INTERVAL: Duration = Duration::from_secs(10);

/// The longest the keeper waits between passes while it backs off.
const MAX_INTERVAL: Duration = Duration::from_secs(8 * 60);

/// A read-back at least this large that the next pass finds mostly missing
/// again makes the keeper back off.
const BACKOFF_FLOOR_BYTES: u64 = 64 << 20;

/// The most a pass asks the kernel to read back, over every file.
const PASS_BUDGET_BYTES: u64 = 1 << 30;

/// The index is kept resident only while the machine's available memory is
/// at least this many times its size...
const ROOM_FACTOR: u64 = 8;

/// ...and at least this much.
const ROOM_FLOOR_BYTES: u64 = 16 << 30;

/// How long no build may have asked the daemon anything before a pass
/// reads nothing back.
pub(crate) const QUIET_FOR: Duration = Duration::from_secs(10 * 60);

/// The shortest wait between the passes of a catch-up after a quiet
/// spell.
pub(crate) const CATCH_UP_INTERVAL: Duration = Duration::from_secs(1);

/// How often a keeper waiting out a quiet spell looks for the first build
/// (an atomic read of the daemon's request clock).
const QUIET_POLL: Duration = Duration::from_secs(1);

/// The longest wait between the passes of a catch-up, however long a
/// pass took (module docs).
const CATCH_UP_WAIT_MAX: Duration = Duration::from_secs(2);

// `Duration::clamp` panics on bounds the wrong way round.
const _: () = assert!(CATCH_UP_INTERVAL.as_millis() <= CATCH_UP_WAIT_MAX.as_millis());

/// The wait after a catch-up's pass that took `took`: as long again, at
/// least [`CATCH_UP_INTERVAL`] and at most [`CATCH_UP_WAIT_MAX`] (module
/// docs).
fn catch_up_wait(took: Duration) -> Duration {
    took.clamp(CATCH_UP_INTERVAL, CATCH_UP_WAIT_MAX)
}

/// Missing pages closer than this are asked for in one request.
const MERGE_GAP_BYTES: u64 = 256 << 10;

/// What one pass found and did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pass {
    /// Bytes of the files looked at.
    pub(crate) file_bytes: u64,
    /// Of those, bytes of the spans not in the page cache, with the cached
    /// gaps under [`MERGE_GAP_BYTES`] between them that a read-back reads.
    pub(crate) missing_bytes: u64,
    /// Bytes read back (at most the keeper's budget, [`PASS_BUDGET_BYTES`]
    /// but in tests).
    pub(crate) read_bytes: u64,
    /// Bytes of the resident pages touched (marked used).
    pub(crate) touched_bytes: u64,
    /// Bytes of the previous pass's read-back looked at again (those of a
    /// file since replaced are not).
    pub(crate) rechecked_bytes: u64,
    /// Of those, bytes still in the page cache.
    pub(crate) kept_bytes: u64,
    /// The pass was part of a catch-up: the first after a quiet spell (or
    /// the daemon's first) or one of those right after it.
    pub(crate) catching_up: bool,
}

/// Why a pass did nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Skipped {
    /// `KACHE_KEEP_INDEX_RESIDENT=0`.
    Off,
    /// Available memory is under the room the index needs.
    NoRoom { available: u64, needed: u64 },
    /// No build has asked the daemon anything for [`QUIET_FOR`].
    Quiet,
    /// No index yet, or memory could not be read.
    Unknown,
}

/// Whether `KACHE_KEEP_INDEX_RESIDENT` leaves the keeper on (anything but
/// `0`, `false`, `off` or `no`).
pub(crate) fn enabled(value: Option<&str>) -> bool {
    !matches!(
        value
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

/// The room the index's `bytes` need before the keeper holds them.
pub(crate) fn room_needed(bytes: u64) -> u64 {
    bytes.saturating_mul(ROOM_FACTOR).max(ROOM_FLOOR_BYTES)
}

/// The index file and its write-ahead log.
pub(crate) fn index_files(db_path: &Path) -> [PathBuf; 2] {
    let mut wal = db_path.as_os_str().to_owned();
    wal.push("-wal");
    [db_path.to_path_buf(), PathBuf::from(wal)]
}

/// How long to wait after `pass`, given the wait that led here. Twice as
/// long, up to [`MAX_INTERVAL`], when the pass looked again at
/// [`BACKOFF_FLOOR_BYTES`] or more of what the pass before it read back and
/// less than half of that is still in the page cache; [`CHECK_INTERVAL`]
/// otherwise, and after a pass that did nothing.
pub(crate) fn next_interval(waited: Duration, pass: Option<&Pass>) -> Duration {
    let Some(pass) = pass else {
        return CHECK_INTERVAL;
    };
    if pass.rechecked_bytes >= BACKOFF_FLOOR_BYTES
        && pass.kept_bytes.saturating_mul(2) < pass.rechecked_bytes
    {
        (waited * 2).min(MAX_INTERVAL)
    } else {
        CHECK_INTERVAL
    }
}

/// A span a pass read back, for the next pass to look at again: the file
/// (by index and inode) and the bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReadBack {
    index: usize,
    dev: u64,
    ino: u64,
    offset: u64,
    len: u64,
}

/// Bytes of the pages in `offset..offset + len` that `pages` (mincore's
/// answer, one byte a page of `page` bytes) says are resident, and the
/// bytes of the span that lie in the file (`pages` long).
fn resident_in(pages: &[u8], page: u64, offset: u64, len: u64) -> (u64, u64) {
    let end = offset.saturating_add(len).min(pages.len() as u64 * page);
    if end <= offset {
        return (0, 0);
    }
    let first = usize::try_from(offset / page).unwrap_or(usize::MAX);
    let last = usize::try_from(end.div_ceil(page)).unwrap_or(usize::MAX);
    let resident_pages = pages.get(first..last).map_or(0, |span| {
        span.iter().filter(|&&flags| resident(flags)).count()
    });
    let kept = (resident_pages as u64 * page).min(end - offset);
    (kept, end - offset)
}

/// The parts of `runs` (sorted, apart) inside `offset..offset + len`.
/// Binary search to the first run that ends past `offset`, so a pass over
/// many scattered runs stays linear.
fn within(runs: &[(u64, u64)], offset: u64, len: u64) -> Vec<(u64, u64)> {
    let end = offset.saturating_add(len);
    let first = runs.partition_point(|&(start, run)| start.saturating_add(run) <= offset);
    runs[first..]
        .iter()
        .take_while(|&&(start, _)| start < end)
        .filter_map(|&(start, run)| {
            let (from, to) = (start.max(offset), start.saturating_add(run).min(end));
            (from < to).then(|| (from, to - from))
        })
        .collect()
}

/// An index file the keeper holds open, and the inode it is.
struct Held {
    file: File,
    dev: u64,
    ino: u64,
}

/// The keeper's files and what its last pass found.
pub(crate) struct Keeper {
    paths: [PathBuf; 2],
    held: [Option<Held>; 2],
    /// Descriptors of index files since replaced, never closed (module
    /// docs).
    retired: Vec<File>,
    interval: Duration,
    /// What the last pass read back, which the next looks at again.
    read_back: Vec<ReadBack>,
    /// The most a pass reads back while builds keep asking.
    budget: u64,
    /// No pass has worked since the last quiet spell (or since the daemon
    /// started): the next one that does starts a catch-up, after any number
    /// of passes refused for room.
    after_quiet: bool,
    /// Bytes a catch-up may still read back: one index's worth from its
    /// first pass (its last pass reads a whole budget even when less is
    /// left), 0 when none runs.
    catch_up_left: u64,
    /// The keeper's last look found the machine quiet (or it has not looked
    /// yet): the first build since then is waited for, not the next tick.
    found_quiet: bool,
}

impl Keeper {
    pub(crate) fn new(db_path: &Path) -> Self {
        Self::with_budget(db_path, PASS_BUDGET_BYTES)
    }

    /// A keeper whose busy passes read back at most `budget` bytes.
    fn with_budget(db_path: &Path, budget: u64) -> Self {
        Self {
            paths: index_files(db_path),
            held: [None, None],
            retired: Vec::new(),
            interval: CHECK_INTERVAL,
            read_back: Vec::new(),
            budget,
            after_quiet: true,
            catch_up_left: 0,
            found_quiet: true,
        }
    }

    /// Whether the keeper's last look (a pass or a touch) found the machine
    /// quiet, or it has not looked yet: the next pass starts a catch-up,
    /// which [`wait_for_the_pass`] runs as soon as a build asks, not at the
    /// next tick. A look refused for anything else (room, an index not made
    /// yet) waits as usual: a refusal is no reason to look again at once.
    pub(crate) fn waiting_for_a_build(&self) -> bool {
        self.found_quiet
    }

    /// One pass, then how long to wait before the next. `quiet` is how long
    /// no build has asked the daemon anything.
    pub(crate) fn tick(&mut self, available: Option<u64>, quiet: Duration) -> Duration {
        let started = Instant::now();
        let pass = self.keep_resident(available, quiet).ok();
        let took = started.elapsed();
        if let Some(pass) = &pass
            && worth_a_line(pass)
        {
            tracing::info!(
                index_mib = pass.file_bytes >> 20,
                missing_mib = pass.missing_bytes >> 20,
                read_mib = pass.read_bytes >> 20,
                touched_mib = pass.touched_bytes >> 20,
                rechecked_mib = pass.rechecked_bytes >> 20,
                kept_mib = pass.kept_bytes >> 20,
                catching_up = pass.catching_up,
                pass_ms = u64::try_from(took.as_millis()).unwrap_or(u64::MAX),
                "index pages read back into memory"
            );
        }
        // A back-off doubles at least the usual wait, not a catch-up's.
        self.interval = next_interval(self.interval.max(CHECK_INTERVAL), pass.as_ref());
        if self.interval != CHECK_INTERVAL || pass.is_none() {
            self.catch_up_left = 0;
        }
        if self.catch_up_left > 0 {
            self.interval = catch_up_wait(took);
        }
        self.interval
    }

    /// The held files that exist, by index, with their lengths. A path that
    /// names another inode than the one held is opened again, and the old
    /// descriptor goes to [`retire`].
    fn refresh(&mut self) -> Vec<(usize, u64)> {
        let mut found = Vec::new();
        for (index, path) in self.paths.iter().enumerate() {
            let Ok(meta) = std::fs::metadata(path) else {
                continue;
            };
            let same = self.held[index]
                .as_ref()
                .is_some_and(|held| held.dev == meta.dev() && held.ino == meta.ino());
            if !same {
                let Ok(file) = File::open(path) else {
                    continue;
                };
                let Ok(opened) = file.metadata() else {
                    retire(&mut self.retired, index, file);
                    continue;
                };
                let held = Held {
                    file,
                    dev: opened.dev(),
                    ino: opened.ino(),
                };
                if let Some(old) = self.held[index].replace(held) {
                    retire(&mut self.retired, index, old.file);
                }
            }
            if let Some(held) = &self.held[index]
                && let Ok(meta) = held.file.metadata()
            {
                found.push((index, meta.len()));
            }
        }
        found
    }

    /// The held files that exist, with their lengths, if the keeper may work
    /// on them: it is on, a build asked the daemon something less than
    /// [`QUIET_FOR`] ago (`quiet`), and `available` memory leaves room for
    /// them.
    fn files_to_keep(
        &mut self,
        available: Option<u64>,
        quiet: Duration,
    ) -> Result<Vec<(usize, u64)>, Skipped> {
        self.found_quiet = false;
        if !enabled(std::env::var("KACHE_KEEP_INDEX_RESIDENT").ok().as_deref()) {
            return Err(Skipped::Off);
        }
        if quiet >= QUIET_FOR {
            self.after_quiet = true;
            self.found_quiet = true;
            return Err(Skipped::Quiet);
        }
        let files = self.refresh();
        let total: u64 = files.iter().map(|(_, len)| len).sum();
        let Some(available) = available else {
            return Err(Skipped::Unknown);
        };
        if total == 0 {
            return Err(Skipped::Unknown);
        }
        let needed = room_needed(total);
        if available < needed {
            return Err(Skipped::NoRoom { available, needed });
        }
        Ok(files)
    }

    /// Between passes, every [`TOUCH_INTERVAL`]: mark the resident pages of
    /// the index's files used again, reading nothing back, under the rules
    /// of a pass. Returns the bytes touched. What the last pass read back
    /// stays for the next pass to look at again.
    pub(crate) fn touch(
        &mut self,
        available: Option<u64>,
        quiet: Duration,
    ) -> Result<u64, Skipped> {
        let files = self.files_to_keep(available, quiet)?;
        let mut touched = 0;
        for (index, len) in files {
            let Some(held) = &self.held[index] else {
                continue;
            };
            if let Ok(found) = residency(&held.file, len) {
                touched += found.touched;
            }
        }
        Ok(touched)
    }

    /// One pass over the index's files, if `available` memory leaves room
    /// for them and a build asked the daemon something less than
    /// [`QUIET_FOR`] ago (`quiet`).
    fn keep_resident(&mut self, available: Option<u64>, quiet: Duration) -> Result<Pass, Skipped> {
        // A pass that does nothing forgets the last read-back: the next one
        // starts afresh, as after a quiet spell.
        let rechecks = std::mem::take(&mut self.read_back);
        let files = self.files_to_keep(available, quiet)?;
        let starts = std::mem::take(&mut self.after_quiet);
        let mut pass = Pass {
            catching_up: starts || self.catch_up_left > 0,
            ..Pass::default()
        };
        let mut budget = self.budget;
        let mut reads: Vec<(&File, u64, u64)> = Vec::new();
        let mut read_back = Vec::new();
        for (index, len) in files {
            let Some(held) = &self.held[index] else {
                continue;
            };
            let Ok(found) = residency(&held.file, len) else {
                continue;
            };
            pass.file_bytes += len;
            pass.touched_bytes += found.touched;
            for span in rechecks
                .iter()
                .filter(|span| (span.index, span.dev, span.ino) == (index, held.dev, held.ino))
            {
                let (kept, looked) = resident_in(&found.pages, found.page, span.offset, span.len);
                pass.kept_bytes += kept;
                pass.rechecked_bytes += looked;
            }
            let missing = runs_of(&found.pages, found.page);
            let runs = merge(&missing, MERGE_GAP_BYTES);
            pass.missing_bytes += runs.iter().map(|(_, run)| run).sum::<u64>();
            for (offset, ask) in take(&mut budget, &runs) {
                reads.push((&held.file, offset, ask));
                // Only the pages that were missing: the resident gaps a
                // merged span reads too would count as kept whatever
                // happened to the rest.
                for (offset, len) in within(&missing, offset, ask) {
                    read_back.push(ReadBack {
                        index,
                        dev: held.dev,
                        ino: held.ino,
                        offset,
                        len,
                    });
                }
            }
        }
        pass.read_bytes = read_twice(&reads);
        drop(reads);
        self.read_back = read_back;
        // A catch-up (module docs) goes on while each pass reads a whole
        // budget, up to one index's worth from its first pass.
        if starts {
            self.catch_up_left = pass.file_bytes;
        }
        if pass.read_bytes < self.budget {
            self.catch_up_left = 0;
        }
        self.catch_up_left = self.catch_up_left.saturating_sub(pass.read_bytes);
        Ok(pass)
    }
}

/// Put away the descriptor of a replaced file: the index's (`index` 0) is
/// kept open in `retired`, since closing it would drop SQLite's locks; the
/// WAL's is closed, since SQLite takes no lock on the WAL file itself and a
/// kept descriptor would hold a deleted log's blocks.
fn retire(retired: &mut Vec<File>, index: usize, file: File) {
    if index == 0 {
        retired.push(file);
    }
}

/// The machine's available memory from `/proc/meminfo`'s text, in bytes.
pub(crate) fn mem_available(meminfo: &str) -> Option<u64> {
    let kib: u64 = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    kib.checked_mul(1024)
}

/// Whether a pass read enough to say so in the log (64 MiB or more): the
/// small passes of a quiet machine would fill it.
pub(crate) fn worth_a_line(pass: &Pass) -> bool {
    pass.read_bytes >= 64 << 20
}

/// Wait out `wait` before the keeper's next pass (`sleep` sleeps). Between
/// passes it touches the resident pages every [`TOUCH_INTERVAL`] (none at
/// the end, where the pass is). While its last look found the machine quiet
/// it looks every [`QUIET_POLL`] for the first build instead, and the wait
/// ends there: that build's pass runs at once.
fn wait_for_the_pass(
    keeper: &mut Keeper,
    wait: Duration,
    quiet: &impl Fn() -> Duration,
    available: &impl Fn() -> Option<u64>,
    sleep: &mut impl FnMut(Duration),
) {
    let mut waited = Duration::ZERO;
    while waited < wait {
        if keeper.waiting_for_a_build() {
            sleep(QUIET_POLL);
            waited += QUIET_POLL;
            if quiet() < QUIET_FOR {
                return;
            }
            continue;
        }
        let step = TOUCH_INTERVAL.min(wait - waited);
        sleep(step);
        waited += step;
        if waited < wait {
            let _ = keeper.touch(available(), quiet());
        }
    }
}

/// Nice of the keeper's thread: below the builds, which no pass should slow.
const KEEPER_NICE: libc::c_int = 10;

/// Start the keeper for the index at `db_path`: a thread of its own, at a
/// lower priority, for the daemon's life. `quiet` says how long no build has
/// asked the daemon anything. Only the thread is here: each wait is
/// [`wait_for_the_pass`] and each pass [`Keeper::tick`], which the tests
/// drive.
#[mutants::skip]
pub(crate) fn spawn(db_path: &Path, quiet: impl Fn() -> Duration + Send + 'static) {
    // Never dropped, even if the thread unwinds: dropping it would close the
    // index's descriptors (module docs).
    let mut keeper = std::mem::ManuallyDrop::new(Keeper::new(db_path));
    let started = std::thread::Builder::new()
        .name("kache-index-keeper".into())
        .spawn(move || {
            // SAFETY: gettid and setpriority take no pointers and act on
            // this thread alone; a refusal leaves its inherited priority.
            unsafe {
                let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
                if libc::getpriority(libc::PRIO_PROCESS, tid) < KEEPER_NICE {
                    libc::setpriority(libc::PRIO_PROCESS, tid, KEEPER_NICE);
                }
            }
            let available = || {
                std::fs::read_to_string("/proc/meminfo")
                    .ok()
                    .and_then(|text| mem_available(&text))
            };
            let mut wait = CHECK_INTERVAL;
            loop {
                wait_for_the_pass(
                    &mut keeper,
                    wait,
                    &quiet,
                    &available,
                    &mut std::thread::sleep,
                );
                wait = keeper.tick(available(), quiet());
            }
        });
    if let Err(error) = started {
        tracing::warn!("could not start the index keeper: {error}");
    }
}

/// Runs of `file`'s pages not in the page cache, as (offset, length) in
/// bytes. Reads none of them from the disk (and marks the resident ones
/// used, as every look does).
#[cfg(test)]
fn missing_runs(file: &File, len: u64) -> io::Result<Vec<(u64, u64)>> {
    let found = residency(file, len)?;
    Ok(runs_of(&found.pages, found.page))
}

/// Whether `mincore`'s byte for a page says it is in the page cache. Only
/// the lowest bit counts; the kernel may set others.
fn resident(flags: u8) -> bool {
    flags & 1 == 1
}

/// Mark each page of `file` that `pages` (one byte a page of `page` bytes,
/// `mincore`'s answer) says is in the page cache used, in two sweeps, and
/// return how many bytes the first touched. A read marks its page used, and
/// a page on the inactive list marked twice moves back to the active list
/// at once; the kernel marks a page only once for reads of the same page in
/// a row, hence two sweeps rather than two reads. (One sweep a pass lost
/// 40 % of a file in a wave where the inactive list held a page for about
/// two passes: marked once there, it was evicted before the next.) A read,
/// not a load through a mapping: a load past the end of a file that shrank
/// meanwhile (a `VACUUM`) would raise `SIGBUS`.
fn touch_resident(file: &File, pages: &[u8], page: u64) -> u64 {
    let Some(touched) = touch_sweep(file, pages, page) else {
        return 0;
    };
    touch_sweep(file, pages, page);
    touched
}

/// One sweep of [`touch_resident`]: each run of resident pages sent to
/// `/dev/null` with `sendfile`, which marks every page used as it passes and
/// copies nothing to the daemon. A 4 GB index cost about 2 s of CPU a pass
/// read a byte a page (two `preadv2` calls each), about a tenth of that
/// sent, which is what lets the keeper touch every [`TOUCH_INTERVAL`]. A
/// page evicted since `mincore` looked is read from the disk on the way
/// (there is no `RWF_NOWAIT` for `sendfile`); the window is a sweep long.
/// `None`: nothing to send to, or a refusal, which stops the sweep.
fn touch_sweep(file: &File, pages: &[u8], page: u64) -> Option<u64> {
    let sink = sink()?;
    let mut touched = 0;
    for (offset, len) in runs_where(pages, page, true) {
        touched += send(sink, file, offset, len)?;
    }
    Some(touched)
}

/// Where touches send their pages: `/dev/null`, kept open for the daemon's
/// life once it opened. A failed open is tried again at the next touch
/// rather than kept: a descriptor limit reached once would otherwise stop
/// every touch for good, without a word.
fn sink() -> Option<&'static File> {
    static SINK: std::sync::OnceLock<File> = std::sync::OnceLock::new();
    if let Some(sink) = SINK.get() {
        return Some(sink);
    }
    let opened = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/null")
        .ok()?;
    Some(SINK.get_or_init(|| opened))
}

/// Send `len` bytes of `file` from `offset` to `sink` and return how many
/// went: fewer at the end of a file that shrank since `mincore` looked,
/// `None` when the kernel refuses.
fn send(sink: &File, file: &File, offset: u64, len: u64) -> Option<u64> {
    let mut at = libc::off_t::try_from(offset).ok()?;
    let mut sent = 0u64;
    while sent < len {
        let want = usize::try_from(len - sent)
            .unwrap_or(usize::MAX)
            .min(1 << 30);
        // SAFETY: both descriptors are open files the caller holds for the
        // call, and `at` is a live off_t the kernel reads and advances.
        let went = unsafe { libc::sendfile(sink.as_raw_fd(), file.as_raw_fd(), &mut at, want) };
        match went {
            0 => break,
            went if went > 0 => sent += went as u64,
            _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
            _ => return None,
        }
    }
    Some(sent)
}

/// What [`residency`] found.
struct Residency {
    /// One byte per page of the file; the lowest bit says it is cached.
    pages: Vec<u8>,
    /// The page size.
    page: u64,
    /// Bytes of the resident pages marked used.
    touched: u64,
}

/// Which pages of `file` (its first `len` bytes) are in the page cache,
/// reading none from the disk, and each resident one marked used, twice,
/// from memory ([`touch_resident`]).
fn residency(file: &File, len: u64) -> io::Result<Residency> {
    if len == 0 {
        return Ok(Residency {
            pages: Vec::new(),
            page: 4096,
            touched: 0,
        });
    }
    // SAFETY: sysconf has no preconditions.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
    let map_len = usize::try_from(len).map_err(|_| io::Error::other("index too large to map"))?;
    // SAFETY: a fresh read-only shared mapping of an open file the caller
    // owns for the call; nothing loads through it (mincore only asks the
    // kernel about it), so a concurrent writer or truncation cannot fault
    // here, and it is unmapped below.
    let addr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            map_len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        )
    };
    if addr == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    let pages = len.div_ceil(page);
    let mut vec = vec![0u8; usize::try_from(pages).unwrap_or(0)];
    // SAFETY: `addr` is the page-aligned start of the `map_len`-byte mapping
    // made above, and `vec` holds one byte per page of it, as mincore needs.
    let rc = unsafe { libc::mincore(addr, map_len, vec.as_mut_ptr().cast()) };
    if rc != 0 {
        let error = io::Error::last_os_error();
        // SAFETY: the mapping made above, unmapped once; nothing refers to it.
        unsafe {
            libc::munmap(addr, map_len);
        }
        return Err(error);
    }
    // SAFETY: the mapping made above, unmapped once; nothing refers to it.
    unsafe {
        libc::munmap(addr, map_len);
    }
    let touched = touch_resident(file, &vec, page);
    Ok(Residency {
        pages: vec,
        page,
        touched,
    })
}

/// The (offset, length) runs of pages whose resident bit is clear.
fn runs_of(vec: &[u8], page: u64) -> Vec<(u64, u64)> {
    runs_where(vec, page, false)
}

/// The (offset, length) runs of pages whose resident bit is `set`.
fn runs_where(vec: &[u8], page: u64, set: bool) -> Vec<(u64, u64)> {
    let mut runs = Vec::new();
    let mut start = None;
    for (index, &flags) in vec.iter().enumerate() {
        let index = index as u64;
        match (resident(flags) == set, start) {
            (true, None) => start = Some(index),
            (false, Some(first)) => {
                runs.push((first * page, (index - first) * page));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(first) = start {
        runs.push((first * page, (vec.len() as u64 - first) * page));
    }
    runs
}

/// The spans a pass reads back: the runs of missing pages, those less than
/// [`MERGE_GAP_BYTES`] apart joined.
#[cfg(test)]
fn spans(pages: &[u8], page: u64) -> Vec<(u64, u64)> {
    merge(&runs_of(pages, page), MERGE_GAP_BYTES)
}

/// `runs` with gaps under `gap` bytes between them joined.
fn merge(runs: &[(u64, u64)], gap: u64) -> Vec<(u64, u64)> {
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for &(offset, len) in runs {
        match merged.last_mut() {
            Some((first, total)) if offset <= *first + *total + gap => {
                *total = offset + len - *first;
            }
            _ => merged.push((offset, len)),
        }
    }
    merged
}

/// The reads of `runs` that `budget` still allows, taken from it.
fn take(budget: &mut u64, runs: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut reads = Vec::new();
    for &(offset, run) in runs {
        let ask = run.min(*budget);
        if ask == 0 {
            break;
        }
        *budget -= ask;
        reads.push((offset, ask));
    }
    reads
}

/// Read each of `reads` (file, offset, length) back twice, in two sweeps,
/// and return the bytes the first sweep read. Two sweeps for the reason
/// [`touch_resident`] gives: a run read twice in a row would be marked once
/// where it is a single page.
fn read_twice(reads: &[(&File, u64, u64)]) -> u64 {
    let read: u64 = reads
        .iter()
        .map(|&(file, offset, len)| read_back(file, offset, len))
        .sum();
    for &(file, offset, len) in reads {
        read_back(file, offset, len);
    }
    read
}

/// Read `len` bytes of `file` from `offset` and throw them away, returning
/// how many there were: the read puts the pages in the page cache and marks
/// them used. It stops at the end of the file or at an error.
fn read_back(file: &File, offset: u64, len: u64) -> u64 {
    use std::os::unix::fs::FileExt;
    let mut buffer = vec![0u8; 1 << 20];
    let mut done = 0u64;
    while done != len {
        let want = usize::try_from((len - done).min(buffer.len() as u64)).unwrap_or(buffer.len());
        let before = done;
        match file.read_at(&mut buffer[..want], offset + done) {
            Ok(0) | Err(_) => break,
            Ok(read) => done += read as u64,
        }
        debug_assert!(done > before, "a read-back that read nothing kept going");
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn index_of(bytes: usize) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("index.db");
        std::fs::write(&path, vec![7u8; bytes]).expect("an index");
        (dir, path)
    }

    #[test]
    fn available_memory_is_read_in_kib() {
        let text = "MemTotal:       16384 kB\nMemFree:  1 kB\nMemAvailable:    2048 kB\n";
        assert_eq!(mem_available(text), Some(2048 * 1024));
        assert_eq!(mem_available("MemTotal: 16384 kB\n"), None);
        assert_eq!(mem_available("MemAvailable: lots kB\n"), None);
    }

    #[test]
    fn only_a_pass_of_64_mib_or_more_is_logged() {
        let pass = |read_bytes| Pass {
            read_bytes,
            ..Pass::default()
        };
        assert!(!worth_a_line(&pass((64 << 20) - 1)));
        assert!(worth_a_line(&pass(64 << 20)));
    }

    #[test]
    fn only_the_lowest_bit_says_resident() {
        assert!(resident(1));
        assert!(resident(3));
        assert!(!resident(0));
        assert!(!resident(2));
    }

    #[test]
    fn missing_pages_come_out_as_runs() {
        let page = 4096;
        assert_eq!(runs_of(&[1, 1, 1], page), vec![]);
        assert_eq!(
            runs_of(&[0, 0, 1, 0, 1, 1, 0], page),
            vec![(0, 2 * page), (3 * page, page), (6 * page, page)]
        );
        assert_eq!(runs_of(&[2, 3], page), vec![(0, page)]);
        assert_eq!(
            runs_where(&[0, 0, 1, 3, 0, 1], page, true),
            vec![(2 * page, 2 * page), (5 * page, page)],
            "and the resident ones, for touches"
        );
    }

    #[test]
    fn close_runs_are_asked_for_together() {
        let runs = [(0, 4096), (8192, 4096), (1 << 20, 4096)];
        assert_eq!(merge(&runs, 8192), vec![(0, 12288), (1 << 20, 4096)]);
        assert_eq!(
            merge(&runs, 0),
            vec![(0, 4096), (8192, 4096), (1 << 20, 4096)]
        );
        assert_eq!(
            merge(&runs, 4096),
            vec![(0, 12288), (1 << 20, 4096)],
            "a gap of exactly `gap` joins"
        );
        assert_eq!(
            merge(&runs, 4095),
            vec![(0, 4096), (8192, 4096), (1 << 20, 4096)]
        );
        assert_eq!(
            merge(&[(4096, 4096), (8192, 8192)], 0),
            vec![(4096, 12288)],
            "a run joined to one past the start of the file"
        );
    }

    #[test]
    fn holes_up_to_256_kib_apart_are_read_as_one_span() {
        let page = 4096;
        let holes = |apart: usize| {
            let mut pages = vec![0u8];
            pages.extend(std::iter::repeat_n(1u8, apart));
            pages.push(0);
            pages
        };
        assert_eq!(spans(&holes(64), page), vec![(0, 66 * page)]);
        assert_eq!(spans(&holes(65), page), vec![(0, page), (66 * page, page)]);
    }

    #[test]
    fn a_pass_reads_no_more_than_its_budget() {
        let mut budget = 5 * 4096;
        let runs = [(0, 3 * 4096), (1 << 20, 3 * 4096), (2 << 20, 4096)];
        assert_eq!(
            take(&mut budget, &runs),
            vec![(0, 3 * 4096), (1 << 20, 2 * 4096)]
        );
        assert_eq!(budget, 0);
        assert_eq!(take(&mut budget, &runs), vec![], "the next file gets none");
    }

    #[test]
    fn a_read_back_counts_what_it_read() {
        let (_dir, path) = index_of(4 << 20);
        let file = File::open(&path).expect("the index opens");
        let half = 3 << 19;
        assert_eq!(read_back(&file, 4096, half), half, "across reads of 1 MiB");
        assert_eq!(
            read_back(&file, (4 << 20) - 100, 4096),
            100,
            "up to the end"
        );
        assert_eq!(read_back(&file, 8 << 20, 10), 0, "past the end");
        assert_eq!(
            read_twice(&[(&file, 0, 4096), (&file, 1 << 20, 8192)]),
            3 * 4096,
            "the first sweep's bytes"
        );
    }

    #[test]
    fn the_keeper_backs_off_while_its_reads_do_not_stay() {
        let gib = 1 << 30;
        let looked = |rechecked_bytes, kept_bytes| Pass {
            rechecked_bytes,
            kept_bytes,
            ..Pass::default()
        };
        let lost = looked(gib, 0);
        assert_eq!(
            next_interval(CHECK_INTERVAL, Some(&lost)),
            2 * CHECK_INTERVAL
        );
        assert_eq!(
            next_interval(2 * CHECK_INTERVAL, Some(&lost)),
            4 * CHECK_INTERVAL
        );
        assert_eq!(next_interval(MAX_INTERVAL, Some(&lost)), MAX_INTERVAL);
        assert_eq!(
            next_interval(4 * CHECK_INTERVAL, Some(&looked(gib, gib))),
            CHECK_INTERVAL,
            "a read-back that stayed resets the wait"
        );
        assert_eq!(
            next_interval(CHECK_INTERVAL, Some(&looked(gib, gib / 2))),
            CHECK_INTERVAL,
            "half of the read-back kept is enough"
        );
        assert_eq!(
            next_interval(CHECK_INTERVAL, Some(&looked(gib, gib / 2 - 1))),
            2 * CHECK_INTERVAL
        );
        assert_eq!(
            next_interval(CHECK_INTERVAL, Some(&looked(BACKOFF_FLOOR_BYTES, 0))),
            2 * CHECK_INTERVAL
        );
        assert_eq!(
            next_interval(CHECK_INTERVAL, Some(&looked(BACKOFF_FLOOR_BYTES - 1, 0))),
            CHECK_INTERVAL,
            "a small read-back never backs off"
        );
        assert_eq!(next_interval(MAX_INTERVAL, None), CHECK_INTERVAL);
        let page = 4096;
        let pages = [1u8, 0, 1, 1];
        assert_eq!(resident_in(&pages, page, 0, 4 * page), (3 * page, 4 * page));
        assert_eq!(
            resident_in(&pages, page, 2 * page, 8 * page),
            (2 * page, 2 * page),
            "a span past the end is looked at up to the end"
        );
        assert_eq!(resident_in(&pages, page, 5 * page, page), (0, 0));
    }

    #[test]
    fn the_index_waits_for_room() {
        assert_eq!(
            room_needed(1 << 30),
            16 << 30,
            "the floor holds for a small index"
        );
        assert_eq!(room_needed(7 << 30), 56 << 30, "eight times a large one");
        let (_dir, path) = index_of(1 << 16);
        let mut keeper = Keeper::new(&path);
        assert_eq!(
            keeper.keep_resident(Some((16 << 30) - 1), Duration::ZERO),
            Err(Skipped::NoRoom {
                available: (16 << 30) - 1,
                needed: 16 << 30
            })
        );
        assert!(
            keeper.keep_resident(Some(16 << 30), Duration::ZERO).is_ok(),
            "exactly room"
        );
        assert_eq!(
            keeper.keep_resident(None, Duration::ZERO),
            Err(Skipped::Unknown)
        );
        std::fs::write(&path, b"").expect("an empty index");
        assert_eq!(
            Keeper::new(&path).keep_resident(Some(64 << 30), Duration::ZERO),
            Err(Skipped::Unknown)
        );
    }

    #[test]
    fn the_keeper_holds_its_descriptors_and_retires_replaced_ones() {
        let (dir, path) = index_of(1 << 16);
        let mut keeper = Keeper::new(&path);
        assert_eq!(keeper.tick(Some(64 << 30), Duration::ZERO), CHECK_INTERVAL);
        let first = keeper.held[0].as_ref().expect("the index is held").ino;
        keeper.tick(Some(64 << 30), Duration::ZERO);
        assert_eq!(keeper.held[0].as_ref().expect("still held").ino, first);
        assert!(
            keeper.retired.is_empty(),
            "an unchanged file keeps its descriptor"
        );
        let next = dir.path().join("next.db");
        std::fs::write(&next, vec![9u8; 1 << 16]).expect("a new index");
        std::fs::rename(&next, &path).expect("it replaces the old one");
        keeper.tick(Some(64 << 30), Duration::ZERO);
        let now = keeper.held[0].as_ref().expect("the new index is held").ino;
        assert_ne!(now, first);
        assert_eq!(now, std::fs::metadata(&path).expect("the index").ino());
        assert_eq!(keeper.retired.len(), 1, "the old descriptor is kept open");
        let wal = index_files(&path)[1].clone();
        std::fs::write(&wal, vec![1u8; 1 << 14]).expect("a log");
        keeper.tick(Some(64 << 30), Duration::ZERO);
        let log = keeper.held[1].as_ref().expect("the log is held").ino;
        std::fs::write(&next, vec![2u8; 1 << 14]).expect("a new log");
        std::fs::rename(&next, &wal).expect("it replaces the old one");
        keeper.tick(Some(64 << 30), Duration::ZERO);
        assert_ne!(
            keeper.held[1].as_ref().expect("the new log is held").ino,
            log
        );
        assert_eq!(
            keeper.retired.len(),
            1,
            "a replaced log's descriptor is closed"
        );
    }

    /// The POSIX locks this process holds on `path` through its open
    /// descriptors of it, from `/proc/self/fdinfo`: each descriptor's locks
    /// come in one short read. `/proc/locks` lists every lock on the machine
    /// over several reads, and a line can be skipped or repeated between
    /// them while other processes lock and unlock (a parallel test run's),
    /// so it can say 0 or 2 for a lock that stays held.
    fn own_locks_on(path: &Path) -> usize {
        let path = path.canonicalize().expect("the file");
        let fds = Path::new("/proc/self/fd");
        let mut locks = 0;
        for entry in std::fs::read_dir(fds).expect("/proc/self/fd") {
            let fd = entry.expect("a descriptor").file_name();
            if std::fs::read_link(fds.join(&fd)).is_ok_and(|target| target == path) {
                let info = std::fs::read_to_string(Path::new("/proc/self/fdinfo").join(&fd))
                    .unwrap_or_default();
                locks += info
                    .lines()
                    .filter(|line| line.starts_with("lock:"))
                    .count();
            }
        }
        locks
    }

    #[test]
    fn a_pass_leaves_sqlites_lock_on_the_index() {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let path = dir.path().join("index.db");
        let db = rusqlite::Connection::open(&path).expect("the index opens");
        db.pragma_update(None, "journal_mode", "WAL")
            .expect("WAL mode");
        db.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (1);")
            .expect("a row");
        let read = || {
            db.query_row("SELECT x FROM t", [], |row| row.get::<_, i64>(0))
                .expect("the row")
        };
        read();
        // In WAL mode a connection holds a shared lock on the index for as
        // long as it is open; another process's last connection that can
        // take the exclusive lock deletes the log under it on close.
        assert_eq!(own_locks_on(&path), 1, "SQLite's shared lock");
        let mut keeper = Keeper::new(&path);
        keeper.tick(Some(64 << 30), Duration::ZERO);
        keeper.tick(Some(64 << 30), Duration::ZERO);
        read();
        assert_eq!(
            own_locks_on(&path),
            1,
            "a keeper pass closed a descriptor of the index"
        );
    }

    #[test]
    fn a_pass_looks_at_the_index_and_its_log() {
        let (_dir, path) = index_of(1 << 16);
        std::fs::write(index_files(&path)[1].clone(), vec![1u8; 1 << 14]).expect("its log");
        let pass = Keeper::new(&path)
            .keep_resident(Some(64 << 30), Duration::ZERO)
            .expect("room enough");
        assert_eq!(pass.file_bytes, (1 << 16) + (1 << 14));
        assert!(pass.read_bytes <= pass.missing_bytes);
        assert!(pass.missing_bytes <= pass.file_bytes);
        let resident = pass.file_bytes - pass.missing_bytes;
        assert_eq!(
            pass.touched_bytes, resident,
            "every resident page is touched"
        );
    }

    #[test]
    fn a_touch_marks_what_is_resident_and_reads_nothing_back() {
        let (_dir, path) = index_of(1 << 20);
        let file = File::open(&path).expect("the index opens");
        file.sync_all().expect("its pages are clean");
        let mut keeper = Keeper::new(&path);
        evict(&file, 0, 0);
        keeper
            .keep_resident(Some(64 << 30), Duration::ZERO)
            .expect("room enough");
        let rechecks = keeper.read_back.clone();
        assert!(!rechecks.is_empty(), "the pass read the index back");
        // All of it out, then its second half read back in without
        // read-ahead (a part of a large folio cannot be dropped alone).
        evict(&file, 0, 0);
        // SAFETY: an advisory call on an open descriptor.
        let rc = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_RANDOM) };
        assert_eq!(rc, 0, "read-ahead can be turned off");
        read_back(&file, 1 << 19, 1 << 19);
        let missing = missing_runs(&file, 1 << 20).expect("mincore answers");
        let gone: u64 = missing.iter().map(|(_, len)| len).sum();
        assert!(
            gone > 0 && gone < 1 << 20,
            "a part of the index is resident"
        );
        assert_eq!(
            keeper.touch(Some(64 << 30), QUIET_FOR),
            Err(Skipped::Quiet),
            "no touch on a quiet machine"
        );
        assert_eq!(
            keeper.touch(Some(64 << 30), Duration::ZERO),
            Ok((1 << 20) - gone),
            "every resident byte, and only those"
        );
        assert_eq!(
            missing_runs(&file, 1 << 20).expect("mincore answers"),
            missing,
            "a touch reads nothing back"
        );
        assert_eq!(
            keeper.read_back, rechecks,
            "the next pass still looks at the last read-back"
        );
    }

    #[test]
    fn a_send_stops_at_the_end_of_a_shrunk_file_and_on_a_refusal() {
        let (_dir, path) = index_of(10_000);
        let file = File::open(&path).expect("the index opens");
        let sink = sink().expect("/dev/null opens");
        assert_eq!(
            send(sink, &file, 4096, 3 * 4096),
            Some(10_000 - 4096),
            "what is left of the file, no more"
        );
        let read_only = File::open("/dev/null").expect("/dev/null opens");
        assert_eq!(send(&read_only, &file, 0, 4096), None, "a refusal stops");
    }

    #[test]
    fn evicted_pages_are_read_back() {
        let (_dir, path) = index_of(1 << 20);
        let file = File::open(&path).expect("the index opens");
        file.sync_all().expect("its pages are clean");
        // SAFETY: an advisory call on an open descriptor.
        let rc = unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
        assert_eq!(rc, 0, "clean pages can be dropped");
        let before = missing_runs(&file, 1 << 20).expect("mincore answers");
        assert!(!before.is_empty(), "the dropped pages are missing");
        let mut keeper = Keeper::new(&path);
        assert_eq!(
            keeper.keep_resident(Some(64 << 30), QUIET_FOR),
            Err(Skipped::Quiet),
            "no build asked for a while"
        );
        assert_eq!(
            missing_runs(&file, 1 << 20).expect("mincore answers"),
            before,
            "a quiet pass reads nothing back"
        );
        let pass = keeper
            .keep_resident(Some(64 << 30), QUIET_FOR - Duration::from_secs(1))
            .expect("room enough");
        assert_eq!(
            pass.read_bytes, pass.missing_bytes,
            "all of it within the budget"
        );
        assert!(pass.read_bytes > 0);
        assert_eq!(
            missing_runs(&file, 1 << 20).expect("mincore answers"),
            vec![],
            "back in memory"
        );
    }

    #[test]
    fn a_quiet_spell_ends_in_a_catch_up_of_one_index() {
        // A budget of 2 MiB (this machine's file system drops 2 MiB folios
        // at a time) over an 8 MiB index, all of it evicted.
        let budget = 2u64 << 20;
        let len = 4 * budget;
        let (_dir, path) = index_of(usize::try_from(len).expect("a small index"));
        let file = File::open(&path).expect("the index opens");
        file.sync_all().expect("its pages are clean");
        let room = Some(64 << 30);
        let asked = QUIET_FOR - Duration::from_secs(1);
        let missing = |file: &File| -> u64 {
            missing_runs(file, len)
                .expect("mincore answers")
                .iter()
                .map(|(_, run)| run)
                .sum()
        };
        let mut keeper = Keeper::with_budget(&path, budget);
        evict(&file, 0, len);
        assert_eq!(missing(&file), len, "{EVICTION_WORKS}");
        assert!(keeper.waiting_for_a_build(), "the daemon's first pass starts one");
        // A wave takes it all back before every pass: the catch-up still
        // stops at one index's worth (4 budgets).
        for _ in 0..3 {
            evict(&file, 0, len);
            let wait = keeper.tick(room, asked);
            assert!(is_catch_up(wait), "a whole budget read: {wait:?}");
        }
        evict(&file, 0, len);
        assert_eq!(
            keeper.tick(room, asked),
            CHECK_INTERVAL,
            "one index's worth read: the usual pace again"
        );
        evict(&file, 0, len);
        assert_eq!(
            keeper.tick(room, asked),
            CHECK_INTERVAL,
            "a busy pass keeps its pace"
        );
        assert!(missing(&file) > 0, "and its budget");
        assert_eq!(keeper.tick(room, QUIET_FOR), CHECK_INTERVAL, "a quiet pass");
        assert!(keeper.waiting_for_a_build(), "quiet: the next build is watched for");
        evict(&file, 0, len);
        let wait = keeper.tick(room, asked);
        assert!(is_catch_up(wait), "the first build after the quiet spell: {wait:?}");
        assert!(!keeper.waiting_for_a_build());
        // Left alone, it catches up in at most the rest of the index's
        // budgets (fewer when the kernel's read-ahead brings more back).
        let mut passes = 1;
        while is_catch_up(keeper.tick(room, asked)) {
            passes += 1;
            assert!(passes < 4, "no more than one index's worth");
        }
        assert_eq!(missing(&file), 0, "all of it back");
    }

    /// The keeper's thread on a clock of the test's own: builds ask the
    /// daemon at the times in `asks`, and every look at memory is counted:
    /// besides the passes', one for each touch tried (a touch refused as
    /// quiet looks too).
    struct Clock {
        now: Cell<Duration>,
        asks: RefCell<Vec<Duration>>,
        memory: Cell<Option<u64>>,
        looks: Cell<u32>,
    }

    impl Clock {
        /// An hour after the last build asked anything.
        fn new() -> Self {
            Self {
                now: Cell::new(Duration::from_secs(3600)),
                asks: RefCell::new(vec![Duration::ZERO]),
                memory: Cell::new(Some(64 << 30)),
                looks: Cell::new(0),
            }
        }

        fn quiet(&self) -> Duration {
            let now = self.now.get();
            let last = self
                .asks
                .borrow()
                .iter()
                .copied()
                .filter(|&ask| ask <= now)
                .max();
            now - last.expect("an ask long ago")
        }

        /// A build asks `after` from now.
        fn ask_in(&self, after: Duration) {
            self.asks.borrow_mut().push(self.now.get() + after);
        }

        fn pass(&self, keeper: &mut Keeper) -> Duration {
            keeper.tick(self.memory.get(), self.quiet())
        }

        /// How long the keeper waits out `wait` before its next pass, and
        /// how many touches it made meanwhile.
        fn wait(&self, keeper: &mut Keeper, wait: Duration) -> (Duration, u32) {
            let (start, looks) = (self.now.get(), self.looks.get());
            wait_for_the_pass(
                keeper,
                wait,
                &|| self.quiet(),
                &|| {
                    self.looks.set(self.looks.get() + 1);
                    self.memory.get()
                },
                &mut |step| self.now.set(self.now.get() + step),
            );
            (self.now.get() - start, self.looks.get() - looks)
        }
    }

    #[test]
    fn the_first_build_after_a_quiet_spell_ends_the_wait_for_its_pass() {
        let (_dir, path) = index_of(1 << 20);
        let clock = Clock::new();
        let mut keeper = Keeper::new(&path);
        let secs = Duration::from_secs_f64;
        assert_eq!(
            clock.wait(&mut keeper, CHECK_INTERVAL),
            (CHECK_INTERVAL, 0),
            "a quiet daemon looks for builds and touches nothing"
        );
        assert_eq!(clock.pass(&mut keeper), CHECK_INTERVAL, "a quiet pass");
        clock.ask_in(secs(7.5));
        assert_eq!(
            clock.wait(&mut keeper, CHECK_INTERVAL),
            (QUIET_POLL * 8, 0),
            "the first build's pass at the next look"
        );
        assert_eq!(
            clock.pass(&mut keeper),
            CHECK_INTERVAL,
            "the whole index read"
        );
        assert_eq!(
            clock.wait(&mut keeper, CHECK_INTERVAL),
            (CHECK_INTERVAL, 2),
            "while builds ask: the usual wait and its touches"
        );
        clock.now.set(clock.now.get() + QUIET_FOR);
        assert_eq!(clock.pass(&mut keeper), CHECK_INTERVAL, "a quiet spell");
        clock.ask_in(secs(0.5));
        assert_eq!(
            clock.wait(&mut keeper, CHECK_INTERVAL),
            (QUIET_POLL, 0),
            "a build right after the quiet pass: its pass at the first look"
        );
        clock.memory.set(Some(1 << 30));
        assert_eq!(clock.pass(&mut keeper), CHECK_INTERVAL, "no room");
        assert_eq!(
            clock.wait(&mut keeper, CHECK_INTERVAL),
            (CHECK_INTERVAL, 2),
            "a pass refused for room keeps the usual pace"
        );
        clock.memory.set(Some(64 << 30));
        clock.ask_in(Duration::ZERO);
        assert_eq!(clock.pass(&mut keeper), CHECK_INTERVAL, "room again");
        clock.now.set(clock.now.get() + QUIET_FOR - secs(5.0));
        clock.ask_in(secs(12.5));
        assert_eq!(
            clock.wait(&mut keeper, CHECK_INTERVAL),
            (QUIET_POLL * 13, 1),
            "a touch that finds the spell begun looks for the next build"
        );
    }

    /// Whether `wait` is a catch-up's: its pass's own time within the
    /// catch-up's bounds, since a pass that reads slowly on a loaded
    /// machine waits longer than the shortest wait (1.75 s at a load of
    /// 275 on the build machine).
    fn is_catch_up(wait: Duration) -> bool {
        (CATCH_UP_INTERVAL..=CATCH_UP_WAIT_MAX).contains(&wait)
    }

    /// Why a test that evicts pages fails when none went.
    const EVICTION_WORKS: &str =
        "pages can be evicted here (not on a TMPDIR in tmpfs, which keeps them)";

    #[test]
    fn a_catch_up_ends_at_a_pass_refused_for_room_or_a_back_off() {
        // A budget at the back-off floor over four of them, all evicted.
        let budget = BACKOFF_FLOOR_BYTES;
        let len = 4 * budget;
        let (_dir, path) = index_of(usize::try_from(len).expect("a small index"));
        let file = File::open(&path).expect("the index opens");
        file.sync_all().expect("its pages are clean");
        let (room, no_room) = (Some(64 << 30), Some(1 << 30));
        let asked = QUIET_FOR - Duration::from_secs(1);
        let mut keeper = Keeper::with_budget(&path, budget);
        evict(&file, 0, len);
        let missing = missing_runs(&file, len).expect("mincore answers");
        assert_eq!(
            missing.iter().map(|(_, run)| run).sum::<u64>(),
            len,
            "{EVICTION_WORKS}"
        );
        let wait = keeper.tick(room, asked);
        assert!(is_catch_up(wait), "a catch-up: {wait:?}");
        assert_eq!(
            keeper.tick(no_room, asked),
            CHECK_INTERVAL,
            "no room ends it"
        );
        evict(&file, 0, len);
        assert_eq!(
            keeper.tick(room, asked),
            CHECK_INTERVAL,
            "room again: a whole budget read at the usual pace"
        );
        assert_eq!(
            keeper.tick(room, QUIET_FOR),
            CHECK_INTERVAL,
            "a quiet spell"
        );
        evict(&file, 0, len);
        let wait = keeper.tick(room, asked);
        assert!(is_catch_up(wait), "the next catch-up: {wait:?}");
        evict(&file, 0, len);
        assert_eq!(
            keeper.tick(room, asked),
            2 * CHECK_INTERVAL,
            "its read-back gone at once: the usual pace's back-off ends it"
        );
    }

    #[test]
    fn a_catch_up_waits_as_long_as_its_pass_took_within_its_bounds() {
        assert_eq!(catch_up_wait(Duration::from_millis(200)), CATCH_UP_INTERVAL);
        assert_eq!(
            catch_up_wait(Duration::from_millis(1_500)),
            Duration::from_millis(1_500)
        );
        assert_eq!(catch_up_wait(Duration::from_secs(7)), Duration::from_secs(2));
    }

    /// Drop `len` bytes of `file`'s clean pages from `offset` out of the
    /// page cache.
    fn evict(file: &File, offset: u64, len: u64) {
        let offset = libc::off_t::try_from(offset).expect("a small offset");
        let len = libc::off_t::try_from(len).expect("a small length");
        // SAFETY: an advisory call on an open descriptor.
        let rc = unsafe {
            libc::posix_fadvise(file.as_raw_fd(), offset, len, libc::POSIX_FADV_DONTNEED)
        };
        assert_eq!(rc, 0, "clean pages can be dropped");
    }

    #[test]
    fn a_wave_elsewhere_in_the_index_is_no_reason_to_back_off() {
        let mib = 1u64 << 20;
        let len = 3 * BACKOFF_FLOOR_BYTES;
        let (_dir, path) = index_of(usize::try_from(len).expect("a small index"));
        let file = File::open(&path).expect("the index opens");
        file.sync_all().expect("its pages are clean");
        let room = Some(64 << 30);
        let asked = QUIET_FOR - Duration::from_secs(1);
        let mut keeper = Keeper::new(&path);
        evict(&file, 0, BACKOFF_FLOOR_BYTES + mib);
        assert_eq!(
            keeper.tick(room, asked),
            CHECK_INTERVAL,
            "a first pass never backs off"
        );
        assert!(
            missing_runs(&file, len)
                .expect("mincore answers")
                .is_empty(),
            "the first pass read the start back"
        );
        // The builds push more of the index out than the pass read back, but
        // elsewhere: what it read stayed.
        let elsewhere = (
            BACKOFF_FLOOR_BYTES + 2 * mib,
            2 * BACKOFF_FLOOR_BYTES - 2 * mib,
        );
        evict(&file, elsewhere.0, elsewhere.1);
        assert_eq!(
            keeper.tick(room, asked),
            CHECK_INTERVAL,
            "the read-back stayed: the keeper keeps its pace"
        );
        // Now what that pass read back goes again before the next one.
        evict(&file, elsewhere.0, elsewhere.1);
        assert_eq!(
            keeper.tick(room, asked),
            2 * CHECK_INTERVAL,
            "what it read back is gone again: it backs off"
        );
        // A pass that does nothing forgets the read-back: the next one
        // starts afresh.
        assert_eq!(keeper.tick(room, QUIET_FOR), CHECK_INTERVAL, "a quiet pass");
        evict(&file, elsewhere.0, elsewhere.1);
        assert_eq!(
            keeper.tick(room, asked),
            CHECK_INTERVAL,
            "nothing read back since the quiet pass to judge"
        );
    }

    #[test]
    fn only_the_pages_that_were_missing_count_as_kept() {
        // A merged span reads resident gaps too; only its missing runs are
        // looked at again. (Not shown on a file: this machine's file system
        // caches 2 MiB folios, so pages cannot be dropped one by one.)
        let missing = [(0, 10), (20, 10), (40, 10)];
        assert_eq!(within(&missing, 0, 50), vec![(0, 10), (20, 10), (40, 10)]);
        assert_eq!(
            within(&missing, 5, 20),
            vec![(5, 5), (20, 5)],
            "a budget's cut"
        );
        assert_eq!(within(&missing, 10, 10), vec![], "a resident gap alone");
    }

    #[test]
    fn the_switch_turns_it_off() {
        assert!(enabled(None));
        assert!(enabled(Some("1")));
        for off in ["0", "false", "OFF", " no "] {
            assert!(!enabled(Some(off)), "{off}");
        }
    }
}
