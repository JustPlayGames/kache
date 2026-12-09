//! Reclaiming free SQLite pages from the index file.
//!
//! A VACUUM rewrites the whole live index under the write lock, so it waits
//! for a quiet machine, which a busy host may not see for days while the file
//! keeps its free pages (8.5 GB of which 5.1 GB free, for 36 hours on the
//! build machine). Every VACUUM therefore also turns the index's
//! `auto_vacuum` to INCREMENTAL, and an incremental index is then trimmed in
//! short steps ([`FileHashCache::trim_index`]) that each hold the lock about
//! as long as an ordinary write.

use crate::file_hash::FileHashCache;
use rusqlite::{Connection, ErrorCode};
use std::time::{Duration, Instant};

/// Free pages below this many bytes are left for SQLite to reuse.
const MIN_RECLAIM_BYTES: u64 = 64 << 20;
/// When and how far [`FileHashCache::trim_index`] trims an incremental
/// index, in bytes of free pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrimLimits {
    /// A trim starts once this much of the file is free...
    pub start: u64,
    /// ...and leaves this much, which SQLite reuses before it grows the file.
    pub keep: u64,
    /// The most one step (one write transaction) returns.
    pub step: u64,
    /// How long a step should hold the write lock. A freed page costs time
    /// in proportion to the freelist (SQLite looks the page up in it), so
    /// the first step returns [`TRIM_FIRST_STEP_PAGES`] and each next one as
    /// many as the last step's pace fits in this time, at most four times
    /// the last and at most `step`.
    pub step_time: Duration,
}

impl TrimLimits {
    /// Measured with SQLite 3.46 on the build machine, a step of 4 MiB took
    /// 43 ms with 56k free pages, 170 ms with 224k and 780 ms with 900k. A
    /// step of 50 ms stays inside a hit stamp's busy wait of 100 ms.
    pub const DEFAULT: TrimLimits = TrimLimits {
        start: 256 << 20,
        keep: 64 << 20,
        step: 4 << 20,
        step_time: Duration::from_millis(50),
    };
}

/// Pages the first step of a trim returns, before its pace is known.
const TRIM_FIRST_STEP_PAGES: u64 = 64;
/// The fewest pages a step returns, however slow the last one was.
const TRIM_MIN_STEP_PAGES: u64 = 16;
/// The longest pause between two steps, which leaves the lock to the writers
/// that waited for it.
const TRIM_PAUSE_MAX: Duration = Duration::from_millis(250);
/// Room kept on top of the rewritten pages for journal and filesystem slack.
const VACUUM_HEADROOM_BYTES: u64 = 64 << 20;

/// Page accounting of the index file, read without modifying it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexPageStats {
    pub pages: u64,
    pub free_pages: u64,
    pub page_size: u64,
}

impl IndexPageStats {
    pub fn file_bytes(&self) -> u64 {
        self.pages.saturating_mul(self.page_size)
    }

    pub fn free_bytes(&self) -> u64 {
        self.free_pages.saturating_mul(self.page_size)
    }

    pub fn live_bytes(&self) -> u64 {
        self.pages
            .saturating_sub(self.free_pages)
            .saturating_mul(self.page_size)
    }

    /// Worth a VACUUM only when the freelist is both large and at least a
    /// quarter of the file.
    pub fn should_compact(&self) -> bool {
        self.free_bytes() >= MIN_RECLAIM_BYTES && self.free_pages >= self.pages.div_ceil(4)
    }

    /// Free disk bytes a VACUUM needs. VACUUM copies only live pages: once
    /// into a temporary database and once into the WAL. The size of the file
    /// itself does not matter, so a 45 GB index with 1 GB live needs about
    /// 2 GB, not 90 GB.
    pub fn vacuum_space_needed(&self) -> u64 {
        self.live_bytes()
            .saturating_mul(2)
            .saturating_add(VACUUM_HEADROOM_BYTES)
    }

    pub fn fits_in(&self, free_disk_bytes: u64) -> bool {
        free_disk_bytes >= self.vacuum_space_needed()
    }
}

