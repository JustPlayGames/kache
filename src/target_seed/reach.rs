//! Which donor artifacts the running kache's keys give.
//!
//! A long-lived target holds units an older kache built. Their bytes can
//! still be blobs in the store, yet the running kache compiles the same
//! Cargo unit to other bytes (a flag it adds, the form it compiles a
//! checkout's crates in), so every crate above a copied unit keys apart
//! and is stored under keys no other build asks for. A unit is seeded only
//! when each of its artifacts is the blob of an entry this engine stored or
//! hit, which shows that one of its keys gives those bytes.
//!
//! The index keeps when each entry was last stored or hit, not by which
//! kache, and in whole seconds. The cache names the engine that serves it
//! and from which second on ([`EPOCH_FILE`]): the hash of its executable's
//! bytes, and the second after it took over. A seeding by that engine takes
//! the entries stored or hit from then on. Right after an update no entry
//! qualifies and the target is left to the cache, unseeded, until builds of
//! the new engine have stored or hit what a donor holds. A seeding whose
//! engine is not the one the file names, or that cannot read it, seeds
//! nothing that has artifacts, and starts an epoch for its engine.
//!
//! A daemon executes its clients' compiles with its own engine, so its start
//! decides: it keeps only an epoch a daemon of its engine started, and
//! starts one past whatever the daemon before it stamped while it drained.
//! A seeding with no daemon of its engine yet starts one of its own, which
//! the next daemon replaces.

use std::collections::HashSet;
use std::path::Path;
use std::sync::OnceLock;

/// The file in a cache directory naming the engine that serves it and
/// since when: its identity, unix seconds, and who started the epoch
/// (`daemon` or `seeding`), separated by spaces.
pub(crate) const EPOCH_FILE: &str = "engine-epoch";

/// The running engine: the hash of its executable's bytes, so a daemon's
/// copy of the engine (Windows) is the same engine and any rebuild is
/// another. On Linux the running image is read, also once an update has
/// replaced the file. `None` when the executable cannot be read.
pub(crate) fn engine_identity() -> Option<&'static str> {
    static IDENTITY: OnceLock<Option<String>> = OnceLock::new();
    IDENTITY
        .get_or_init(|| {
            #[cfg(target_os = "linux")]
            let exe = std::path::PathBuf::from("/proc/self/exe");
            #[cfg(not(target_os = "linux"))]
            let exe = std::env::current_exe().ok()?;
            kache_store::file_hash::hash_file(&exe).ok()
        })
        .as_deref()
}

/// Who started an epoch ([`EPOCH_FILE`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Starter {
    /// A daemon, at its start.
    Daemon,
    /// A seeding that found no epoch of its engine.
    Seeding,
}

impl Starter {
    fn word(self) -> &'static str {
        match self {
            Self::Daemon => "daemon",
            Self::Seeding => "seeding",
        }
    }
}

/// The unix second after `now`: an epoch starts there, so that no stamp of
/// the second it was decided in, another engine's among them, counts.
fn next_second() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |now| now.as_secs() as i64 + 1)
}

/// For a daemon that now serves `cache_dir`: keep the epoch a daemon of
/// this engine started, or start one from the second after `started` (unix
/// seconds, read before it took a request). Off the start's path: the
/// engine's hash is read on a thread of its own, and a seeding before it
/// lands finds no epoch and seeds nothing.
pub(crate) fn note_daemon_start(cache_dir: &Path) {
    let epoch = next_second();
    let cache_dir = cache_dir.to_path_buf();
    let noted = std::thread::Builder::new()
        .name("kache-epoch".into())
        .spawn(move || {
            let Some(identity) = engine_identity() else {
                return;
            };
            if let Err(error) = note_start_at(&cache_dir, identity, epoch, Starter::Daemon) {
                tracing::debug!("could not note this engine's epoch: {error:#}");
            }
        });
    if let Err(error) = noted {
        tracing::debug!("could not note this engine's epoch: {error}");
    }
}

/// For a seeding by this engine: the epoch the cache names for it, or a new
/// one from the next second when it names none (no daemon of this engine
/// has served the cache).
pub(crate) fn epoch_for_seeding(cache_dir: &Path) -> Option<i64> {
    let identity = engine_identity()?;
    if let Some(epoch) = epoch_for(cache_dir, identity) {
        return Some(epoch);
    }
    let epoch = next_second();
    if let Err(error) = note_start_at(cache_dir, identity, epoch, Starter::Seeding) {
        tracing::debug!("could not note this engine's epoch: {error:#}");
    }
    Some(epoch)
}

