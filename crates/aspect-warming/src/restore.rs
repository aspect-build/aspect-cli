//! Restores one archive version of either format onto the warming paths.
//!
//! Every check that can reject an archive (image id, slice completeness,
//! readable metadata) runs before the warming paths are cleared, so a
//! rejected archive leaves the disk as it was; only an archive found to hold
//! nothing under them is rejected after. After clearing, any failure
//! returns an error and leaves a partial restore for the caller to clear.
//!
//! Slices are downloaded and extracted concurrently: each download streams
//! into a blocking thread that decompresses, extracts and hashes the
//! compressed bytes. The first failure cancels the others, and the restore
//! returns only once every task has stopped, so nothing writes to the
//! warming paths afterwards.

use std::cmp::Reverse;
use std::collections::HashSet;
use std::fs::{self, File, Permissions};
use std::io::{self, Read};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bytes::{Buf, Bytes};
use futures_util::StreamExt;
use serde::Serialize;
use sha2::Digest;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;

use crate::extract::{Deferred, DeferredDir, ExtractStats, Extractor, file_mode};
use crate::fsutil::{self, CloneMode, CopyMethod};
use crate::layout::{MANIFEST, WarmingLayout, archive_prefix, relative};
use crate::manifest::{Duplicate, MAX_MANIFEST_BYTES, Manifest};
use crate::store::{MAX_SMALL_OBJECT, Store};
use crate::timing::{Clock, Phase};
use crate::{Error, Result};

/// Downloaded chunks waiting for a slice's extraction thread.
const CHANNEL_DEPTH: usize = 32;

/// Changes the owner of a path without following a final symlink.
pub trait Chown: Send + Sync {
    fn lchown(&self, path: &Path, uid: u32, gid: u32) -> io::Result<()>;
}

pub struct SystemChown;

impl Chown for SystemChown {
    fn lchown(&self, path: &Path, uid: u32, gid: u32) -> io::Result<()> {
        std::os::unix::fs::lchown(path, Some(uid), Some(gid))
    }
}

/// The owner given to every restored entry under `roots` (paths relative to
/// the layout root, the roots themselves included). Other entries keep the
/// restoring user's ownership.
#[derive(Clone)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
    pub roots: Vec<PathBuf>,
    pub chown: Arc<dyn Chown>,
}

impl Owner {
    /// The runner user's ownership of the standard warming paths.
    pub fn of_standard_paths(layout: &WarmingLayout, uid: u32, gid: u32) -> Self {
        Self {
            uid,
            gid,
            roots: layout.standard_paths().to_vec(),
            chown: Arc::new(SystemChown),
        }
    }

    pub(crate) fn covers(&self, rel: &Path) -> bool {
        self.roots.iter().any(|root| rel.starts_with(root))
    }

    pub(crate) fn apply(&self, rel: &Path, abs: &Path) -> io::Result<()> {
        if self.covers(rel) {
            self.chown.lchown(abs, self.uid, self.gid)
        } else {
            Ok(())
        }
    }
}

impl std::fmt::Debug for Owner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Owner")
            .field("uid", &self.uid)
            .field("gid", &self.gid)
            .field("roots", &self.roots)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct RestoreOptions {
    /// The image this runner booted from; `None` skips the image check.
    pub runner_image_id: Option<String>,
    pub owner: Option<Owner>,
    /// Slices downloaded and duplicates created at once.
    pub concurrency: usize,
    pub clone_mode: CloneMode,
}

impl Default for RestoreOptions {
    fn default() -> Self {
        Self {
            runner_image_id: None,
            owner: None,
            concurrency: default_concurrency(),
            clone_mode: CloneMode::default(),
        }
    }
}

/// Twice the CPUs, within 4 to 32: a slice task alternates between waiting
/// on the network and on the disk, so one per CPU leaves both idle.
pub fn default_concurrency() -> usize {
    let cpus = std::thread::available_parallelism().map_or(2, |n| n.get());
    (2 * cpus).clamp(4, 32)
}