/// Result of one compaction attempt. Only I/O failures are errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexCompaction {
    /// The freelist is below the thresholds.
    NotNeeded,
    /// Another connection holds the index. Nothing was lost; retry later.
    Busy,
    /// The volume cannot hold the rewritten copy. Free pages stay reusable.
    InsufficientSpace { needed: u64, free: u64 },
    /// File size in bytes before and after.
    Compacted { before: u64, after: u64 },
    /// The VACUUM committed, but a reader kept its pages in the WAL, so the
    /// file (`before` bytes) shrinks only at a later checkpoint. Nothing to
    /// retry: the free pages are gone.
    Vacuumed { before: u64 },
}

/// Page accounting for any connection to the index, including read-only ones.
pub fn index_page_stats(db: &Connection) -> rusqlite::Result<IndexPageStats> {
    let pragma = |name: &str| -> rusqlite::Result<u64> {
        db.pragma_query_value(None, name, |row| row.get::<_, u32>(0).map(u64::from))
    };
    Ok(IndexPageStats {
        pages: pragma("page_count")?,
        free_pages: pragma("freelist_count")?,
        page_size: pragma("page_size")?,
    })
}

fn is_busy(err: &rusqlite::Error) -> bool {
    matches!(
        err.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

/// Where a compaction attempt stopped.
enum Attempt {
    Done(IndexCompaction),
    BusyBeforeVacuum,
    /// The VACUUM committed; the checkpoint that shrinks the file was
    /// blocked. `before` is the file's size in bytes.
    BusyAfterVacuum {
        before: u64,
    },
}

const BUSY_BEFORE_VACUUM: &str = "index is busy; retry compaction after builds finish";
const BUSY_AFTER_VACUUM: &str = "index compacted but WAL is busy; retry repair after builds finish";
const NO_SPACE: &str = "not enough free space to compact the index; its free pages remain reusable";

/// Turn index contention into `when_busy`; every other error stays an error.
fn busy_as<T>(result: rusqlite::Result<T>, when_busy: T) -> rusqlite::Result<T> {
    match result {
        Err(err) if is_busy(&err) => Ok(when_busy),
        other => other,
    }
}

/// TRUNCATE checkpoint; `Ok(false)` when another connection blocked it.
fn checkpoint(db: &Connection) -> rusqlite::Result<bool> {
    let ran = db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        row.get::<_, i64>(0).map(|busy| busy == 0)
    });
    busy_as(ran, false)
}

/// Which index a VACUUM rewrites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rewrite {
    /// Only one whose freelist passed [`IndexPageStats::should_compact`].
    Sparse,
    /// Also one that is not incremental yet, to make it so.
    ToIncremental,
}

fn attempt(db: &Connection, rewrite: Rewrite) -> anyhow::Result<Attempt> {
    use anyhow::Context;
    let stats = index_page_stats(db)?;
    let convert = rewrite == Rewrite::ToIncremental && !is_incremental(db)?;
    if !stats.should_compact() && !convert {
        return Ok(Attempt::Done(IndexCompaction::NotNeeded));
    }
    let path = std::path::Path::new(db.path().context("index has no filesystem path")?);
    let free = kache_fs::volume_stats(path)
        .context("could not check free space for index compaction")?
        .usage
        .free;
    if !stats.fits_in(free) {
        return Ok(Attempt::Done(IndexCompaction::InsufficientSpace {
            needed: stats.vacuum_space_needed(),
            free,
        }));
    }
    if !checkpoint(db)? {
        return Ok(Attempt::BusyBeforeVacuum);
    }
    let before = std::fs::metadata(path)?.len();
    // The rewrite takes the mode the connection asks for, so the index
    // leaves it incremental and is trimmed in steps from then on. Asked of
    // an incremental index, the pragma would write its header again.
    if !is_incremental(db)?
        && !busy_as(
            db.execute_batch("PRAGMA auto_vacuum = INCREMENTAL")
                .map(|()| true),
            false,
        )?
    {
        return Ok(Attempt::BusyBeforeVacuum);
    }
    if !busy_as(db.execute_batch("VACUUM").map(|()| true), false)? {
        return Ok(Attempt::BusyBeforeVacuum);
    }
    // The file shrinks only once the vacuumed pages leave the WAL.
    if !checkpoint(db)? {
        return Ok(Attempt::BusyAfterVacuum { before });
    }
    let after = std::fs::metadata(path)?.len();
    Ok(Attempt::Done(IndexCompaction::Compacted { before, after }))
}

