//! Running extractions over many files in parallel, through a [`Cache`].
//!
//! Each [`FileJob`] names a file and the extractions to run on it. For each
//! file, the extractions whose filter the file passes are looked up by
//! content hash; the content is read only when a result is missing or the
//! cache has no trusted stat entry for the file, and each missing result is
//! computed once and cached, errors included. The missing results of a file
//! are computed over one [`Source`], so each grammar parses it at most once. Files are spread over worker
//! threads; results come back in job order whatever order they ran in.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::cache::{Cache, Outcome, Stat, result_key};
use crate::grammar::Source;
use crate::registry::Compiled;

/// One file and the extractions to run on it.
#[derive(Debug, Clone)]
pub struct FileJob {
    /// The file to read.
    pub path: PathBuf,
    /// The path filters match: relative to the file's package.
    pub rel: String,
    pub extractions: Vec<Arc<Compiled>>,
}

/// The outcome of each extraction of a job, in order: `None` where the
/// filter leaves the file out.
pub type FileResult = Vec<Option<Outcome>>;

/// Runs `jobs` on `threads` threads (inline for one) through `cache`.
pub fn extract(cache: &Cache, jobs: &[FileJob], threads: usize) -> Vec<FileResult> {
    let next = AtomicUsize::new(0);
    let slots: Vec<std::sync::OnceLock<FileResult>> = (0..jobs.len())
        .map(|_| std::sync::OnceLock::new())
        .collect();
    let work = || {
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(job) = jobs.get(i) else { break };
            let _ = slots[i].set(extract_file(cache, job));
        }
    };
    let threads = threads.max(1).min(jobs.len());
    if threads <= 1 {
        work();
    } else {
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(work);
            }
        });
    }
    slots
        .into_iter()
        .map(|s| s.into_inner().expect("every job ran"))
        .collect()
}

/// A file's content, read at most once.
struct Content<'a> {
    job: &'a FileJob,
    bytes: Option<Result<Vec<u8>, String>>,
}

impl Content<'_> {
    fn get(&mut self) -> Result<&[u8], String> {
        let path = &self.job.path;
        let read = self.bytes.get_or_insert_with(|| {
            std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
        });
        match read {
            Ok(b) => Ok(b),
            Err(e) => Err(e.clone()),
        }
    }
}

fn extract_file(cache: &Cache, job: &FileJob) -> FileResult {
    let applies: Vec<bool> = job
        .extractions
        .iter()
        .map(|e| e.applies_to(&job.rel))
        .collect();
    if !applies.contains(&true) {
        return vec![None; job.extractions.len()];
    }
    let mut content = Content { job, bytes: None };
    let hash = match content_hash(cache, &mut content) {
        Ok(h) => h,
        Err(err) => {
            let dir = is_dir(job);
            return applies
                .iter()
                .zip(&job.extractions)
                .map(|(&a, e)| a.then(|| unread(e, dir, &err)))
                .collect();
        }
    };
    let mut out: FileResult = Vec::with_capacity(applies.len());
    let mut missing = Vec::new();
    for (i, (e, applies)) in job.extractions.iter().zip(applies).enumerate() {
        if !applies {
            out.push(None);
            continue;
        }
        let hit = cache.get(&result_key(&hash, &e.key_at(&job.rel)));
        if hit.is_none() {
            missing.push(i);
        }
        out.push(hit);
    }
    if missing.is_empty() {
        return out;
    }
    let bytes = match content.get() {
        Ok(b) => b,
        Err(err) => {
            let dir = is_dir(job);
            for i in missing {
                out[i] = Some(unread(&job.extractions[i], dir, &err));
            }
            return out;
        }
    };
    let source = Source::at(&job.rel, bytes);
    for i in missing {
        let e = &job.extractions[i];
        let outcome = match e.run(&source) {
            Ok(Some(v)) => Outcome::Value(Arc::new(v)),
            Ok(None) => Outcome::Skipped,
            Err(err) => Outcome::Error(err),
        };
        cache.insert(result_key(&hash, &e.key_at(&job.rel)), outcome.clone());
        out[i] = Some(outcome);
    }
    out
}

/// Whether the job's file, which could not be read, is a directory or a
/// symbolic link to one. Asked only when a read fails.
fn is_dir(job: &FileJob) -> bool {
    std::fs::metadata(&job.path).is_ok_and(|m| m.is_dir())
}

/// The outcome of extraction `e` on a file that could not be read, with
/// `err`: none for a directory the kind skips.
fn unread(e: &Compiled, dir: bool, err: &str) -> Outcome {
    if dir && e.skips_directories() {
        Outcome::Skipped
    } else {
        Outcome::Error(err.to_owned())
    }
}