/// What a restore did and how long each phase took.
#[derive(Clone, Debug, Default, Serialize)]
pub struct RestoreReport {
    pub format: u32,
    pub version: String,
    pub concurrency: usize,
    /// Fetching the manifest or format 1 metadata and checking the archive.
    pub prepare: Phase,
    /// Clearing the warming paths.
    pub clear: Phase,
    /// Creating directories; `bytes` is format 1's downloaded `dirs.tgz`.
    pub directories: Phase,
    /// Downloading and extracting slices; `bytes` is the bytes downloaded.
    pub slices: Phase,
    /// Recreating duplicates; `bytes` is their size.
    pub duplicates: Phase,
    /// Setting directory modes and mtimes.
    pub finalize: Phase,
    /// The whole restore; `bytes` is the file content written.
    pub total: Phase,
    pub counts: RestoreCounts,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct RestoreCounts {
    /// Slices downloaded and extracted.
    pub slices: u64,
    pub files: u64,
    pub symlinks: u64,
    pub hard_links: u64,
    pub directories: u64,
    pub duplicates: u64,
    pub reflinked: u64,
    pub copied: u64,
    /// Entries not restored: FIFOs and device nodes in a format 1 archive, and
    /// entries outside this runner's warming paths, such as paths a warming
    /// set no longer names.
    pub skipped: u64,
}

/// Restores `version` from `store` onto `layout`, reading either format.
pub async fn restore_version<S: Store>(
    store: &Arc<S>,
    layout: &WarmingLayout,
    version: &str,
    options: &RestoreOptions,
) -> Result<RestoreReport> {
    let total = Clock::start();
    let concurrency = options.concurrency.max(1);
    let mut report = RestoreReport {
        version: version.to_string(),
        concurrency,
        ..Default::default()
    };
    let ctx = Arc::new(Context {
        root: layout.root().to_path_buf(),
        scope: layout
            .standard_paths()
            .iter()
            .chain(layout.additional_paths())
            .cloned()
            .collect(),
        standard: layout.standard_paths().to_vec(),
        owner: options.owner.clone(),
        cancel: AtomicBool::new(false),
    });

    let prepare = Clock::start();
    let prefix = archive_prefix(version);
    let plan = match store
        .get_at_most(&format!("{prefix}{MANIFEST}"), MAX_MANIFEST_BYTES)
        .await?
    {
        Some(bytes) => {
            let manifest = Manifest::decode(&bytes)?;
            check_v2(store.as_ref(), &prefix, &manifest, options).await?;
            Plan::V2(manifest)
        }
        None => Plan::V1(plan_v1(store.as_ref(), &prefix, options).await?),
    };
    report.prepare = prepare.stop(0);

    let clear = Clock::start();
    let to_clear = layout.clone();
    blocking(move || clear_warming_paths(&to_clear)).await?;
    report.clear = clear.stop(0);

    let mut stats = ExtractStats::default();
    let mut dirs: Deferred;
    match plan {
        Plan::V2(manifest) => {
            report.format = 2;
            let phase = Clock::start();
            let ctx2 = Arc::clone(&ctx);
            let created = manifest.directories.clone();
            let (created, outside) = blocking(move || {
                let extractor = ctx2.extractor();
                let mut dirs = Vec::new();
                let mut outside = 0;
                for dir in created {
                    let rel = relative(dir.path.as_path())?;
                    if !extractor.in_scope(&rel) {
                        if !extractor.is_ancestor(&rel) {
                            outside += 1;
                        }
                        continue;
                    }
                    let abs = ctx2.root.join(&rel);
                    fsutil::ensure_dir(&abs).map_err(Error::fs("mkdir", &abs))?;
                    extractor.chown(&rel, &abs)?;
                    dirs.push(DeferredDir {
                        path: rel,
                        mode: dir.mode,
                        mtime: dir.mtime,
                    });
                }
                Ok((dirs, outside))
            })
            .await?;
            stats.directories = created.len() as u64;
            stats.skipped += outside;
            dirs = Deferred {
                dirs: created,
                links: Vec::new(),
            };
            report.directories = phase.stop(0);

            let phase = Clock::start();
            report.counts.slices = manifest.slices.len() as u64;
            let jobs = manifest
                .slices
                .iter()
                .map(|slice| Job {
                    key: format!("{prefix}{}", slice.name),
                    codec: Codec::Zstd,
                    expected: Expected::Sha256(slice.sha256.clone()),
                    size: Some(slice.compressed_size),
                })
                .collect();
            let outcome = run_jobs(store, &ctx, jobs, concurrency).await?;
            stats.add(&outcome.stats);
            dirs.extend(outcome.dirs);
            report.slices = phase.stop(outcome.downloaded);

            let phase = Clock::start();
            let ctx2 = Arc::clone(&ctx);
            let mode = options.clone_mode;
            let (duplicates, outside) = duplicates_in_scope(&ctx, manifest.duplicates)?;
            stats.skipped += outside;
            let dup =
                blocking(move || create_duplicates(&ctx2, &duplicates, concurrency, mode)).await?;
            report.counts.duplicates = dup.files;
            report.counts.reflinked = dup.reflinked;
            report.counts.copied = dup.copied;
            stats.hard_links += dup.links;
            stats.bytes += dup.bytes;
            report.duplicates = phase.stop(dup.bytes);
        }
        Plan::V1(v1) => {
            report.format = 1;
            let phase = Clock::start();
            let outcome = run_jobs(store, &ctx, vec![v1.dirs], 1).await?;
            stats.add(&outcome.stats);
            dirs = outcome.dirs;
            report.directories = phase.stop(outcome.downloaded);

            let phase = Clock::start();
            report.counts.slices = v1.slices.len() as u64;
            let outcome = run_jobs(store, &ctx, v1.slices, concurrency).await?;
            stats.add(&outcome.stats);
            dirs.extend(outcome.dirs);
            report.slices = phase.stop(outcome.downloaded);
        }
    }

    // A tar can list a directory more than once; the last entry wins.
    dirs.dirs.reverse();
    let mut seen = HashSet::new();
    dirs.dirs.retain(|dir| seen.insert(dir.path.clone()));
    dirs.dirs
        .sort_by_key(|dir| Reverse(dir.path.components().count()));
    stats.directories = dirs.dirs.len() as u64;

    let phase = Clock::start();
    let ctx2 = Arc::clone(&ctx);
    blocking(move || finish_deferred(&ctx2, dirs)).await?;
    report.finalize = phase.stop(0);

    let restored = stats.files + stats.symlinks + stats.hard_links + stats.directories;
    if restored + report.counts.duplicates == 0 && stats.skipped > 0 {
        return Err(Error::Rejected(format!(
            "none of the archive's {} entries is under this runner's warming paths",
            stats.skipped
        )));
    }

    report.counts.files = stats.files;
    report.counts.symlinks = stats.symlinks;
    report.counts.hard_links = stats.hard_links;
    report.counts.directories = stats.directories;
    report.counts.skipped = stats.skipped;
    report.total = total.stop(stats.bytes);
    Ok(report)
}

/// Empties the standard warming paths and the additional paths that are
/// directories, and removes additional paths that are anything else, such as
/// a symlink, without following it. A restore starts from empty paths.
pub fn clear_warming_paths(layout: &WarmingLayout) -> Result<()> {
    // Clearing the outer of two nested paths clears the inner, and the inner's
    // ancestors may not be followed.
    let all: Vec<&Path> = layout.warming_paths().collect();
    let nested = |path: &Path| all.iter().any(|o| *o != path && path.starts_with(o));
    for path in layout.standard_paths() {
        if nested(path) {
            continue;
        }
        let abs = layout.root().join(path);
        // Emptying it would empty its target. The runner creates these as
        // directories and no restore writes a symlink in their place.
        if fs::symlink_metadata(&abs).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(Error::Invalid(format!(
                "standard warming path {} is a symlink",
                abs.display()
            )));
        }
        fsutil::clear_dir(&abs).map_err(Error::fs("clear", &abs))?;
    }
    // An additional path can be a mount point, which cannot be removed, so a
    // directory keeps itself and loses its contents.
    for path in layout.additional_paths() {
        if nested(path) {
            continue;
        }
        let abs = layout.root().join(path);
        let is_dir = fs::symlink_metadata(&abs).is_ok_and(|m| m.is_dir());
        if is_dir {
            fsutil::clear_dir(&abs).map_err(Error::fs("clear", &abs))?;
        } else {
            fsutil::remove_any(&abs).map_err(Error::fs("remove", &abs))?;
        }
    }
    Ok(())
}