/// `PRAGMA auto_vacuum` reads 2 for INCREMENTAL.
fn is_incremental(db: &Connection) -> rusqlite::Result<bool> {
    db.pragma_query_value(None, "auto_vacuum", |row| row.get::<_, i64>(0))
        .map(|mode| mode == 2)
}

/// One trim step: `PRAGMA incremental_vacuum(pages)` frees one page per
/// step of the statement, so it is stepped to its end.
fn trim_step(db: &Connection, pages: u64) -> rusqlite::Result<()> {
    let mut statement = db.prepare(&format!("PRAGMA incremental_vacuum({pages})"))?;
    let mut rows = statement.query([])?;
    while rows.next()?.is_some() {}
    Ok(())
}

/// The pages the step after one of `pages` that took `took` returns: as many
/// as fit in `step_time` at its pace, at most four times as many, between
/// [`TRIM_MIN_STEP_PAGES`] and `max_pages`.
fn next_step_pages(pages: u64, took: Duration, step_time: Duration, max_pages: u64) -> u64 {
    let micros = took.as_micros().max(1);
    let paced = u64::try_from(u128::from(pages) * step_time.as_micros() / micros).unwrap_or(u64::MAX);
    paced
        .min(pages.saturating_mul(4))
        .clamp(TRIM_MIN_STEP_PAGES.min(max_pages), max_pages)
}

/// What [`FileHashCache::trim_index`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexTrim {
    /// The index is not incremental: only a VACUUM returns its pages.
    NotIncremental,
    /// Its free pages are under the limits' `start`.
    NotNeeded,
    Trimmed(Trimmed),
}

/// The steps of a trim that ran, and the page counts before and after them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Trimmed {
    pub before: IndexPageStats,
    pub after: IndexPageStats,
    pub steps: u32,
    /// The longest step, its wait for the write lock included: at most that
    /// wait more than the lock was held.
    pub longest: Duration,
    pub stop: TrimStop,
}

impl Trimmed {
    pub fn freed_bytes(&self) -> u64 {
        self.before.free_bytes().saturating_sub(self.after.free_bytes())
    }
}

/// Why a trim stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrimStop {
    /// Only the limits' `keep` of free pages is left.
    Done,
    /// The budget passed; the next trim goes on.
    Budget,
    /// A step found the index busy; the next trim goes on.
    Busy,
}

