//! The units a removed checkout leaves to start the next checkouts' from.
//!
//! A checkout's incremental state lives in its own target folder
//! ([`AUTO_ROOT`] beside each profile's `deps/`), and goes when the checkout
//! goes: removing a worktree once its work landed threw away the graphs the
//! next checkout's first edit of the same crates would have started from.
//! [`adopt`] moves the units of a checkout about to go that published a seed
//! into a pool beside the store, which mirrors a target folder's profiles
//! (`<cache>/seed-pool/debug`, `<cache>/seed-pool/<triple>/debug`). A receiver
//! looks a seed up there as in any other checkout's profile ([`profile`]), and
//! ranks it as it ranks theirs: the pool is no folder kept for others, so a
//! live checkout's graph made against the receiver's libraries goes first.
//!
//! The pool keeps the newest unit of each seed, and stays under
//! `[cache] seed_pool_max_size`: past it, the units used least recently go
//! first, an import being a use ([`note_use`]). Units move by rename, so a
//! checkout on the store's volume leaves its units in no time; one on another
//! volume has their newest sessions copied.

use super::*;
use std::io;

/// Under a store's cache folder: the profiles of adopted units.
pub(super) const POOL: &str = "seed-pool";
/// In an adopted unit: its bytes. The file's time is the unit's last use.
const ENTRY: &str = "seed-pool-entry";
/// Under the pool: held while units come in or go.
const LOCK: &str = "pool.lock";
/// How long an adoption waits for another to finish with the pool.
const LOCK_WAIT: Duration = Duration::from_secs(120);
/// Seeds read from one profile's index.
const MAX_SEEDS: usize = 4096;

/// What one [`adopt`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Adopted {
    /// Units moved into the pool, and their bytes.
    pub(crate) units: usize,
    pub(crate) bytes: u64,
    /// Seeds the checkout had that the pool kept a newer unit of, that a
    /// compile held, or that did not fit under the cap.
    pub(crate) skipped: usize,
    /// Older units of the same seeds the adopted ones replaced.
    pub(crate) replaced: usize,
    /// Units the cap removed, and their bytes.
    pub(crate) evicted: usize,
    pub(crate) evicted_bytes: u64,
    /// The pool's bytes afterwards.
    pub(crate) pool_bytes: u64,
}

/// The pool's profile under `cache_dir` for a target's profile `suffix`
/// (`debug`, `x86_64-unknown-linux-gnu/debug`), when units were adopted into
/// it. Canonical, as donor profiles must be.
pub(crate) fn profile(cache_dir: &Path, suffix: &Path) -> Option<PathBuf> {
    if suffix.as_os_str().is_empty() || !plain_relative(suffix) {
        return None;
    }
    let profile = fs::canonicalize(cache_dir).ok()?.join(POOL).join(suffix);
    real_directory(&profile.join(AUTO_ROOT).join(POLICY_VERSION)).then_some(profile)
}

/// Move the units of the Cargo target folders in `checkout` (the folder
/// itself when it is one, and those directly in it) that published a seed
/// into the pool under `cache_dir`, then bring the pool under `max_bytes`
/// (with a checkout that has none, too: a lowered cap applies at once).
/// `0` keeps nothing and empties the pool. Units a compile holds stay where
/// they are.
pub(crate) fn adopt(cache_dir: &Path, checkout: &Path, max_bytes: u64) -> io::Result<Adopted> {
    let mut adopted = Adopted::default();
    if max_bytes == 0 && !path_exists(&cache_dir.join(POOL)) {
        return Ok(adopted);
    }
    let profiles = if max_bytes == 0 {
        Vec::new()
    } else {
        profiles_in(checkout)
    };
    fs::create_dir_all(cache_dir)?;
    let pool = fs::canonicalize(cache_dir)?.join(POOL);
    if !ensure_real_directory(&pool) {
        return Err(io::Error::other(format!(
            "{} is not a directory",
            pool.display()
        )));
    }
    let _lock = lock_pool(&pool)?;
    for (source, suffix) in profiles {
        let into = pool.join(&suffix);
        if !ensure_profile(&pool, &suffix) {
            continue;
        }
        adopt_profile(&source, &into, max_bytes, &mut adopted);
    }
    evict(&pool, max_bytes, &mut adopted);
    Ok(adopted)
}

