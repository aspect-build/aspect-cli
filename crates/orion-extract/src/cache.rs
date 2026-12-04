//! The extraction cache.
//!
//! A result is keyed by blake3 of the file's content hash (blake3) and the
//! extraction's key, which covers the kind's id and schema version, its
//! arguments and its prefilter (see [`crate::registry::Compiled::key`]). A
//! result depends on nothing else, so an entry never goes stale: a changed
//! file has a new content hash, a changed extractor a new key.
//!
//! To spare reading and hashing a file whose content is known, the cache
//! also maps each path to its content hash with the file's size, modification
//! time and inode. A stat entry is recorded only for a file modified at
//! least [`RACY_WINDOW`] before it was read, so a write within the same
//! timestamp tick as an earlier read can never hide behind an unchanged
//! stat (git's "racily clean" rule).
//!
//! A [`Cache`] lives in memory and can be shared across runs, as a watch
//! session does. Its tables are split over many locks, so parallel
//! extraction rarely contends. One opened on a directory loads `extract.bin` from it and
//! [`Cache::save`] writes it back with bincode, atomically; the CLI keeps one
//! such directory per checkout under its cache directory. Saving drops
//! results no run used for [`EXPIRY_DAYS`] days and stat entries of files
//! that are gone. A file that is missing, unreadable or of another format is
//! ignored and replaced on the next save.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hash, RandomState};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::value::Value;

/// How long after a file's modification its stat entry may be trusted.
pub const RACY_WINDOW: Duration = Duration::from_secs(2);

/// Saving drops results unused for this many days.
pub const EXPIRY_DAYS: u32 = 30;

/// The file a cache directory holds.
pub const FILE_NAME: &str = "extract.bin";

/// The on-disk format; a file of another format is ignored.
const FORMAT: u32 = 1;

/// The outcome of one extraction of one content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Value(Arc<Value>),
    /// The prefilter left the file out.
    Skipped,
    /// The extractor failed on this content.
    Error(String),
}

/// What identifies a file's content without reading it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stat {
    pub len: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    pub ino: u64,
}

impl Stat {
    /// The stat of `meta`, and whether the file was modified long enough ago
    /// for the stat to identify its content.
    pub fn of(meta: &std::fs::Metadata) -> (Stat, bool) {
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        let (secs, nanos) = match mtime.duration_since(UNIX_EPOCH) {
            Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => (
                -(e.duration().as_secs() as i64),
                e.duration().subsec_nanos(),
            ),
        };
        #[cfg(unix)]
        let ino = std::os::unix::fs::MetadataExt::ino(meta);
        #[cfg(not(unix))]
        let ino = 0;
        let settled = SystemTime::now()
            .duration_since(mtime)
            .is_ok_and(|age| age >= RACY_WINDOW);
        (
            Stat {
                len: meta.len(),
                mtime_secs: secs,
                mtime_nanos: nanos,
                ino,
            },
            settled,
        )
    }
}

struct Slot {
    outcome: Outcome,
    /// The day, since the Unix epoch, a run last used the result.
    used: AtomicU32,
}

#[derive(Serialize, Deserialize)]
enum DiskOutcome {
    Value(Value),
    Skipped,
    Error(String),
}

#[derive(Serialize, Deserialize)]
struct DiskCache {
    format: u32,
    stats: Vec<(PathBuf, Stat, [u8; 32])>,
    results: Vec<([u8; 32], DiskOutcome, u32)>,
}

/// How many locks each table is split over, so threads extracting different
/// files rarely wait for one another.
const SHARDS: usize = 64;

/// A map split over [`SHARDS`] locks by the key's hash.
struct Sharded<K, V> {
    hasher: RandomState,
    shards: Vec<RwLock<HashMap<K, V>>>,
}

impl<K: Hash + Eq, V> Default for Sharded<K, V> {
    fn default() -> Self {
        Sharded {
            hasher: RandomState::new(),
            shards: (0..SHARDS).map(|_| RwLock::default()).collect(),
        }
    }
}

impl<K: Hash + Eq, V> Sharded<K, V> {
    fn shard<Q: Hash + ?Sized>(&self, key: &Q) -> &RwLock<HashMap<K, V>> {
        &self.shards[self.hasher.hash_one(key) as usize % SHARDS]
    }

    fn len(&self) -> usize {
        self.shards.iter().map(|s| s.read().unwrap().len()).sum()
    }
}