/// Rejects an archive created on another image. Either id being unknown
/// skips the check, as archives written before image pinning have none.
pub fn check_image(archive_image: Option<&str>, runner_image: Option<&str>) -> Result<()> {
    fn known(id: Option<&str>) -> Option<&str> {
        id.map(str::trim).filter(|id| !id.is_empty())
    }
    match (known(archive_image), known(runner_image)) {
        (Some(archive), Some(runner)) if archive != runner => Err(Error::Rejected(format!(
            "archive was created on image '{archive}' but this runner is on image '{runner}'"
        ))),
        _ => Ok(()),
    }
}

/// archive.sh writes two slices per CPU.
const MAX_V1_SLICES: usize = 1024;

/// Rejects a format 1 archive that lists no slices, more than
/// [`MAX_V1_SLICES`], or fewer or more than its recorded `slice_count`. A
/// missing or unreadable count skips the count check, so a bad read cannot
/// take a fleet cold.
pub fn check_v1_slices(found: usize, recorded: Option<&str>) -> Result<()> {
    if found == 0 {
        return Err(Error::Rejected("no tar slices present".into()));
    }
    if found > MAX_V1_SLICES {
        return Err(Error::Rejected(format!(
            "{found} tar slices are more than archive.sh writes"
        )));
    }
    let recorded = recorded
        .map(str::trim)
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|n| n.parse::<usize>().ok());
    match recorded {
        Some(expected) if expected != found => Err(Error::Rejected(format!(
            "archive was built from {expected} tar slices but {found} are present"
        ))),
        _ => Ok(()),
    }
}