/// After a receiver imported the adopted unit in `unit_dir`: it was used now.
pub(super) fn note_use(unit_dir: &Path) {
    let entry = unit_dir.join(ENTRY);
    if fs::symlink_metadata(&entry).is_ok_and(|meta| meta.is_file()) {
        let _ = filetime::set_file_mtime(&entry, filetime::FileTime::now());
    }
}

/// The Cargo profiles in `checkout` that hold managed units, with their
/// place in their target folder: the target folders are `checkout` itself
/// and the folders directly in it that Cargo tagged (`CACHEDIR.TAG`), and
/// their profiles one or two levels down (`debug`, `<triple>/debug`).
fn profiles_in(checkout: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut targets = Vec::new();
    if tagged(checkout) {
        targets.push(checkout.to_path_buf());
    } else {
        targets.extend(subdirectories(checkout).into_iter().filter(|dir| tagged(dir)));
    }
    let mut profiles = Vec::new();
    for target in targets {
        for level in subdirectories(&target) {
            for profile in std::iter::once(level.clone()).chain(subdirectories(&level)) {
                if real_directory(&profile.join(AUTO_ROOT).join(POLICY_VERSION))
                    && let Ok(suffix) = profile.strip_prefix(&target)
                {
                    profiles.push((profile.clone(), suffix.to_path_buf()));
                }
            }
        }
    }
    profiles
}

fn tagged(dir: &Path) -> bool {
    fs::symlink_metadata(dir.join("CACHEDIR.TAG")).is_ok_and(|meta| meta.is_file())
}

/// The real directories directly in `dir`, never through a symlink.
fn subdirectories(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

fn plain_relative(path: &Path) -> bool {
    path.components()
        .all(|component| matches!(component, Component::Normal(_)))
}

/// The pool's profile `suffix` with its policy folders, created as real
/// directories below `pool`, never through a symlink.
fn ensure_profile(pool: &Path, suffix: &Path) -> bool {
    if !plain_relative(suffix) {
        return false;
    }
    let mut dir = pool.to_path_buf();
    for part in suffix.components() {
        dir.push(part);
        if !ensure_real_directory(&dir) {
            return false;
        }
    }
    let auto_root = dir.join(AUTO_ROOT);
    ensure_real_directory(&auto_root)
        && ensure_real_directory(&auto_root.join(POLICY_VERSION))
        && ensure_real_directory(&auto_root.join(worktree_seed::SEEDS))
}

struct PoolLock(File);

impl Drop for PoolLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn lock_pool(pool: &Path) -> io::Result<PoolLock> {
    let path = pool.join(LOCK);
    if unsafe_file(&path) {
        return Err(io::Error::other(format!("{} is not a file", path.display())));
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)?;
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(PoolLock(file)),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(LOCK_POLL);
            }
            Err(fs::TryLockError::WouldBlock) => {
                return Err(io::Error::other("another adoption held the seed pool"));
            }
            Err(fs::TryLockError::Error(error)) => return Err(error),
        }
    }
}

/// The unit `unit_key` of the profile whose policy root is `auto_root`.
fn unit_at(auto_root: &Path, unit_key: &str) -> AdaptiveUnit {
    let unit_dir = auto_root.join(POLICY_VERSION).join(unit_key);
    AdaptiveUnit {
        source_file: None,
        dep_info: None,
        invocation_cwd: None,
        original_incremental: auto_root.with_file_name("incremental"),
        unit_key: unit_key.to_owned(),
        state_path: unit_dir.join("state.json"),
        lock_path: unit_dir.join("unit.lock"),
        rustc_dir: unit_dir.join("rustc"),
        unit_dir,
        policy_guard: Vec::new(),
    }
}

