//! Writes a format 2 archive.
//!
//! 1. Walk the warming paths, grouping a regular file's hard links by inode.
//! 2. Hash (BLAKE3) the files of [`DEDUP_MIN_SIZE`] bytes or more whose size
//!    another such file shares, and keep the first file of each content as
//!    the source of the others. A file that cannot be hashed is skipped.
//! 3. Spread the remaining files and symlinks over [`SLICE_COUNT`] slices,
//!    largest first onto the slice with the fewest bytes, then write and
//!    upload the slices concurrently.
//! 4. Upload the manifest, which lists only duplicates whose source made it
//!    into a slice.
//!
//! [`archive`] writes the archive only; [`generation::archive_generation`]
//! also publishes it and retires the generation it replaces.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;

use crate::layout::{MANIFEST, WarmingLayout, archive_prefix, parse_version};
use crate::manifest::{self, ArchivePath, Duplicate, Manifest, Totals};
use crate::restore::blocking;
use crate::store::Store;
use crate::timing::{Clock, Phase};
use crate::{Error, Result};

pub mod generation;
pub mod large_files;
pub mod metrics;
mod slice;
mod walk;

use walk::Inventory;

/// Fixed so that every archiving machine splits the same tree the same way.
pub const SLICE_COUNT: usize = 32;
/// Smaller files are stored as they are, however often they repeat.
pub const DEDUP_MIN_SIZE: u64 = 64 << 10;
/// Higher levels compress little more at many times the CPU.
pub const ZSTD_LEVEL: i32 = 10;

#[derive(Clone, Debug)]
pub struct ArchiveOptions {
    /// Recorded in the manifest; a restore on another image rejects it.
    pub image_id: Option<String>,
    /// Files hashed and slices written at once.
    pub concurrency: usize,
    pub zstd_level: i32,
}