struct Context {
    root: PathBuf,
    /// The warming paths, relative to `root`.
    scope: Vec<PathBuf>,
    standard: Vec<PathBuf>,
    owner: Option<Owner>,
    cancel: AtomicBool,
}

impl Context {
    fn extractor(&self) -> Extractor<'_> {
        Extractor {
            root: &self.root,
            scope: &self.scope,
            standard: &self.standard,
            owner: self.owner.as_ref(),
            cancel: &self.cancel,
        }
    }
}

enum Plan {
    V2(Manifest),
    V1(V1Plan),
}

struct V1Plan {
    dirs: Job,
    slices: Vec<Job>,
}

async fn check_v2<S: Store>(
    store: &S,
    prefix: &str,
    manifest: &Manifest,
    options: &RestoreOptions,
) -> Result<()> {
    check_image(
        manifest.image_id.as_deref(),
        options.runner_image_id.as_deref(),
    )?;
    let listing = store.list(prefix).await?;
    for slice in &manifest.slices {
        let key = format!("{prefix}{}", slice.name);
        match listing.iter().find(|object| object.key == key) {
            Some(object) if object.size == slice.compressed_size => {}
            Some(object) => {
                return Err(Error::Rejected(format!(
                    "{key} is {} bytes but the manifest records {}",
                    object.size, slice.compressed_size
                )));
            }
            None => return Err(Error::Rejected(format!("{key} is missing"))),
        }
    }
    Ok(())
}