impl FileHashCache<'_> {
    pub fn index_page_stats(&self) -> rusqlite::Result<IndexPageStats> {
        index_page_stats(&self.db())
    }

    /// VACUUM the index when its freelist is large. Index reads continue
    /// while it runs but writes wait, so callers pick a quiet moment; a
    /// contended index reports `Busy` instead of failing.
    pub fn compact_index(&self) -> anyhow::Result<IndexCompaction> {
        Self::settled(attempt(&self.db(), Rewrite::Sparse)?)
    }

    /// [`Self::compact_index`], and a VACUUM of an index that is not
    /// incremental yet even with no free pages, which makes it incremental.
    pub fn compact_index_to_incremental(&self) -> anyhow::Result<IndexCompaction> {
        Self::settled(attempt(&self.db(), Rewrite::ToIncremental)?)
    }

    /// Whether the index's `auto_vacuum` is INCREMENTAL, so that
    /// [`Self::trim_index`] can return its free pages.
    pub fn index_is_incremental(&self) -> rusqlite::Result<bool> {
        is_incremental(&self.db())
    }

    /// Return the free pages of an incremental index past `limits.keep` to
    /// the disk, once they pass `limits.start`, in steps that are each one
    /// write transaction of at most `limits.step`, sized to hold the lock
    /// about `limits.step_time` ([`TrimLimits::step_time`]).
    /// After each step it pauses as long as the step took (at most
    /// [`TRIM_PAUSE_MAX`]) so that writers that waited get the lock, and it
    /// stops starting steps once `budget` has passed. A step that finds the
    /// index busy, under the connection's own busy wait, ends the trim: what
    /// earlier steps returned stays returned. In WAL mode the file shrinks at
    /// the checkpoint after the steps.
    pub fn trim_index(&self, budget: Duration, limits: TrimLimits) -> anyhow::Result<IndexTrim> {
        let db = self.db();
        if !is_incremental(&db)? {
            return Ok(IndexTrim::NotIncremental);
        }
        let start = index_page_stats(&db)?;
        if start.free_bytes() < limits.start {
            return Ok(IndexTrim::NotNeeded);
        }
        let page_size = start.page_size.max(1);
        let keep_pages = limits.keep / page_size;
        let max_pages = (limits.step / page_size).max(1);
        let mut pages = TRIM_FIRST_STEP_PAGES.min(max_pages);
        let mut pause = Duration::ZERO;
        let began = Instant::now();
        let mut trimmed = Trimmed {
            before: start,
            after: start,
            steps: 0,
            longest: Duration::ZERO,
            stop: TrimStop::Done,
        };
        loop {
            let excess = trimmed.after.free_pages.saturating_sub(keep_pages);
            if excess == 0 {
                break;
            }
            if began.elapsed() >= budget {
                trimmed.stop = TrimStop::Budget;
                break;
            }
            std::thread::sleep(pause);
            let step = Instant::now();
            if !busy_as(trim_step(&db, excess.min(pages)).map(|()| true), false)? {
                trimmed.stop = TrimStop::Busy;
                break;
            }
            let took = step.elapsed();
            trimmed.steps += 1;
            trimmed.longest = trimmed.longest.max(took);
            trimmed.after = index_page_stats(&db)?;
            pages = next_step_pages(pages, took, limits.step_time, max_pages);
            pause = took.min(TRIM_PAUSE_MAX);
        }
        Ok(IndexTrim::Trimmed(trimmed))
    }

    fn settled(attempt: Attempt) -> anyhow::Result<IndexCompaction> {
        Ok(match attempt {
            Attempt::Done(outcome) => outcome,
            Attempt::BusyBeforeVacuum => IndexCompaction::Busy,
            Attempt::BusyAfterVacuum { before } => IndexCompaction::Vacuumed { before },
        })
    }

    /// `compact_index` for explicit repair: anything short of a compaction
    /// that was needed is an error the user can read.
    pub fn compact_sparse_index(&self) -> anyhow::Result<Option<(u64, u64)>> {
        match attempt(&self.db(), Rewrite::Sparse)? {
            Attempt::Done(IndexCompaction::NotNeeded) => Ok(None),
            Attempt::Done(IndexCompaction::Compacted { before, after }) => {
                Ok(Some((before, after)))
            }
            Attempt::Done(IndexCompaction::InsufficientSpace { .. }) => anyhow::bail!(NO_SPACE),
            Attempt::Done(IndexCompaction::Busy) | Attempt::BusyBeforeVacuum => {
                anyhow::bail!(BUSY_BEFORE_VACUUM)
            }
            Attempt::Done(IndexCompaction::Vacuumed { .. }) | Attempt::BusyAfterVacuum { .. } => {
                anyhow::bail!(BUSY_AFTER_VACUUM)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(pages: u64, free_pages: u64, page_size: u64) -> IndexPageStats {
        IndexPageStats {
            pages,
            free_pages,
            page_size,
        }
    }

    /// A 45 GB index whose migration left 44.2 GB on the freelist.
    const SPARSE_HOST: IndexPageStats = IndexPageStats {
        pages: 11_019_675,
        free_pages: 10_803_505,
        page_size: 4096,
    };

    /// An index with 80 MiB of dropped legacy rows and one live table.
    #[cfg(any(unix, windows))]
    fn sparse_index(path: &std::path::Path) -> FileHashCache<'static> {
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "CREATE TABLE legacy(payload BLOB);
             INSERT INTO legacy VALUES (zeroblob(83886080));
             CREATE TABLE kept(value TEXT);
             INSERT INTO kept VALUES ('live');",
        )
        .unwrap();
        drop(db);
        let cache = FileHashCache::open(path).unwrap();
        cache.db().execute_batch("DROP TABLE legacy").unwrap();
        cache
    }

    #[test]
    fn index_compaction_requires_both_size_and_fraction() {
        assert!(!stats(100_000, 25_000, 1).should_compact());
        assert!(!stats(1_000_000, 20_000, 4096).should_compact());
        assert!(stats(65_536, 16_384, 4096).should_compact());
        assert!(!stats(65_537, 16_384, 4096).should_compact());
        assert!(!stats(65_532, 16_383, 4096).should_compact());
    }

    #[test]
    fn page_stats_split_the_file_into_free_and_live_bytes() {
        let s = stats(10, 3, 4096);
        assert_eq!(s.file_bytes(), 40_960);
        assert_eq!(s.free_bytes(), 12_288);
        assert_eq!(s.live_bytes(), 28_672);
        assert_eq!(s.vacuum_space_needed(), 2 * 28_672 + (64 << 20));
        assert_eq!(stats(3, 10, 4096).live_bytes(), 0);
        assert_eq!(stats(u64::MAX, 0, 4096).vacuum_space_needed(), u64::MAX);
    }

    #[test]
    fn space_guard_follows_live_bytes_not_file_size() {
        assert_eq!(SPARSE_HOST.file_bytes(), 45_136_588_800);
        assert_eq!(SPARSE_HOST.live_bytes(), 885_432_320);
        assert!(SPARSE_HOST.should_compact());
        let needed = SPARSE_HOST.vacuum_space_needed();
        assert_eq!(needed, 1_837_973_504);
        assert!(SPARSE_HOST.fits_in(3 << 30));
        assert!(!SPARSE_HOST.fits_in(1 << 30));
        assert!(SPARSE_HOST.fits_in(needed));
        assert!(!SPARSE_HOST.fits_in(needed - 1));
    }

    #[test]
    fn only_contention_counts_as_busy() {
        let failure =
            |code: i32| rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
        assert!(is_busy(&failure(rusqlite::ffi::SQLITE_BUSY)));
        assert!(is_busy(&failure(rusqlite::ffi::SQLITE_LOCKED)));
        assert!(!is_busy(&failure(rusqlite::ffi::SQLITE_IOERR)));
        assert!(!is_busy(&failure(rusqlite::ffi::SQLITE_FULL)));
        assert!(!is_busy(&rusqlite::Error::QueryReturnedNoRows));

        assert_eq!(busy_as(Err(failure(rusqlite::ffi::SQLITE_BUSY)), 7), Ok(7));
        assert_eq!(
            busy_as(Err(failure(rusqlite::ffi::SQLITE_LOCKED)), 7),
            Ok(7)
        );
        assert_eq!(busy_as(Ok(3), 7), Ok(3));
        let io = busy_as(Err(failure(rusqlite::ffi::SQLITE_IOERR)), 7).unwrap_err();
        assert_eq!(io.sqlite_error_code(), Some(ErrorCode::SystemIoFailure));
    }

    #[test]
    fn fresh_index_needs_no_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let cache = FileHashCache::open(&dir.path().join("index.db")).unwrap();
        let stats = cache.index_page_stats().unwrap();
        assert!(stats.pages > 0);
        assert_eq!(stats.free_pages, 0);
        assert!(!stats.should_compact());
        assert_eq!(cache.compact_index().unwrap(), IndexCompaction::NotNeeded);
        assert_eq!(cache.compact_sparse_index().unwrap(), None);
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn dropped_table_is_reported_then_reclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let cache = sparse_index(&path);
        let sparse = cache.index_page_stats().unwrap();
        assert!(sparse.free_bytes() >= 80 << 20);
        assert!(sparse.live_bytes() < 1 << 20);
        assert!(sparse.should_compact());
        assert_eq!(index_page_stats(&cache.db()).unwrap(), sparse);

        let IndexCompaction::Compacted { before, after } = cache.compact_index().unwrap() else {
            panic!("large freelist must compact");
        };
        assert!(before >= 80 << 20);
        assert!(after < 1 << 20);
        assert_eq!(after, std::fs::metadata(&path).unwrap().len());
        let compacted = cache.index_page_stats().unwrap();
        assert_eq!(compacted.free_pages, 0);
        assert_eq!(compacted.file_bytes(), after);
        let kept: String = cache
            .db()
            .query_row("SELECT value FROM kept", [], |row| row.get(0))
            .unwrap();
        assert_eq!(kept, "live");
        assert_eq!(cache.compact_index().unwrap(), IndexCompaction::NotNeeded);
    }

    #[test]
    #[cfg(unix)]
    fn open_reader_makes_compaction_busy_and_leaves_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let cache = sparse_index(&path);
        cache.db().pragma_update(None, "busy_timeout", "0").unwrap();
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: String = reader
            .query_row("SELECT value FROM kept", [], |row| row.get(0))
            .unwrap();

        let before = cache.index_page_stats().unwrap();
        assert_eq!(cache.compact_index().unwrap(), IndexCompaction::Busy);
        assert_eq!(cache.index_page_stats().unwrap(), before);
        assert!(std::fs::metadata(&path).unwrap().len() >= 80 << 20);
        let err = cache.compact_sparse_index().unwrap_err();
        assert_eq!(err.to_string(), BUSY_BEFORE_VACUUM);

        reader.execute_batch("COMMIT").unwrap();
        assert!(matches!(
            cache.compact_index().unwrap(),
            IndexCompaction::Compacted { .. }
        ));
    }

    /// A reader that began on an empty WAL lets the VACUUM commit but keeps
    /// its pages out of the file: that is a compaction, not a busy index.
    #[test]
    #[cfg(unix)]
    fn a_reader_on_the_file_keeps_a_committed_vacuum_in_the_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let cache = sparse_index(&path);
        cache.db().pragma_update(None, "busy_timeout", "0").unwrap();
        assert!(checkpoint(&cache.db()).unwrap(), "the WAL starts empty");
        let reader = Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: String = reader
            .query_row("SELECT value FROM kept", [], |row| row.get(0))
            .unwrap();

        let before = std::fs::metadata(&path).unwrap().len();
        assert_eq!(
            cache.compact_index().unwrap(),
            IndexCompaction::Vacuumed { before }
        );
        assert_eq!(cache.index_page_stats().unwrap().free_pages, 0);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), before);

        reader.execute_batch("COMMIT").unwrap();
        assert!(checkpoint(&cache.db()).unwrap());
        assert!(std::fs::metadata(&path).unwrap().len() < 1 << 20);
    }

    /// Small limits whose pace never shrinks a step: 64 pages, then 256,
    /// the most a step returns.
    const SMALL: TrimLimits = TrimLimits {
        start: 8 << 20,
        keep: 2 << 20,
        step: 1 << 20,
        step_time: Duration::from_secs(3600),
    };

    /// An incremental index with `mib` MiB of dropped rows beside one live
    /// row.
    fn incremental_sparse_index(path: &std::path::Path, mib: u64) -> FileHashCache<'static> {
        let db = Connection::open(path).unwrap();
        db.execute_batch(&format!(
            "PRAGMA auto_vacuum = INCREMENTAL;
             PRAGMA journal_mode = WAL;
             CREATE TABLE legacy(payload BLOB);
             INSERT INTO legacy VALUES (zeroblob({}));
             CREATE TABLE kept(value TEXT);
             INSERT INTO kept VALUES ('live');",
            mib << 20
        ))
        .unwrap();
        drop(db);
        let cache = FileHashCache::open(path).unwrap();
        cache.db().execute_batch("DROP TABLE legacy").unwrap();
        cache
    }

    fn kept_row(cache: &FileHashCache<'_>) -> String {
        cache
            .db()
            .query_row("SELECT value FROM kept", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn a_vacuum_leaves_the_index_incremental() {
        let dir = tempfile::tempdir().unwrap();
        let cache = sparse_index(&dir.path().join("index.db"));
        assert!(!cache.index_is_incremental().unwrap());
        assert!(matches!(
            cache.compact_index().unwrap(),
            IndexCompaction::Compacted { .. }
        ));
        assert!(
            cache.index_is_incremental().unwrap(),
            "the VACUUM must convert the index"
        );
        assert_eq!(kept_row(&cache), "live");
    }

    #[test]
    fn a_dense_index_is_vacuumed_once_to_make_it_incremental() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE kept(value TEXT); INSERT INTO kept VALUES ('live');")
            .unwrap();
        drop(db);
        let cache = FileHashCache::open(&path).unwrap();
        assert!(!cache.index_is_incremental().unwrap());
        assert!(!cache.index_page_stats().unwrap().should_compact());
        assert_eq!(cache.compact_index().unwrap(), IndexCompaction::NotNeeded);

        assert!(matches!(
            cache.compact_index_to_incremental().unwrap(),
            IndexCompaction::Compacted { .. }
        ));
        assert!(cache.index_is_incremental().unwrap());
        assert_eq!(kept_row(&cache), "live");
        assert_eq!(
            cache.compact_index_to_incremental().unwrap(),
            IndexCompaction::NotNeeded,
            "an incremental index needs no second VACUUM"
        );
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn a_trim_returns_the_free_pages_past_the_keep_in_steps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let cache = incremental_sparse_index(&path, 12);
        let before = cache.index_page_stats().unwrap();
        assert!(before.free_bytes() >= 12 << 20);

        let IndexTrim::Trimmed(trimmed) = cache.trim_index(Duration::from_secs(120), SMALL).unwrap()
        else {
            panic!("an incremental index past the start must be trimmed");
        };
        assert_eq!(trimmed.stop, TrimStop::Done);
        assert_eq!(trimmed.before, before);
        let keep_pages = SMALL.keep / before.page_size;
        assert_eq!(trimmed.after.free_pages, keep_pages, "{trimmed:?}");
        let step_pages = SMALL.step / before.page_size;
        let excess = before.free_pages - keep_pages;
        assert_eq!(
            u64::from(trimmed.steps),
            1 + (excess - TRIM_FIRST_STEP_PAGES).div_ceil(step_pages),
            "64 pages first, then {step_pages} a step: each step returns what it asks"
        );
        assert_eq!(cache.index_page_stats().unwrap(), trimmed.after);
        assert_eq!(trimmed.freed_bytes(), excess * before.page_size);
        assert_eq!(kept_row(&cache), "live");

        assert!(checkpoint(&cache.db()).unwrap());
        let len = std::fs::metadata(&path).unwrap().len();
        assert_eq!(len, trimmed.after.file_bytes(), "the checkpoint shrinks the file");
        assert!(len < (SMALL.keep + (1 << 20)));
        assert_eq!(
            cache.trim_index(Duration::from_secs(120), SMALL).unwrap(),
            IndexTrim::NotNeeded
        );
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn a_trim_needs_an_incremental_index_with_enough_free_pages() {
        let dir = tempfile::tempdir().unwrap();
        let sparse = sparse_index(&dir.path().join("none.db"));
        assert_eq!(
            sparse.trim_index(Duration::from_secs(120), SMALL).unwrap(),
            IndexTrim::NotIncremental
        );
        let small = incremental_sparse_index(&dir.path().join("small.db"), 4);
        let free = small.index_page_stats().unwrap().free_bytes();
        assert!(free > 0 && free < SMALL.start);
        assert_eq!(
            small.trim_index(Duration::from_secs(120), SMALL).unwrap(),
            IndexTrim::NotNeeded
        );
    }

    #[test]
    #[cfg(any(unix, windows))]
    fn a_busy_index_or_a_spent_budget_stops_the_trim_between_steps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        let cache = incremental_sparse_index(&path, 12);
        let before = cache.index_page_stats().unwrap();

        let spent = cache.trim_index(Duration::ZERO, SMALL).unwrap();
        let IndexTrim::Trimmed(spent) = spent else {
            panic!("{spent:?}");
        };
        assert_eq!((spent.stop, spent.steps, spent.after), (TrimStop::Budget, 0, before));

        cache.db().pragma_update(None, "busy_timeout", "0").unwrap();
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let busy = cache.trim_index(Duration::from_secs(120), SMALL).unwrap();
        let IndexTrim::Trimmed(busy) = busy else {
            panic!("{busy:?}");
        };
        assert_eq!((busy.stop, busy.steps, busy.after), (TrimStop::Busy, 0, before));
        writer.execute_batch("COMMIT").unwrap();

        let IndexTrim::Trimmed(done) = cache.trim_index(Duration::from_secs(120), SMALL).unwrap()
        else {
            panic!("the trim must go on once the writer is gone");
        };
        assert_eq!(done.stop, TrimStop::Done);
        assert!(done.steps > 0);
    }

    #[test]
    fn a_step_is_sized_to_the_pace_of_the_last() {
        let max = 1024;
        let ms = Duration::from_millis;
        assert_eq!(next_step_pages(64, ms(1), ms(100), max), 256, "at most four times the last");
        assert_eq!(next_step_pages(256, ms(1), ms(100), max), max, "at most the limit");
        assert_eq!(next_step_pages(1024, ms(200), ms(100), max), 512, "a slow step halves the next");
        assert_eq!(next_step_pages(64, ms(10_000), ms(100), max), TRIM_MIN_STEP_PAGES);
        assert_eq!(next_step_pages(64, Duration::ZERO, ms(100), max), 256);
        assert_eq!(next_step_pages(4, ms(10_000), ms(100), 8), TRIM_MIN_STEP_PAGES.min(8));
    }
}