impl Default for ArchiveOptions {
    fn default() -> Self {
        Self {
            image_id: None,
            concurrency: std::thread::available_parallelism().map_or(2, |n| n.get()),
            zstd_level: ZSTD_LEVEL,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ArchiveReport {
    pub version: String,
    pub walk: Phase,
    /// `bytes` is the bytes hashed.
    pub hash: Phase,
    /// `bytes` is the compressed bytes uploaded.
    pub slices: Phase,
    pub total: Phase,
    pub uncompressed_bytes: u64,
    pub totals: Totals,
}

#[derive(Clone, Copy)]
pub(crate) enum Unit {
    File(usize),
    Symlink(usize),
}

/// Archives `layout`'s warming paths as `version` (unix seconds) in `store`.
pub async fn archive<S: Store>(
    store: &Arc<S>,
    layout: &WarmingLayout,
    version: &str,
    options: &ArchiveOptions,
) -> Result<ArchiveReport> {
    if parse_version(version.as_bytes()).as_deref() != Some(version) {
        return Err(Error::Invalid(format!(
            "archive version {version:?} is not unix seconds"
        )));
    }
    let total = Clock::start();
    let workers = options.concurrency.max(1);
    let root = layout.root().to_path_buf();

    let phase = Clock::start();
    let mut paths: Vec<PathBuf> = Vec::new();
    for path in layout.warming_paths() {
        if !paths.iter().any(|p| p == path) {
            paths.push(path.to_path_buf());
        }
    }
    let walk_root = root.clone();
    let inventory = Arc::new(blocking(move || Ok(walk::walk(&walk_root, &paths))).await?);
    let walk_phase = phase.stop(0);

    let phase = Clock::start();
    let plan_root = root.clone();
    let plan_inventory = Arc::clone(&inventory);
    let plan = blocking(move || Ok(plan(&plan_root, &plan_inventory, workers))).await?;
    let hash_phase = phase.stop(plan.hashed_bytes);

    let phase = Clock::start();
    let prefix = archive_prefix(version);
    let slices = assign(&inventory, &plan.units, SLICE_COUNT);
    let cancel = Arc::new(AtomicBool::new(false));
    let permits = Arc::new(Semaphore::new(workers));
    let mut tasks = JoinSet::new();
    for (index, units) in slices.into_iter().enumerate() {
        let store = Arc::clone(store);
        let inventory = Arc::clone(&inventory);
        let root = root.clone();
        let cancel = Arc::clone(&cancel);
        let permits = Arc::clone(&permits);
        let name = format!("{index:02}.tar.zst");
        let key = format!("{prefix}{name}");
        let level = options.zstd_level;
        tasks.spawn(async move {
            let _permit = permits
                .acquire_owned()
                .await
                .expect("the semaphore is never closed");
            if cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let output =
                upload_slice(store.as_ref(), &key, inventory, units, root, level, cancel).await?;
            Ok((index, name, output))
        });
    }
    let mut outputs = Vec::with_capacity(SLICE_COUNT);
    let mut failure = None;
    while let Some(joined) = tasks.join_next().await {
        match joined.unwrap_or_else(|e| Err(Error::Invalid(format!("slice task: {e}")))) {
            Ok(output) => outputs.push(output),
            Err(e) => {
                cancel.store(true, Ordering::Relaxed);
                failure = Some(Error::prefer(failure, e));
            }
        }
    }
    if let Some(e) = failure {
        return Err(e);
    }
    outputs.sort_by_key(|(index, _, _)| *index);
    let compressed: u64 = outputs.iter().map(|(_, _, o)| o.compressed_size).sum();
    let slices_phase = phase.stop(compressed);

    let manifest = build_manifest(&inventory, &plan, outputs, options.image_id.clone());
    store
        .put(&format!("{prefix}{MANIFEST}"), manifest.encode()?.into())
        .await?;

    Ok(ArchiveReport {
        version: version.to_string(),
        walk: walk_phase,
        hash: hash_phase,
        slices: slices_phase,
        total: total.stop(compressed),
        uncompressed_bytes: manifest.slices.iter().map(|s| s.uncompressed_size).sum(),
        totals: manifest.totals,
    })
}

struct Plan {
    units: Vec<Unit>,
    /// `(source inode, duplicate inode)`.
    duplicates: Vec<(usize, usize)>,
    unhashable: u64,
    hashed_bytes: u64,
}

fn plan(root: &Path, inventory: &Inventory, workers: usize) -> Plan {
    let mut by_size: HashMap<u64, Vec<usize>> = HashMap::new();
    for (index, inode) in inventory.inodes.iter().enumerate() {
        if inode.size >= DEDUP_MIN_SIZE {
            by_size.entry(inode.size).or_default().push(index);
        }
    }
    let mut candidates: Vec<usize> = by_size
        .into_values()
        .filter(|group| group.len() > 1)
        .flatten()
        .collect();
    candidates.sort_unstable();
    let digests = hash_all(root, inventory, &candidates, workers);

    let mut unhashable = HashSet::new();
    let mut by_content: HashMap<(u64, [u8; 32]), Vec<usize>> = HashMap::new();
    for (&index, digest) in candidates.iter().zip(&digests) {
        match digest {
            Some(digest) => by_content
                .entry((inventory.inodes[index].size, *digest))
                .or_default()
                .push(index),
            None => {
                unhashable.insert(index);
            }
        }
    }
    let mut duplicates: Vec<(usize, usize)> = by_content
        .into_values()
        .flat_map(|group| {
            let source = group[0];
            group.into_iter().skip(1).map(move |dup| (source, dup))
        })
        .collect();
    duplicates.sort_unstable_by_key(|&(_, dup)| dup);
    let is_duplicate: HashSet<usize> = duplicates.iter().map(|&(_, dup)| dup).collect();

    let units = (0..inventory.inodes.len())
        .filter(|i| !is_duplicate.contains(i) && !unhashable.contains(i))
        .map(Unit::File)
        .chain((0..inventory.symlinks.len()).map(Unit::Symlink))
        .collect();
    Plan {
        units,
        duplicates,
        unhashable: unhashable.len() as u64,
        hashed_bytes: candidates.iter().map(|&i| inventory.inodes[i].size).sum(),
    }
}

/// BLAKE3 of each candidate's content, `None` when it cannot be read.
fn hash_all(
    root: &Path,
    inventory: &Inventory,
    candidates: &[usize],
    workers: usize,
) -> Vec<Option<[u8; 32]>> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut digests = vec![None; candidates.len()];
    let results: Vec<Vec<(usize, Option<[u8; 32]>)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers.min(candidates.len()))
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let slot = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&index) = candidates.get(slot) else {
                            return done;
                        };
                        let path = root.join(&inventory.inodes[index].paths[0]);
                        done.push((slot, hash_file(&path).ok()));
                    }
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("hashing thread panicked"))
            .collect()
    });
    for (slot, digest) in results.into_iter().flatten() {
        digests[slot] = digest;
    }
    digests
}

fn hash_file(path: &Path) -> io::Result<[u8; 32]> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(File::open(path)?)?;
    Ok(*hasher.finalize().as_bytes())
}