async fn plan_v1<S: Store>(store: &S, prefix: &str, options: &RestoreOptions) -> Result<V1Plan> {
    // A failed read of either small object counts as absent: a transient read
    // failure must not block the restore.
    let text = |bytes: Option<Bytes>| bytes.map(|b| String::from_utf8_lossy(&b).into_owned());
    let image = text(
        store
            .get_at_most(&format!("{prefix}image_id"), MAX_SMALL_OBJECT)
            .await
            .ok()
            .flatten(),
    );
    check_image(image.as_deref(), options.runner_image_id.as_deref())?;

    let mut slices: Vec<String> = store
        .list(prefix)
        .await?
        .into_iter()
        .filter_map(|object| {
            let name = object.key.strip_prefix(prefix)?;
            (name.ends_with(".tar") && !name.contains('/')).then_some(object.key)
        })
        .collect();
    slices.sort();
    let recorded = text(
        store
            .get_at_most(&format!("{prefix}slice_count"), MAX_SMALL_OBJECT)
            .await
            .ok()
            .flatten(),
    );
    check_v1_slices(slices.len(), recorded.as_deref())?;

    let mut jobs = Vec::with_capacity(slices.len());
    for key in slices {
        let expected = Expected::Sha1(fetch_sha1(store, &key).await?);
        jobs.push(Job {
            key,
            codec: Codec::Tar,
            expected,
            size: None,
        });
    }
    let dirs_key = format!("{prefix}dirs.tgz");
    Ok(V1Plan {
        dirs: Job {
            expected: Expected::Sha1(fetch_sha1(store, &dirs_key).await?),
            key: dirs_key,
            codec: Codec::Gzip,
            size: None,
        },
        slices: jobs,
    })
}

/// Reads `<key>.sha1`, the output of `sha1sum -`: the digest, then the name.
async fn fetch_sha1<S: Store>(store: &S, key: &str) -> Result<String> {
    let sha_key = format!("{key}.sha1");
    let bytes = store
        .get_at_most(&sha_key, MAX_SMALL_OBJECT)
        .await?
        .ok_or_else(|| Error::NotFound {
            key: sha_key.clone(),
        })?;
    let text = String::from_utf8_lossy(&bytes);
    let digest = text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if digest.len() != 40 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Invalid(format!("{sha_key}: not a SHA-1 digest")));
    }
    Ok(digest)
}

#[derive(Clone, Copy)]
enum Codec {
    Tar,
    Zstd,
    Gzip,
}

enum Expected {
    Sha256(String),
    Sha1(String),
}

struct Job {
    key: String,
    codec: Codec,
    expected: Expected,
    /// The compressed size, when the archive records it.
    size: Option<u64>,
}

#[derive(Default)]
struct JobsOutcome {
    stats: ExtractStats,
    dirs: Deferred,
    downloaded: u64,
}

async fn run_jobs<S: Store>(
    store: &Arc<S>,
    ctx: &Arc<Context>,
    jobs: Vec<Job>,
    concurrency: usize,
) -> Result<JobsOutcome> {
    let permits = Arc::new(Semaphore::new(concurrency));
    let mut tasks = JoinSet::new();
    for job in jobs {
        let store = Arc::clone(store);
        let ctx = Arc::clone(ctx);
        let permits = Arc::clone(&permits);
        tasks.spawn(async move {
            let _permit = permits
                .acquire_owned()
                .await
                .expect("the semaphore is never closed");
            if ctx.cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            run_job(store.as_ref(), &ctx, job).await
        });
    }
    let mut outcome = JobsOutcome::default();
    let mut failure = None;
    while let Some(joined) = tasks.join_next().await {
        let result = joined.unwrap_or_else(|e| Err(Error::Invalid(format!("slice task: {e}"))));
        match result {
            Ok(done) => {
                outcome.stats.add(&done.stats);
                outcome.dirs.extend(done.dirs);
                outcome.downloaded += done.downloaded;
            }
            Err(e) => {
                ctx.cancel.store(true, Ordering::Relaxed);
                failure = Some(Error::prefer(failure, e));
            }
        }
    }
    match failure {
        Some(e) => Err(e),
        None => Ok(outcome),
    }
}