/// The lock of an existing unit, if no compile holds it. Never creates one.
fn try_lock_unit(unit: &AdaptiveUnit) -> Option<UnitLock> {
    if !fs::symlink_metadata(&unit.lock_path).is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&unit.lock_path)
        .ok()?;
    file.try_lock().ok()?;
    Some(UnitLock(file))
}

/// Whether `unit`, whose lock the caller holds, is a seed a receiver may
/// take: its last compile ended, published `key`, and left a graph.
fn seeds(unit: &AdaptiveUnit, key: &str) -> bool {
    let marker = unit.unit_dir.join(worktree_seed::MARKER);
    fs::symlink_metadata(&marker).is_ok_and(|meta| meta.is_file() && meta.len() == 64)
        && fs::read_to_string(&marker).ok().as_deref() == Some(key)
        && matches!(
            unit.load_state(),
            LoadedState::Missing
                | LoadedState::Valid(DiskState {
                    in_flight: false,
                    ..
                })
        )
        && nonempty_real_directory(&unit.rustc_dir)
}

/// When the unit last published its seed.
fn published(unit: &AdaptiveUnit) -> Option<SystemTime> {
    fs::symlink_metadata(unit.unit_dir.join(worktree_seed::MARKER))
        .and_then(|meta| meta.modified())
        .ok()
}

fn adopt_profile(source: &Path, into: &Path, max_bytes: u64, adopted: &mut Adopted) {
    let source_root = source.join(AUTO_ROOT);
    let Ok(entries) = fs::read_dir(source_root.join(worktree_seed::SEEDS)) else {
        return;
    };
    for entry in entries.take(MAX_SEEDS).flatten() {
        let Some(key) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let Some(unit_key) = (meta.is_file() && meta.len() == 64)
            .then(|| fs::read_to_string(entry.path()).ok())
            .flatten()
            .filter(|name| valid_hex_digest(&key) && valid_hex_digest(name))
        else {
            continue;
        };
        let indexed = meta.modified().unwrap_or_else(|_| SystemTime::now());
        let unit = unit_at(&source_root, &unit_key);
        match adopt_unit(&unit, &key, indexed, into, max_bytes) {
            Some((bytes, replaced)) => {
                adopted.units += 1;
                adopted.bytes += bytes;
                adopted.replaced += usize::from(replaced);
            }
            None => adopted.skipped += 1,
        }
    }
}

/// Move `unit`, which its profile's index names under `key` since
/// `indexed`, into the pool's profile `into`. Its bytes, and whether it
/// replaced an older unit of the same seed.
fn adopt_unit(
    unit: &AdaptiveUnit,
    key: &str,
    indexed: SystemTime,
    into: &Path,
    max_bytes: u64,
) -> Option<(u64, bool)> {
    let into_root = into.join(AUTO_ROOT);
    let index_entry = into_root.join(worktree_seed::SEEDS).join(key);
    let lock = try_lock_unit(unit)?;
    if !seeds(unit, key) {
        return None;
    }
    // The pool keeps the newest unit of each seed.
    let previous = fs::read_to_string(&index_entry)
        .ok()
        .filter(|name| valid_hex_digest(name) && name != &unit.unit_key);
    if let Some(previous) = &previous
        && published(&unit_at(&into_root, previous)) >= published(unit)
    {
        return None;
    }
    cleanup::drop_superseded_sessions(&unit.rustc_dir);
    let bytes = tree_bytes(&unit.unit_dir)?;
    if bytes > max_bytes {
        return None;
    }
    let adopted = unit_at(&into_root, &unit.unit_key);
    if path_exists(&adopted.unit_dir) && !discard(&adopted) {
        return None;
    }
    // A directory with an open file in it does not move on Windows.
    drop(lock);
    if fs::rename(&unit.unit_dir, &adopted.unit_dir).is_err() && !copy_unit_into(unit, &adopted) {
        return None;
    }
    // Checked again where it landed: no compile may have taken it meanwhile.
    let Some(_lock) = try_lock_unit(&adopted).filter(|_| seeds(&adopted, key)) else {
        discard(&adopted);
        return None;
    };
    let recorded = fs::write(adopted.unit_dir.join(ENTRY), format!("{bytes}\n")).is_ok()
        && worktree_seed::write_small_file(
            &into_root.join(worktree_seed::SEEDS),
            &index_entry,
            unit.unit_key.as_bytes(),
        );
    if !recorded {
        discard(&adopted);
        return None;
    }
    // Ranked among donors as the checkout ranked it: by when it was indexed.
    let _ = filetime::set_file_mtime(&index_entry, filetime::FileTime::from_system_time(indexed));
    if let Some(previous) = &previous {
        discard(&unit_at(&into_root, previous));
    }
    Some((bytes, previous.is_some()))
}