/// The blake3 hash of the job's content: from a trusted stat entry when the
/// cache has one, else from reading the file, which records a stat entry
/// for a file modified long enough ago.
fn content_hash(cache: &Cache, content: &mut Content) -> Result<[u8; 32], String> {
    let path = &content.job.path;
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let (stat, settled) = Stat::of(&meta);
    if settled && let Some(h) = cache.content_hash(path, &stat) {
        return Ok(h);
    }
    let hash = *blake3::hash(content.get()?).as_bytes();
    if settled {
        cache.record_stat(path, stat, hash);
    } else {
        cache.forget_stat(path);
    }
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::Counts;
    use crate::registry::{Registry, Spec};
    use crate::value::Value;

    fn compiled(kind: &str, args: &[&str], filter: Option<&str>) -> Arc<Compiled> {
        Arc::new(
            Registry::builtin()
                .compile(&Spec {
                    kind: kind.into(),
                    args: args.iter().map(|s| s.to_string()).collect(),
                    filter: filter.map(str::to_owned),
                    prefilter: None,
                })
                .unwrap(),
        )
    }

    /// `n` jobs over files of five contents, each modified well before the
    /// racily clean window, so a warm run identifies every one by its stat
    /// however long the test takes.
    fn jobs(dir: &std::path::Path, n: usize) -> Vec<FileJob> {
        let proto = compiled("proto_file", &[], Some("*.proto"));
        let raw = compiled("raw", &[], None);
        let settled = std::time::SystemTime::now() - 30 * crate::cache::RACY_WINDOW;
        (0..n)
            .map(|i| {
                let name = if i % 2 == 0 {
                    format!("f{i}.proto")
                } else {
                    format!("f{i}.txt")
                };
                let path = dir.join(&name);
                std::fs::write(&path, format!("package p{};\n", i % 5)).unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(settled)
                    .unwrap();
                FileJob {
                    path,
                    rel: name,
                    extractions: vec![proto.clone(), raw.clone()],
                }
            })
            .collect()
    }

    #[test]
    fn parallel_runs_match_a_serial_run_and_hit_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = jobs(dir.path(), 200);
        let serial = extract(&Cache::in_memory(), &jobs, 1);
        assert_eq!(serial[1][0], None);
        let Some(Outcome::Value(v)) = &serial[0][0] else {
            panic!("{:?}", serial[0])
        };
        assert_eq!(v.get("package").unwrap().as_str(), Some("p0"));
        for threads in [2, 8] {
            let cache = Cache::in_memory();
            assert_eq!(extract(&cache, &jobs, threads), serial);
            let cold = cache.take_counts();
            assert_eq!(cold.hits + cold.misses, 300);
            assert_eq!(
                cache.len(),
                10,
                "five contents, raw, and proto on the .proto ones"
            );
            assert_eq!(extract(&cache, &jobs, threads), serial);
            assert_eq!(
                cache.take_counts(),
                Counts {
                    hits: 300,
                    misses: 0,
                    stat_hits: 200
                }
            );
        }
    }

    #[test]
    fn a_missing_file_is_an_error_that_is_not_cached() {
        let dir = tempfile::tempdir().unwrap();
        let job = FileJob {
            path: dir.path().join("nope.proto"),
            rel: "nope.proto".into(),
            extractions: vec![compiled("raw", &[], None)],
        };
        let cache = Cache::in_memory();
        let out = extract(&cache, &[job], 1);
        assert!(matches!(&out[0][0], Some(Outcome::Error(e)) if e.contains("nope.proto")));
        assert!(cache.is_empty());
    }

    #[test]
    fn a_directory_has_no_result_for_a_kind_that_skips_directories() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("target")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("target"), dir.path().join("link.go")).unwrap();
        std::fs::create_dir(dir.path().join("plain.go")).unwrap();
        let cache = Cache::in_memory();
        for name in ["link.go", "plain.go"] {
            let job = FileJob {
                path: dir.path().join(name),
                rel: name.into(),
                extractions: vec![compiled("go_file", &[], None), compiled("raw", &[], None)],
            };
            let out = extract(&cache, &[job], 1);
            assert!(matches!(&out[0][0], Some(Outcome::Skipped)), "{name}");
            assert!(matches!(&out[0][1], Some(Outcome::Error(_))), "{name}");
        }
        assert!(cache.is_empty());
    }

    #[test]
    fn settled_files_are_identified_by_stat() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "x").unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let job = FileJob {
            path: path.clone(),
            rel: "a.txt".into(),
            extractions: vec![compiled("raw", &[], None)],
        };
        let cache = Cache::in_memory();
        extract(&cache, std::slice::from_ref(&job), 1);
        let out = extract(&cache, std::slice::from_ref(&job), 1);
        assert_eq!(
            out[0][0],
            Some(Outcome::Value(Arc::new(Value::String("x".into()))))
        );
        assert_eq!(cache.take_counts().stat_hits, 1);
        std::fs::write(&path, "yy").unwrap();
        let out = extract(&cache, &[job], 1);
        assert_eq!(
            out[0][0],
            Some(Outcome::Value(Arc::new(Value::String("yy".into()))))
        );
    }
}