struct JobDone {
    stats: ExtractStats,
    dirs: Deferred,
    downloaded: u64,
}

async fn run_job<S: Store>(store: &S, ctx: &Arc<Context>, job: Job) -> Result<JobDone> {
    let mut stream = store.get_stream(&job.key).await?;
    let (tx, rx) = mpsc::channel(CHANNEL_DEPTH);
    let extract_ctx = Arc::clone(ctx);
    let codec = job.codec;
    let hasher = match job.expected {
        Expected::Sha256(_) => Hasher::Sha256(sha2::Sha256::new()),
        Expected::Sha1(_) => Hasher::Sha1(sha1::Sha1::new()),
    };
    let extraction =
        tokio::task::spawn_blocking(move || extract_stream(&extract_ctx, rx, codec, hasher));

    let mut download_error = None;
    while let Some(chunk) = stream.next().await {
        if ctx.cancel.load(Ordering::Relaxed) {
            download_error = Some(Error::Cancelled);
            break;
        }
        match chunk {
            // A closed channel means extraction stopped; its error says why.
            Ok(chunk) => {
                if tx.send(chunk).await.is_err() {
                    break;
                }
            }
            Err(e) => {
                download_error = Some(e);
                break;
            }
        }
    }
    drop(tx);
    let extracted = extraction
        .await
        .map_err(|e| Error::Invalid(format!("{}: extraction task: {e}", job.key)))?;
    if let Some(e) = download_error {
        return Err(e);
    }
    let extracted = extracted.map_err(|e| match e {
        Error::Invalid(message) => Error::Invalid(format!("{}: {message}", job.key)),
        other => other,
    })?;

    if let Some(size) = job.size
        && extracted.compressed_bytes != size
    {
        return Err(Error::Invalid(format!(
            "{}: downloaded {} bytes but the manifest records {size}",
            job.key, extracted.compressed_bytes
        )));
    }
    let (algorithm, expected) = match &job.expected {
        Expected::Sha256(digest) => ("sha256", digest),
        Expected::Sha1(digest) => ("sha1", digest),
    };
    if !extracted.digest.eq_ignore_ascii_case(expected) {
        return Err(Error::Digest {
            key: job.key,
            algorithm,
            expected: expected.clone(),
            actual: extracted.digest,
        });
    }
    Ok(JobDone {
        stats: extracted.stats,
        dirs: extracted.dirs,
        downloaded: extracted.compressed_bytes,
    })
}

struct Extracted {
    stats: ExtractStats,
    dirs: Deferred,
    digest: String,
    compressed_bytes: u64,
}