/// Put the graph a compile for the store made in `graph` into the pool under
/// `cache_dir`, in its profile `suffix`, as the seed `key` with the record
/// `externs` ([`super::stored_seed`]): moved when the pool is on its volume,
/// copied otherwise. It replaces the pool's unit of that seed, and the pool
/// stays under `max_bytes`. Whether the pool took it; the caller removes what
/// is left of `graph`.
pub(super) fn publish_stored(
    cache_dir: &Path,
    suffix: &Path,
    graph: &Path,
    key: &str,
    externs: Option<&worktree_seed::ExternRecord>,
    max_bytes: u64,
) -> bool {
    if !valid_hex_digest(key) || !nonempty_real_directory(graph) {
        return false;
    }
    let Some(pool) = fs::create_dir_all(cache_dir)
        .and_then(|()| fs::canonicalize(cache_dir))
        .ok()
        .map(|cache| cache.join(POOL))
    else {
        return false;
    };
    if !ensure_real_directory(&pool) || !ensure_profile(&pool, suffix) {
        return false;
    }
    let Ok(_lock) = lock_pool(&pool) else {
        return false;
    };
    let into_root = pool.join(suffix).join(AUTO_ROOT);
    let units = into_root.join(POLICY_VERSION);
    sweep_stages(&units);
    let Ok(stage) = tempfile::Builder::new().prefix(STAGE).tempdir_in(&units) else {
        return false;
    };
    let rustc = stage.path().join("rustc");
    let moved = fs::rename(graph, &rustc).is_ok() || {
        let mut budget = worktree_seed::CopyBudget {
            files: worktree_seed::MAX_COPY_FILES,
            bytes: worktree_seed::MAX_COPY_BYTES,
        };
        fs::create_dir(&rustc).is_ok()
            && worktree_seed::copy_tree(graph, &rustc, &mut budget, 0).is_ok()
    };
    if !moved {
        return false;
    }
    cleanup::drop_superseded_sessions(&rustc);
    let recorded = File::create(stage.path().join("unit.lock")).is_ok()
        && externs.is_none_or(|externs| {
            worktree_seed::write_small_file(
                stage.path(),
                &stage.path().join(worktree_seed::EXTERNS),
                externs.render().as_bytes(),
            )
        })
        && worktree_seed::write_small_file(
            stage.path(),
            &stage.path().join(worktree_seed::MARKER),
            key.as_bytes(),
        );
    let Some(bytes) = tree_bytes(stage.path()).filter(|bytes| recorded && *bytes <= max_bytes)
    else {
        return false;
    };
    if fs::write(stage.path().join(ENTRY), format!("{bytes}\n")).is_err() {
        return false;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let mut hasher = blake3::Hasher::new();
    fold(&mut hasher, b"kache-stored-seed");
    fold(&mut hasher, key.as_bytes());
    fold(&mut hasher, &nanos.to_le_bytes());
    fold(&mut hasher, &std::process::id().to_le_bytes());
    let unit_key = hasher.finalize().to_hex().to_string();
    let unit = unit_at(&into_root, &unit_key);
    let index_entry = into_root.join(worktree_seed::SEEDS).join(key);
    let previous = fs::read_to_string(&index_entry)
        .ok()
        .filter(|name| valid_hex_digest(name) && name != &unit_key);
    if fs::rename(stage.path(), &unit.unit_dir).is_err() {
        return false;
    }
    let _ = stage.keep();
    if !worktree_seed::write_small_file(
        &into_root.join(worktree_seed::SEEDS),
        &index_entry,
        unit_key.as_bytes(),
    ) {
        discard(&unit);
        return false;
    }
    if let Some(previous) = &previous {
        discard(&unit_at(&into_root, previous));
    }
    evict(&pool, max_bytes, &mut Adopted::default());
    true
}

/// Folders a stored graph is staged in under a profile's units, named so
/// that no unit lookup takes them ([`valid_hex_digest`]).
const STAGE: &str = ".stored-";
/// A stage left this long was a publication's that never finished.
const ABANDONED_STAGE: Duration = Duration::from_secs(24 * 3600);

fn sweep_stages(units: &Path) {
    let Ok(entries) = fs::read_dir(units) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry.file_name().to_str().is_some_and(|name| name.starts_with(STAGE))
            && fs::symlink_metadata(entry.path())
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > ABANDONED_STAGE);
        if stale {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// Copy `unit` (its newest sessions, its record and marker) to `adopted`,
/// as an import copies a donor's: for a checkout on another volume than the
/// pool. The unit stays where it is.
fn copy_unit_into(unit: &AdaptiveUnit, adopted: &AdaptiveUnit) -> bool {
    let Some(_lock) = try_lock_unit(unit) else {
        return false;
    };
    let Some(parent) = adopted.unit_dir.parent() else {
        return false;
    };
    let Ok(stage) = tempfile::Builder::new().prefix("adopt-").tempdir_in(parent) else {
        return false;
    };
    let mut budget = worktree_seed::CopyBudget {
        files: worktree_seed::MAX_COPY_FILES,
        bytes: worktree_seed::MAX_COPY_BYTES,
    };
    let copied = fs::create_dir(stage.path().join("rustc")).is_ok()
        && worktree_seed::copy_tree(&unit.rustc_dir, &stage.path().join("rustc"), &mut budget, 0)
            .is_ok()
        && File::create(stage.path().join("unit.lock")).is_ok()
        && [worktree_seed::MARKER, worktree_seed::EXTERNS, "state.json"]
            .into_iter()
            .all(|name| {
                let from = unit.unit_dir.join(name);
                definitely_missing(&from) || fs::copy(&from, stage.path().join(name)).is_ok()
            });
    copied && fs::rename(stage.path(), &adopted.unit_dir).is_ok()
}

/// Remove an adopted unit unless a receiver is copying it: under its lock,
/// the index's entry that names it and its marker first, so that no
/// receiver takes what is left, then the rest. Whether it is gone.
fn discard(unit: &AdaptiveUnit) -> bool {
    {
        let Some(_lock) = try_lock_unit(unit) else {
            return definitely_missing(&unit.unit_dir);
        };
        forget(unit);
        let emptied = remove_path_safely(&unit.unit_dir.join(worktree_seed::MARKER))
            && remove_path_safely(&unit.unit_dir.join(ENTRY))
            && remove_path_safely(&unit.rustc_dir);
        if !emptied {
            return false;
        }
    }
    remove_path_safely(&unit.unit_dir)
}

/// The bytes of the files under `dir`, never through a symlink.
fn tree_bytes(dir: &Path) -> Option<u64> {
    let mut total = 0u64;
    let mut pending = vec![dir.to_path_buf()];
    let mut files = 0usize;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).ok()? {
            let entry = entry.ok()?;
            let meta = fs::symlink_metadata(entry.path()).ok()?;
            files += 1;
            if files > worktree_seed::MAX_COPY_FILES {
                return None;
            }
            if meta.is_dir() {
                pending.push(entry.path());
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Some(total)
}

/// An adopted unit as [`evict`] weighs it.
struct Held {
    used: SystemTime,
    bytes: u64,
    auto_root: PathBuf,
    unit_key: String,
}

/// Bring the pool under `max_bytes`, the units used least recently first;
/// a unit a receiver is copying stays. Units left without their entry (an
/// adoption that stopped part-way) go first.
fn evict(pool: &Path, max_bytes: u64, adopted: &mut Adopted) {
    let mut held = Vec::new();
    for auto_root in auto_roots(pool) {
        let Ok(entries) = fs::read_dir(auto_root.join(POLICY_VERSION)) else {
            continue;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !valid_hex_digest(&name) {
                continue;
            }
            let unit = unit_at(&auto_root, &name);
            let recorded = fs::symlink_metadata(unit.unit_dir.join(ENTRY))
                .ok()
                .filter(fs::Metadata::is_file)
                .and_then(|meta| {
                    let bytes = fs::read_to_string(unit.unit_dir.join(ENTRY)).ok()?;
                    Some((meta.modified().ok()?, bytes.trim().parse::<u64>().ok()?))
                });
            match recorded {
                Some((used, bytes)) => held.push(Held {
                    used,
                    bytes,
                    auto_root: auto_root.clone(),
                    unit_key: name,
                }),
                None => {
                    discard(&unit);
                }
            }
        }
    }
    held.sort_by_key(|unit| unit.used);
    let mut total: u64 = held.iter().map(|unit| unit.bytes).sum();
    for unit in held {
        if total <= max_bytes {
            break;
        }
        if discard(&unit_at(&unit.auto_root, &unit.unit_key)) {
            total -= unit.bytes;
            adopted.evicted += 1;
            adopted.evicted_bytes += unit.bytes;
        }
    }
    adopted.pool_bytes = total;
}

/// Remove the pool index's entry that names `unit`, so no receiver looks for it.
fn forget(unit: &AdaptiveUnit) {
    let Ok(key) = fs::read_to_string(unit.unit_dir.join(worktree_seed::MARKER)) else {
        return;
    };
    let Some(auto_root) = unit.unit_dir.parent().and_then(Path::parent) else {
        return;
    };
    let entry = auto_root.join(worktree_seed::SEEDS).join(key.trim());
    if valid_hex_digest(key.trim())
        && fs::read_to_string(&entry).ok().as_deref() == Some(unit.unit_key.as_str())
    {
        let _ = fs::remove_file(entry);
    }
}

/// The policy roots of the pool's profiles, one or two levels down.
fn auto_roots(pool: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for level in subdirectories(pool) {
        for profile in std::iter::once(level.clone()).chain(subdirectories(&level)) {
            let auto_root = profile.join(AUTO_ROOT);
            if real_directory(&auto_root.join(POLICY_VERSION)) {
                roots.push(auto_root);
            }
        }
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;
    use worktree_seed::{Import, import_from, publish};

    /// A checkout at `root` whose build of one crate published `key`, with
    /// `graph` as its graph, in a target folder Cargo tagged.
    fn landed(root: &Path, key: &str, graph: &[u8]) -> AdaptiveUnit {
        let unit = sample(root);
        let lease = unit.try_immediate().unwrap();
        fs::write(unit.rustc_dir.join("graph"), graph).unwrap();
        publish(&unit, Some(key), None);
        assert!(lease.finish(CompileOutcome::Success));
        fs::write(root.join("target/CACHEDIR.TAG"), b"Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
        unit
    }

    /// The managed unit of one crate's compile in the checkout at `root`.
    fn sample(root: &Path) -> AdaptiveUnit {
        let profile = root.join("target/debug");
        fs::create_dir_all(profile.join("deps")).unwrap();
        let args = RustcArgs::parse(&[
            "/toolchain/bin/rustc".into(),
            "--crate-name".into(),
            "sample".into(),
            "src/lib.rs".into(),
            "--out-dir".into(),
            profile.join("deps").display().to_string(),
            "-Cincremental=".to_owned() + profile.join("incremental").to_str().unwrap(),
            "-Cextra-filename=-1234abcd".into(),
            format!("-Zremap-cwd-prefix={}", worktree_seed::REMAP_PREFIX),
        ])
        .unwrap();
        AdaptiveUnit::eligible(&args, b"guard").unwrap()
    }

    /// The pool keeps one graph of a seed, however often the store's
    /// compiles make it: a newer one replaces the older.
    #[test]
    fn a_stored_graph_replaces_the_pools_older_graph_of_its_seed() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let key = "a".repeat(64);
        let session = "sample-1/s-1-a-b";
        let publish = |bytes: &[u8]| {
            let graph = temp.path().join("graph");
            fs::create_dir_all(graph.join(session)).unwrap();
            fs::write(graph.join(session).join("dep-graph.bin"), bytes).unwrap();
            assert!(publish_stored(&cache, Path::new("debug"), &graph, &key, None, 1 << 20));
            assert!(!graph.exists());
        };
        publish(b"first");
        publish(b"second");
        let root = profile(&cache, Path::new("debug")).unwrap().join(AUTO_ROOT);
        let units: Vec<String> = fs::read_dir(root.join(POLICY_VERSION))
            .unwrap()
            .flatten()
            .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
            .collect();
        let named = fs::read_to_string(root.join(worktree_seed::SEEDS).join(&key)).unwrap();
        assert_eq!(units, std::slice::from_ref(&named));
        assert_eq!(
            fs::read(root.join(POLICY_VERSION).join(named).join("rustc").join(session).join("dep-graph.bin")).unwrap(),
            b"second"
        );
    }

    /// Adopt the checkout `name` under `root` into the pool of `cache`, then
    /// remove it as a landing does.
    fn adopt_gone(root: &Path, cache: &Path, name: &str, max_bytes: u64) -> Adopted {
        let adopted = adopt(cache, &root.join(name), max_bytes).unwrap();
        fs::remove_dir_all(root.join(name)).unwrap();
        adopted
    }

    /// The graph a new checkout `name`'s first compile starts from, looked
    /// up under `key` in the pool as a receiver looks it up.
    fn first_compile(root: &Path, cache: &Path, name: &str, key: &str) -> Option<Vec<u8>> {
        let receiver = sample(&root.join(name));
        let _lease = receiver.try_immediate().unwrap();
        let pool = profile(cache, Path::new("debug"))?;
        match import_from(&receiver, &[pool], key, None) {
            Import::Copied { .. } => Some(fs::read(receiver.rustc_dir.join("graph")).unwrap()),
            Import::Absent => None,
        }
    }

    fn published_before(unit: &AdaptiveUnit, secs: u64) {
        let then = SystemTime::now() - Duration::from_secs(secs);
        let marker = unit.unit_dir.join(worktree_seed::MARKER);
        filetime::set_file_mtime(marker, filetime::FileTime::from_system_time(then)).unwrap();
    }

    /// The units a checkout published seeds with outlive the checkout and
    /// start the next checkout's first compile of the same crate. The pool
    /// keeps the newest unit of each seed, whichever checkout goes last.
    #[test]
    fn a_removed_checkouts_seed_starts_the_next_checkouts_first_compile() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let cache = root.join("cache");
        let key = "a".repeat(64);
        let older = landed(&root.join("older"), &key, b"older");
        published_before(&older, 7200);
        landed(&root.join("newer"), &key, b"newer");
        let oldest = landed(&root.join("oldest"), &key, b"oldest");
        published_before(&oldest, 3 * 3600);
        assert_eq!(first_compile(&root, &cache, "before", &key), None);

        let first = adopt_gone(&root, &cache, "older", 1 << 30);
        assert_eq!((first.units, first.replaced), (1, 0));
        assert_eq!(first_compile(&root, &cache, "next", &key).as_deref(), Some(&b"older"[..]));
        let second = adopt_gone(&root, &cache, "newer", 1 << 30);
        assert_eq!((second.units, second.replaced), (1, 1));
        let third = adopt_gone(&root, &cache, "oldest", 1 << 30);
        assert_eq!((third.units, third.skipped), (0, 1));
        assert_eq!(first_compile(&root, &cache, "later", &key).as_deref(), Some(&b"newer"[..]));
        assert_eq!(third.pool_bytes, second.bytes, "one unit per seed");
    }

    /// Past its cap the pool drops the units used least recently, an import
    /// being a use, and never one a receiver is copying.
    #[test]
    fn past_its_cap_the_pool_drops_the_least_recently_used_unit_but_never_a_held_one() {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let cache = root.join("cache");
        let keys: Vec<String> = ["1", "2", "3", "4"].iter().map(|digit| digit.repeat(64)).collect();
        let units: Vec<AdaptiveUnit> = (0..4)
            .map(|at| landed(&root.join(format!("c{at}")), &keys[at], &[b'x'; 4096]))
            .collect();
        let one = adopt_gone(&root, &cache, "c0", 1 << 30).bytes;
        adopt_gone(&root, &cache, "c1", 1 << 30);
        assert!(first_compile(&root, &cache, "uses-c0", &keys[0]).is_some());

        let third = adopt_gone(&root, &cache, "c2", 2 * one);
        assert_eq!((third.evicted, third.pool_bytes), (1, 2 * one), "c1 was used least recently");
        let pool_root = profile(&cache, Path::new("debug")).unwrap().join(AUTO_ROOT);
        let copying = try_lock_unit(&unit_at(&pool_root, &units[0].unit_key)).unwrap();
        let fourth = adopt_gone(&root, &cache, "c3", 2 * one);
        assert_eq!(fourth.evicted, 1, "c2 goes, as c0 is being copied");
        drop(copying);

        let kept: Vec<bool> = keys
            .iter()
            .map(|key| first_compile(&root, &cache, &format!("after-{}", &key[..1]), key).is_some())
            .collect();
        assert_eq!(kept, [true, false, false, true]);

        let off = adopt(&cache, &root.join("nothing"), 0).unwrap();
        assert_eq!((off.evicted, off.pool_bytes), (2, 0), "a cap of 0 empties the pool");
        assert!(first_compile(&root, &cache, "after-off", &keys[3]).is_none());
    }

    /// Free-space recovery frees the pool first: kept seeds are a copy of
    /// state any build makes again, so they go before a stored entry does,
    /// and a unit a receiver is copying stays.
    #[test]
    #[cfg(unix)]
    fn free_space_recovery_empties_the_pool_before_it_evicts_entries() {
        use kache_fs::{VolumeUsage, testutil::VolumeUsageGuard};
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        let cache = root.join("cache");
        let keys: Vec<String> = ["1", "2"].iter().map(|digit| digit.repeat(64)).collect();
        let units: Vec<AdaptiveUnit> = (0..2)
            .map(|at| landed(&root.join(format!("c{at}")), &keys[at], &[b'x'; 4096]))
            .collect();
        for at in 0..2 {
            // A cap far above the pool: only the disk can empty it.
            assert_eq!(adopt_gone(&root, &cache, &format!("c{at}"), 1 << 30).units, 1);
        }
        let mut config = crate::test_support::test_config(cache.clone());
        config.auto_recover_min_free_bytes = 100;
        let pool_root = profile(&cache, Path::new("debug")).unwrap().join(AUTO_ROOT);
        let copying = try_lock_unit(&unit_at(&pool_root, &units[0].unit_key)).unwrap();

        let roomy = VolumeUsageGuard::new(&root, Some(VolumeUsage { total: 1000, free: 900 }));
        crate::disk_recovery::run(&config);
        assert!(first_compile(&root, &cache, "roomy", &keys[1]).is_some(), "no pressure, no change");

        drop(roomy);
        let _full = VolumeUsageGuard::new(&root, Some(VolumeUsage { total: 1000, free: 10 }));
        crate::disk_recovery::run(&config);
        assert!(first_compile(&root, &cache, "full", &keys[1]).is_none(), "the pool went first");
        drop(copying);
        assert!(first_compile(&root, &cache, "held", &keys[0]).is_some(), "a unit being copied stayed");
    }
}
