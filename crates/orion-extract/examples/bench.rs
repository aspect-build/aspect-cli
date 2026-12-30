//! Measures extraction over every file under a directory: cold, warm from
//! the saved cache, and warm in memory.
//!
//! ```text
//! cargo run --profile profiling -p orion-extract --example bench -- orion/parity/fixtures
//! ```
//!
//! Each file gets the extractions a proto and an import-scanning language
//! would declare: `proto_file` on `*.proto`, and a `regex` of import-like
//! lines on every file. Each pass runs with one thread, four, and the
//! available parallelism. The cold pass starts from an empty cache
//! directory and saves it; the disk pass reopens that directory as a new
//! process would; the memory pass reuses the cache the disk pass filled.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use orion_extract::{Cache, FileJob, Registry, Spec};

fn files(dir: &Path, rel: &str, out: &mut Vec<(PathBuf, String)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let rel = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let path = e.path();
        if path.is_dir() {
            files(&path, &rel, out);
        } else {
            out.push((path, name));
        }
    }
}

fn main() {
    let root = PathBuf::from(std::env::args().nth(1).expect("usage: bench <directory>"));
    let mut all = Vec::new();
    files(&root, "", &mut all);
    let compile = |kind: &str, args: &[&str], filter: Option<&str>| {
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
    };
    let extractions = vec![
        compile("proto_file", &[], Some("*.proto")),
        compile("regex", &[r"^\s*(?:import|from|load|#include)\b.*$"], None),
    ];
    let jobs: Vec<FileJob> = all
        .into_iter()
        .map(|(path, name)| FileJob {
            path,
            rel: name,
            extractions: extractions.clone(),
        })
        .collect();
    let bytes: u64 = jobs
        .iter()
        .filter_map(|j| std::fs::metadata(&j.path).ok())
        .map(|m| m.len())
        .sum();
    let parallel = std::thread::available_parallelism().map_or(4, |n| n.get());
    println!(
        "{} files, {} KiB, {parallel} threads available",
        jobs.len(),
        bytes / 1024
    );
    for threads in [1, 4, parallel] {
        let dir = tempfile::tempdir().unwrap();
        let pass = |name: &str, cache: &Cache| {
            let start = Instant::now();
            let out = orion_extract::extract(cache, &jobs, threads);
            let elapsed = start.elapsed();
            assert_eq!(out.len(), jobs.len());
            let c = cache.take_counts();
            println!(
                "{threads:>2} threads  {name:<12} {:>8.1} ms  hits {:>6}  misses {:>6}  stat hits {:>6}",
                elapsed.as_secs_f64() * 1000.0,
                c.hits,
                c.misses,
                c.stat_hits
            );
        };
        let cold = Cache::open(dir.path());
        pass("cold", &cold);
        let start = Instant::now();
        cold.save().unwrap();
        let saved = start.elapsed();
        let start = Instant::now();
        let disk = Cache::open(dir.path());
        let opened = start.elapsed();
        println!(
            "{threads:>2} threads  save {:.1} ms, open {:.1} ms, {} results, {} KiB on disk",
            saved.as_secs_f64() * 1000.0,
            opened.as_secs_f64() * 1000.0,
            disk.len(),
            std::fs::metadata(dir.path().join(orion_extract::cache::FILE_NAME))
                .unwrap()
                .len()
                / 1024
        );
        pass("warm disk", &disk);
        pass("warm memory", &disk);
    }
}