fn extract_stream(
    ctx: &Context,
    rx: mpsc::Receiver<Bytes>,
    codec: Codec,
    hasher: Hasher,
) -> Result<Extracted> {
    let mut reader = ChannelReader {
        rx,
        current: Bytes::new(),
        hasher,
        bytes: 0,
    };
    let mut stats = ExtractStats::default();
    let mut dirs = Deferred::default();
    let extractor = ctx.extractor();
    let trailing = |e: io::Error| Error::Invalid(format!("reading past the tar stream: {e}"));
    match codec {
        Codec::Tar => extractor.extract(&mut reader, &mut stats, &mut dirs)?,
        Codec::Zstd => {
            let mut decoder = zstd::stream::read::Decoder::new(&mut reader)
                .map_err(|e| Error::Invalid(format!("zstd: {e}")))?;
            extractor.extract(&mut decoder, &mut stats, &mut dirs)?;
            io::copy(&mut decoder, &mut io::sink()).map_err(trailing)?;
        }
        Codec::Gzip => {
            let mut decoder = flate2::read::MultiGzDecoder::new(&mut reader);
            extractor.extract(&mut decoder, &mut stats, &mut dirs)?;
            io::copy(&mut decoder, &mut io::sink()).map_err(trailing)?;
        }
    }
    // The digest covers the whole object, including tar padding after the
    // end-of-archive blocks.
    while let Some(chunk) = reader.rx.blocking_recv() {
        reader.consume(chunk);
    }
    Ok(Extracted {
        stats,
        dirs,
        digest: reader.hasher.finish_hex(),
        compressed_bytes: reader.bytes,
    })
}

enum Hasher {
    Sha256(sha2::Sha256),
    Sha1(sha1::Sha1),
}

impl Hasher {
    fn update(&mut self, data: &[u8]) {
        match self {
            Hasher::Sha256(h) => h.update(data),
            Hasher::Sha1(h) => h.update(data),
        }
    }

    fn finish_hex(self) -> String {
        match self {
            Hasher::Sha256(h) => hex(&h.finalize()),
            Hasher::Sha1(h) => hex(&h.finalize()),
        }
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Reads the chunks a download task sends, hashing each as it arrives.
struct ChannelReader {
    rx: mpsc::Receiver<Bytes>,
    current: Bytes,
    hasher: Hasher,
    bytes: u64,
}

impl ChannelReader {
    fn consume(&mut self, chunk: Bytes) {
        self.hasher.update(&chunk);
        self.bytes += chunk.len() as u64;
        self.current = chunk;
    }
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.current.is_empty() {
            match self.rx.blocking_recv() {
                Some(chunk) => self.consume(chunk),
                None => return Ok(0),
            }
        }
        let n = buf.len().min(self.current.len());
        buf[..n].copy_from_slice(&self.current[..n]);
        self.current.advance(n);
        Ok(n)
    }
}

#[derive(Default)]
struct DuplicateStats {
    files: u64,
    links: u64,
    bytes: u64,
    reflinked: u64,
    copied: u64,
}

/// The duplicates whose source and path are both in scope, without their
/// links that are not, and how many paths that leaves out. A source outside
/// the warming paths would copy a file from anywhere on the runner.
fn duplicates_in_scope(ctx: &Context, duplicates: Vec<Duplicate>) -> Result<(Vec<Duplicate>, u64)> {
    let extractor = ctx.extractor();
    let mut kept = Vec::with_capacity(duplicates.len());
    let mut outside = 0;
    for mut duplicate in duplicates {
        let source = relative(duplicate.source.as_path())?;
        let path = relative(duplicate.path.as_path())?;
        if !extractor.may_hold(&source) || !extractor.may_hold(&path) {
            outside += 1 + duplicate.links.len() as u64;
            continue;
        }
        let before = duplicate.links.len();
        let mut links = Vec::with_capacity(before);
        for link in duplicate.links {
            if extractor.may_hold(&relative(link.as_path())?) {
                links.push(link);
            }
        }
        outside += (before - links.len()) as u64;
        duplicate.links = links;
        kept.push(duplicate);
    }
    Ok((kept, outside))
}

/// Recreates duplicates from their sources with `workers` threads. Runs after
/// every slice is extracted, so every source exists.
fn create_duplicates(
    ctx: &Context,
    duplicates: &[Duplicate],
    workers: usize,
    mode: CloneMode,
) -> Result<DuplicateStats> {
    let next = AtomicUsize::new(0);
    let reflinked = AtomicU64::new(0);
    let copied = AtomicU64::new(0);
    let failure = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..workers.min(duplicates.len()) {
            scope.spawn(|| {
                while !ctx.cancel.load(Ordering::Relaxed) {
                    let Some(duplicate) = duplicates.get(next.fetch_add(1, Ordering::Relaxed))
                    else {
                        break;
                    };
                    match create_duplicate(ctx, duplicate, mode) {
                        Ok(CopyMethod::Reflink) => {
                            reflinked.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(CopyMethod::Copy) => {
                            copied.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            ctx.cancel.store(true, Ordering::Relaxed);
                            let mut failure = failure.lock().unwrap();
                            *failure = Some(Error::prefer(failure.take(), e));
                        }
                    }
                }
            });
        }
    });
    if let Some(e) = failure.into_inner().unwrap() {
        return Err(e);
    }
    Ok(DuplicateStats {
        files: duplicates.len() as u64,
        links: duplicates.iter().map(|d| d.links.len() as u64).sum(),
        bytes: duplicates.iter().map(|d| d.size).sum(),
        reflinked: reflinked.into_inner(),
        copied: copied.into_inner(),
    })
}