/// Counts of what the cache saw, for reporting and tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Results found.
    pub hits: usize,
    /// Results computed.
    pub misses: usize,
    /// Files whose content hash came from a stat entry.
    pub stat_hits: usize,
}

/// Extraction results by content and extraction, and content hashes by
/// path. Shared between threads.
#[derive(Default)]
pub struct Cache {
    dir: Option<PathBuf>,
    results: Sharded<[u8; 32], Slot>,
    stats: Sharded<PathBuf, (Stat, [u8; 32])>,
    dirty: AtomicBool,
    hits: AtomicUsize,
    misses: AtomicUsize,
    stat_hits: AtomicUsize,
}

impl std::fmt::Debug for Cache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cache")
            .field("dir", &self.dir)
            .field("results", &self.len())
            .finish()
    }
}

fn today() -> u32 {
    (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        / 86_400) as u32
}

impl Cache {
    /// An empty cache that lives in memory only.
    pub fn in_memory() -> Cache {
        Cache::default()
    }

    /// The cache saved in `dir`, or an empty one that [`Cache::save`] will
    /// write there.
    pub fn open(dir: &Path) -> Cache {
        let cache = Cache {
            dir: Some(dir.to_path_buf()),
            ..Cache::default()
        };
        let Ok(bytes) = std::fs::read(dir.join(FILE_NAME)) else {
            return cache;
        };
        let Ok(disk) = bincode::deserialize::<DiskCache>(&bytes) else {
            return cache;
        };
        if disk.format != FORMAT {
            return cache;
        }
        for (key, outcome, used) in disk.results {
            let outcome = match outcome {
                DiskOutcome::Value(v) => Outcome::Value(Arc::new(v)),
                DiskOutcome::Skipped => Outcome::Skipped,
                DiskOutcome::Error(e) => Outcome::Error(e),
            };
            let slot = Slot {
                outcome,
                used: AtomicU32::new(used),
            };
            cache.results.shard(&key).write().unwrap().insert(key, slot);
        }
        for (path, stat, hash) in disk.stats {
            cache
                .stats
                .shard(&path)
                .write()
                .unwrap()
                .insert(path, (stat, hash));
        }
        cache
    }

    /// The directory the cache saves to, if any.
    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    /// The content hash a stat entry records for `path` with `stat`.
    pub fn content_hash(&self, path: &Path, stat: &Stat) -> Option<[u8; 32]> {
        let stats = self.stats.shard(path).read().unwrap();
        let (s, hash) = stats.get(path)?;
        let hit = (s == stat).then_some(*hash);
        if hit.is_some() {
            self.stat_hits.fetch_add(1, Ordering::Relaxed);
        }
        hit
    }