/// Note `identity`'s epoch from `epoch` (unix seconds) on, started by
/// `starter`. A daemon keeps one a daemon of its engine started; a seeding
/// keeps any of its engine.
pub(crate) fn note_start_at(
    cache_dir: &Path,
    identity: &str,
    epoch: i64,
    starter: Starter,
) -> anyhow::Result<()> {
    if let Some((named, _, by)) = read(cache_dir)
        && named == identity
        && (by == Starter::Daemon || starter == Starter::Seeding)
    {
        return Ok(());
    }
    std::fs::create_dir_all(cache_dir)?;
    kache_store::atomic::atomic_replace(
        &cache_dir.join(EPOCH_FILE),
        format!("{identity} {epoch} {}\n", starter.word()).as_bytes(),
    )
}

/// The epoch file's engine, second and starter.
fn read(cache_dir: &Path) -> Option<(String, i64, Starter)> {
    let text = std::fs::read_to_string(cache_dir.join(EPOCH_FILE)).ok()?;
    let mut fields = text.split_whitespace();
    let named = fields.next()?.to_owned();
    let since = fields.next()?.parse().ok()?;
    let by = match fields.next()? {
        "daemon" => Starter::Daemon,
        "seeding" => Starter::Seeding,
        _ => return None,
    };
    Some((named, since, by))
}

/// From which second (unix) `identity`'s stores and hits count in
/// `cache_dir`, if the file names that engine.
pub(crate) fn epoch_for(cache_dir: &Path, identity: &str) -> Option<i64> {
    read(cache_dir).and_then(|(named, since, _)| (named == identity).then_some(since))
}

/// The blobs a seeding may copy: those of the entries the running engine
/// stored or hit ([`Reached::of`]).
#[derive(Debug, Default)]
pub(crate) struct Reached {
    blobs: HashSet<String>,
    #[cfg(test)]
    every: bool,
}

impl Reached {
    /// The blobs of the entries `store` holds that were stored or hit from
    /// this engine's epoch in `cache_dir` on ([`EPOCH_FILE`],
    /// [`epoch_for_seeding`]); none when the engine is unknown or the index
    /// cannot say.
    pub(crate) fn of(store: &crate::store::Store, cache_dir: &Path) -> Self {
        let Some(since) = epoch_for_seeding(cache_dir) else {
            return Self::default();
        };
        Self::accessed_since(store, since)
    }

    /// The blobs of the entries stored or hit from `since` (unix seconds) on.
    pub(crate) fn accessed_since(store: &crate::store::Store, since: i64) -> Self {
        match store.blobs_accessed_since(since) {
            Ok(blobs) => Self {
                blobs,
                #[cfg(test)]
                every: false,
            },
            Err(error) => {
                tracing::debug!(
                    "not seeding: the index did not say what this kache reached: {error:#}"
                );
                Self::default()
            }
        }
    }

    /// Every blob, for tests of what a seeding does with the units it may
    /// copy.
    #[cfg(test)]
    pub(crate) fn every() -> Self {
        Self {
            every: true,
            ..Self::default()
        }
    }

    /// Whether the blob `hash` is one the running engine reached.
    pub(crate) fn holds(&self, hash: &str) -> bool {
        #[cfg(test)]
        if self.every {
            return true;
        }
        self.blobs.contains(hash)
    }

    /// How many blobs it holds.
    pub(crate) fn len(&self) -> usize {
        self.blobs.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daemon keeps an epoch a daemon of its engine started, so what it
    /// stored or hit before a restart still counts; another engine's, or one
    /// a seeding started, gives way to its own. A seeding keeps any epoch of
    /// its engine and starts one only where the file names another.
    #[test]
    fn a_daemon_keeps_its_engines_epoch_and_replaces_any_other() {
        let cache = tempfile::tempdir().unwrap();
        let cache = cache.path();
        assert_eq!(epoch_for(cache, "one"), None);
        note_start_at(cache, "one", 100, Starter::Seeding).unwrap();
        note_start_at(cache, "one", 150, Starter::Seeding).unwrap();
        assert_eq!(epoch_for(cache, "one"), Some(100));
        note_start_at(cache, "one", 200, Starter::Daemon).unwrap();
        note_start_at(cache, "one", 250, Starter::Daemon).unwrap();
        note_start_at(cache, "one", 260, Starter::Seeding).unwrap();
        assert_eq!(epoch_for(cache, "one"), Some(200));
        note_start_at(cache, "two", 300, Starter::Seeding).unwrap();
        assert_eq!(epoch_for(cache, "one"), None);
        assert_eq!(epoch_for(cache, "two"), Some(300));
    }
}