fn create_duplicate(ctx: &Context, duplicate: &Duplicate, mode: CloneMode) -> Result<CopyMethod> {
    let source = ctx.root.join(relative(duplicate.source.as_path())?);
    let rel = relative(duplicate.path.as_path())?;
    let path = ctx.root.join(&rel);
    let src = File::open(&source).map_err(Error::fs("open", &source))?;
    let dst = fsutil::create_file(&path).map_err(Error::fs("create", &path))?;
    let method = fsutil::clone_or_copy(&src, &dst, duplicate.size, mode)
        .map_err(Error::fs("clone", &path))?;
    let extractor = ctx.extractor();
    extractor.chown(&rel, &path)?;
    dst.set_permissions(Permissions::from_mode(file_mode(duplicate.mode)))
        .map_err(Error::fs("chmod", &path))?;
    fsutil::set_file_mtime(&dst, duplicate.mtime).map_err(Error::fs("set mtime", &path))?;
    for link in &duplicate.links {
        let link = ctx.root.join(relative(link.as_path())?);
        fsutil::hard_link(&path, &link).map_err(Error::fs("link", &link))?;
    }
    Ok(method)
}

/// Creates the deferred symlinks once every file, hard link and copy is
/// written, then applies directory modes and mtimes. Deepest first, a symlink
/// never stands in for the parent of another; one that would replace a
/// populated directory fails the restore, as no legitimate archive holds
/// entries under a symlink.
fn finish_deferred(ctx: &Context, mut deferred: Deferred) -> Result<()> {
    deferred
        .links
        .sort_by_key(|link| Reverse(link.path.components().count()));
    let extractor = ctx.extractor();
    for link in deferred.links {
        let abs = ctx.root.join(&link.path);
        fsutil::symlink(&link.target, &abs).map_err(Error::fs("symlink", &abs))?;
        extractor.chown(&link.path, &abs)?;
        fsutil::set_path_mtime(&abs, link.mtime).map_err(Error::fs("set mtime", &abs))?;
    }
    finalize_dirs(&ctx.root, deferred.dirs)
}

/// Applies directory modes and mtimes, children before parents so that a
/// parent's restrictive mode cannot block its children.
fn finalize_dirs(root: &Path, dirs: Vec<DeferredDir>) -> Result<()> {
    for dir in dirs {
        let abs = root.join(&dir.path);
        // A symlink that replaced it is not followed: its target is not ours.
        let Some(file) = fsutil::open_dir_nofollow(&abs).map_err(Error::fs("open", &abs))? else {
            continue;
        };
        file.set_permissions(Permissions::from_mode(file_mode(dir.mode)))
            .map_err(Error::fs("chmod", &abs))?;
        fsutil::set_file_mtime(&file, dir.mtime).map_err(Error::fs("set mtime", &abs))?;
    }
    Ok(())
}

pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Invalid(format!("blocking task: {e}")))?
}
