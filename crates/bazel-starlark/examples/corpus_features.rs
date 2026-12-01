//! The feature fingerprints of formatter corpus cases, for
//! `orion/parity/buildfile/select.py`, which keeps the smallest set of cases whose
//! fingerprints cover those of the full set.
//!
//! Usage:
//!
//! ```text
//! corpus_features features SET_DIR...   one line per case: id, then its features
//! corpus_features run SET_DIR LIST      format the cases LIST names, one per line
//! ```
//!
//! A case's features are its file type; the parent and child kinds of every node of
//! its tree in the file's layout style; the comment slots it fills (before, suffix,
//! after and the closing bracket's, by node kind); the printer and rewrite decisions
//! `starlark_cst::trace` records while it is formatted (in a second run, since
//! tracing prints the file after every rewrite step); and, when the binary is
//! built with `-C instrument-coverage --cfg orion_coverage`, every coverage counter
//! of starlark-cst and bazel-starlark that formatting it increments. `run` formats
//! without resetting counters, so the profile it writes on exit covers the listed
//! cases together.
//!
//! Build with `--features trace`.

use std::collections::BTreeSet;
use std::path::Path;

use bazel_starlark::starlark_cst::{Comments, Expr, File, for_each_child, trace};
use bazel_starlark::{FileType, parse};

#[cfg(orion_coverage)]
mod counters {
    unsafe extern "C" {
        fn __llvm_profile_begin_counters() -> *mut u8;
        fn __llvm_profile_end_counters() -> *mut u8;
        fn __llvm_profile_reset_counters();
    }

    pub fn reset() {
        unsafe { __llvm_profile_reset_counters() }
    }

    /// The indices of the counters that are not zero.
    pub fn hit() -> Vec<usize> {
        unsafe {
            let begin = __llvm_profile_begin_counters() as *const u64;
            let end = __llvm_profile_end_counters() as *const u64;
            let n = end.offset_from(begin) as usize;
            std::slice::from_raw_parts(begin, n)
                .iter()
                .enumerate()
                .filter(|(_, c)| **c != 0)
                .map(|(i, _)| i)
                .collect()
        }
    }
}

#[cfg(not(orion_coverage))]
mod counters {
    pub fn reset() {}
    pub fn hit() -> Vec<usize> {
        Vec::new()
    }
}

/// The cases of a set: (id, name, input path), from its manifest's default-commit
/// rows.
fn set_cases(dir: &Path) -> Vec<(String, String, std::path::PathBuf)> {
    let set = dir.file_name().unwrap().to_string_lossy().into_owned();
    let manifest = std::fs::read_to_string(dir.join("manifest.tsv")).expect("manifest.tsv");
    let mut out = Vec::new();
    for line in manifest.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        let name = line.split('\t').next().unwrap();
        if out
            .last()
            .is_some_and(|(_, n, _): &(String, String, _)| n == name)
        {
            continue;
        }
        out.push((
            format!("{set}/{name}"),
            name.to_string(),
            dir.join(format!("{name}.in")),
        ));
    }
    out
}

fn format_case(name: &str, data: &[u8]) -> Option<(File, FileType)> {
    let text = std::str::from_utf8(data).ok()?;
    let f = parse(name, text).ok()?;
    let parsed = (f.file.clone(), f.ty);
    let _ = bazel_starlark::format(name, data);
    Some(parsed)
}

fn comment_slots(out: &mut BTreeSet<String>, at: &str, c: &Comments) {
    for (slot, list) in [
        ("before", &c.before),
        ("suffix", &c.suffix),
        ("after", &c.after),
    ] {
        if !list.is_empty() {
            out.insert(format!("comment {at} {slot}"));
        }
    }
}

fn node_features(out: &mut BTreeSet<String>, style: &str, parent: &str, x: &Expr) {
    let kind = x.kind_name();
    out.insert(format!("node {style} {parent}>{kind}"));
    comment_slots(out, &format!("{parent}>{kind}"), x.comments());
    let end = match x {
        Expr::Call(c) => Some(&c.end),
        Expr::Comprehension(c) => Some(&c.end),
        Expr::Dict(c) => Some(&c.end),
        Expr::List(c) => Some(&c.end),
        Expr::Set(c) => Some(&c.end),
        Expr::Tuple(c) => Some(&c.end),
        Expr::Paren(c) => Some(&c.end),
        Expr::Load(c) => Some(&c.rparen),
        Expr::If(c) => Some(&c.else_pos),
        _ => None,
    };
    if let Some(end) = end {
        comment_slots(out, &format!("{kind} end"), &end.comments);
    }
    for_each_child(x, &mut |c| node_features(out, style, kind, c));
}

fn features(name: &str, data: &[u8]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    counters::reset();
    let parsed = format_case(name, data);
    let hit = counters::hit();
    // Outside the counter window: tracing prints each rewrite step's result.
    let (_, events) = trace::capture(|| format_case(name, data));
    let Some((file, ty)) = parsed else {
        out.insert("parse error".to_string());
        return out;
    };
    let ty_name = format!("{ty:?}");
    let style = format!("{:?}", ty.style());
    out.insert(format!("type {ty_name}"));
    comment_slots(&mut out, "File", &file.comments);
    for s in &file.stmts {
        node_features(&mut out, &style, "File", s);
    }
    out.extend(events.into_iter().map(|e| format!("trace {e}")));
    out.extend(hit.into_iter().map(|i| format!("cov {i}")));
    out
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("features") => {
            for dir in &args[1..] {
                for (id, name, input) in set_cases(Path::new(dir)) {
                    let data = std::fs::read(&input).expect("input");
                    let f: Vec<String> = features(&name, &data).into_iter().collect();
                    println!("{id}\t{}", f.join("\t"));
                }
            }
        }
        Some("run") => {
            let dir = Path::new(&args[1]);
            let list = std::fs::read_to_string(&args[2]).expect("list");
            for name in list.lines().filter(|l| !l.is_empty()) {
                let data = std::fs::read(dir.join(format!("{name}.in"))).expect("input");
                format_case(name, &data);
            }
        }
        _ => {
            eprintln!("usage: corpus_features features SET_DIR... | run SET_DIR LIST");
            std::process::exit(2);
        }
    }
}