    /// Records that `path`, with `stat`, has content hash `hash`.
    pub fn record_stat(&self, path: &Path, stat: Stat, hash: [u8; 32]) {
        let shard = self.stats.shard(path);
        if shard.read().unwrap().get(path) == Some(&(stat, hash)) {
            return;
        }
        shard
            .write()
            .unwrap()
            .insert(path.to_path_buf(), (stat, hash));
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Forgets the stat entry of `path`.
    pub fn forget_stat(&self, path: &Path) {
        let shard = self.stats.shard(path);
        if !shard.read().unwrap().contains_key(path) {
            return;
        }
        if shard.write().unwrap().remove(path).is_some() {
            self.dirty.store(true, Ordering::Relaxed);
        }
    }

    /// The result cached under `key`, marked as used today.
    pub fn get(&self, key: &[u8; 32]) -> Option<Outcome> {
        let results = self.results.shard(key).read().unwrap();
        let slot = results.get(key)?;
        let day = today();
        if slot.used.swap(day, Ordering::Relaxed) != day {
            self.dirty.store(true, Ordering::Relaxed);
        }
        self.hits.fetch_add(1, Ordering::Relaxed);
        Some(slot.outcome.clone())
    }

    /// Caches `outcome` under `key`.
    pub fn insert(&self, key: [u8; 32], outcome: Outcome) {
        self.misses.fetch_add(1, Ordering::Relaxed);
        let slot = Slot {
            outcome,
            used: AtomicU32::new(today()),
        };
        self.results.shard(&key).write().unwrap().insert(key, slot);
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// The counts since the cache was made or the counts last taken.
    pub fn take_counts(&self) -> Counts {
        Counts {
            hits: self.hits.swap(0, Ordering::Relaxed),
            misses: self.misses.swap(0, Ordering::Relaxed),
            stat_hits: self.stat_hits.swap(0, Ordering::Relaxed),
        }
    }

    /// How many results the cache holds.
    pub fn len(&self) -> usize {
        self.results.len()
    }

    /// Whether the cache holds no results.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Writes the cache to its directory, when it has one and changed since
    /// it was opened or last saved.
    pub fn save(&self) -> std::io::Result<()> {
        let Some(dir) = &self.dir else { return Ok(()) };
        if !self.dirty.swap(false, Ordering::Relaxed) {
            return Ok(());
        }
        let oldest = today().saturating_sub(EXPIRY_DAYS);
        let mut disk = DiskCache {
            format: FORMAT,
            stats: Vec::new(),
            results: Vec::new(),
        };
        for shard in &self.stats.shards {
            let stats = shard.read().unwrap();
            disk.stats.extend(
                stats
                    .iter()
                    .filter(|(p, _)| p.exists())
                    .map(|(p, (s, h))| (p.clone(), *s, *h)),
            );
        }
        for shard in &self.results.shards {
            let results = shard.read().unwrap();
            disk.results.extend(
                results
                    .iter()
                    .filter(|(_, slot)| slot.used.load(Ordering::Relaxed) >= oldest)
                    .map(|(k, slot)| {
                        let outcome = match &slot.outcome {
                            Outcome::Value(v) => DiskOutcome::Value((**v).clone()),
                            Outcome::Skipped => DiskOutcome::Skipped,
                            Outcome::Error(e) => DiskOutcome::Error(e.clone()),
                        };
                        (*k, outcome, slot.used.load(Ordering::Relaxed))
                    }),
            );
        }
        let bytes = bincode::serialize(&disk).map_err(std::io::Error::other)?;
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join(format!("{FILE_NAME}.{}.tmp", std::process::id()));
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, dir.join(FILE_NAME))
    }
}

/// The key of the result of the extraction keyed `extraction` on content
/// hashed `content`.
pub fn result_key(content: &[u8; 32], extraction: &[u8; 32]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(content);
    h.update(extraction);
    *h.finalize().as_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let c = Cache::open(dir.path());
        assert!(c.is_empty());
        let stat = Stat {
            len: 1,
            mtime_secs: 2,
            mtime_nanos: 3,
            ino: 4,
        };
        c.insert([1; 32], Outcome::Value(Arc::new(Value::Int(7))));
        c.insert([2; 32], Outcome::Skipped);
        std::fs::write(dir.path().join("kept"), "").unwrap();
        c.record_stat(&dir.path().join("kept"), stat, [9; 32]);
        c.record_stat(&dir.path().join("gone"), stat, [8; 32]);
        c.save().unwrap();
        let again = Cache::open(dir.path());
        assert_eq!(
            again.get(&[1; 32]),
            Some(Outcome::Value(Arc::new(Value::Int(7))))
        );
        assert_eq!(again.get(&[2; 32]), Some(Outcome::Skipped));
        assert_eq!(
            again.content_hash(&dir.path().join("kept"), &stat),
            Some([9; 32])
        );
        assert_eq!(again.content_hash(&dir.path().join("gone"), &stat), None);
        assert_eq!(
            again.take_counts(),
            Counts {
                hits: 2,
                misses: 0,
                stat_hits: 1
            }
        );
    }

    #[test]
    fn a_corrupt_file_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE_NAME), b"not bincode").unwrap();
        let c = Cache::open(dir.path());
        assert!(c.is_empty());
        c.insert([1; 32], Outcome::Skipped);
        c.save().unwrap();
        assert_eq!(Cache::open(dir.path()).len(), 1);
    }

    #[test]
    fn a_changed_stat_misses() {
        let c = Cache::in_memory();
        let stat = Stat {
            len: 1,
            mtime_secs: 2,
            mtime_nanos: 3,
            ino: 4,
        };
        c.record_stat(Path::new("/a"), stat, [1; 32]);
        assert_eq!(
            c.content_hash(Path::new("/a"), &Stat { len: 2, ..stat }),
            None
        );
        c.forget_stat(Path::new("/a"));
        assert_eq!(c.content_hash(Path::new("/a"), &stat), None);
    }
}