/// Greedy largest-first balancing by tar bytes; each slice then lists its
/// units by path, which keeps related files together for compression.
fn assign(inventory: &Inventory, units: &[Unit], count: usize) -> Vec<Vec<Unit>> {
    let weight = |unit: &Unit| match *unit {
        Unit::File(i) => {
            let inode = &inventory.inodes[i];
            inode.size.div_ceil(512) * 512 + 512 * inode.paths.len() as u64
        }
        Unit::Symlink(_) => 512,
    };
    let path = |unit: &Unit| match *unit {
        Unit::File(i) => &inventory.inodes[i].paths[0],
        Unit::Symlink(i) => &inventory.symlinks[i].path,
    };
    let mut order: Vec<&Unit> = units.iter().collect();
    order.sort_by(|a, b| weight(b).cmp(&weight(a)).then_with(|| path(a).cmp(path(b))));
    let mut slices = vec![Vec::new(); count];
    let mut loads: BinaryHeap<Reverse<(u64, usize)>> =
        (0..count).map(|i| Reverse((0, i))).collect();
    for unit in order {
        let Reverse((load, slice)) = loads.pop().expect("count is positive");
        slices[slice].push(*unit);
        loads.push(Reverse((load + weight(unit), slice)));
    }
    for slice in &mut slices {
        slice.sort_by(|a, b| path(a).cmp(path(b)));
    }
    slices
}

async fn upload_slice<S: Store>(
    store: &S,
    key: &str,
    inventory: Arc<Inventory>,
    units: Vec<Unit>,
    root: PathBuf,
    level: i32,
    cancel: Arc<AtomicBool>,
) -> Result<slice::SliceOutput> {
    let (tx, rx) = mpsc::channel(4);
    let failed = tx.clone();
    let producer = tokio::task::spawn_blocking(move || {
        let result = slice::write_slice(&root, &inventory, &units, level, tx, &cancel);
        if let Err(e) = &result {
            // Makes the upload abandon the object rather than complete it.
            let _ = failed.blocking_send(Err(io::Error::other(e.to_string())));
        }
        result
    });
    let uploaded = store.put_stream(key, rx).await;
    let produced = producer
        .await
        .map_err(|e| Error::Invalid(format!("{key}: slice writer: {e}")))?;
    // A failed upload stops the writer with a broken pipe, so the upload's
    // error is the one that says why.
    match (produced, uploaded) {
        (Err(Error::Cancelled), _) => Err(Error::Cancelled),
        (_, Err(e)) | (Err(e), Ok(())) => Err(e),
        (Ok(output), Ok(())) => Ok(output),
    }
}

fn build_manifest(
    inventory: &Inventory,
    plan: &Plan,
    outputs: Vec<(usize, String, slice::SliceOutput)>,
    image_id: Option<String>,
) -> Manifest {
    let dropped: HashSet<usize> = outputs
        .iter()
        .flat_map(|(_, _, o)| o.dropped.iter().copied())
        .collect();
    let path = |p: &PathBuf| ArchivePath(p.clone());
    let mut totals = Totals {
        symlinks: inventory.symlinks.len() as u64,
        directories: inventory.directories.len() as u64,
        skipped_unreadable: inventory.skipped_unreadable + plan.unhashable + dropped.len() as u64,
        skipped_special: inventory.skipped_special,
        changed_while_reading: outputs.iter().map(|(_, _, o)| o.changed).sum(),
        ..Totals::default()
    };
    for unit in &plan.units {
        if let Unit::File(i) = *unit
            && !dropped.contains(&i)
        {
            let inode = &inventory.inodes[i];
            totals.files += 1;
            totals.stored_bytes += inode.size;
            totals.hard_links += inode.paths.len() as u64 - 1;
        }
    }
    let mut duplicates = Vec::new();
    for &(source, dup) in &plan.duplicates {
        if dropped.contains(&source) {
            totals.skipped_unreadable += 1;
            continue;
        }
        let inode = &inventory.inodes[dup];
        totals.duplicate_files += 1;
        totals.duplicate_bytes += inode.size;
        totals.hard_links += inode.paths.len() as u64 - 1;
        duplicates.push(Duplicate {
            source: path(&inventory.inodes[source].paths[0]),
            path: path(&inode.paths[0]),
            links: inode.paths[1..].iter().map(path).collect(),
            size: inode.size,
            mode: inode.mode,
            mtime: inode.mtime,
        });
    }
    Manifest {
        format: manifest::FORMAT,
        image_id,
        paths: inventory.paths.iter().map(path).collect(),
        directories: inventory.directories.clone(),
        duplicates,
        slices: outputs
            .into_iter()
            .map(|(_, name, o)| manifest::Slice {
                name,
                sha256: o.sha256,
                compressed_size: o.compressed_size,
                uncompressed_size: o.uncompressed_size,
                entries: o.entries,
            })
            .collect(),
        totals,
    }
}
