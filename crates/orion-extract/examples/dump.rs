//! Prints one extraction's result for every matching file under some
//! directories, one JSON object per line in path order, so two backends of a
//! kind can be compared file by file with `diff`.
//!
//! ```text
//! cargo run -p orion-extract --example dump -- js_module '*.{ts,tsx,mts,cts,js,jsx,mjs,cjs}' orion/parity/fixtures/aspect-gazelle-js
//! ```
//!
//! The arguments are a kind with no arguments, a filter glob on the base
//! name, and the directories. Each line is `{"path": ..., "result": ...}`
//! or `{"path": ..., "error": ...}`; the path is relative to its directory
//! argument and prefixed with it.

use std::path::Path;

use orion_extract::{Registry, Spec, Value};

fn files(dir: &Path, rel: &str, out: &mut Vec<(String, std::path::PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let rel = format!("{rel}/{name}");
        let path = e.path();
        if path.is_dir() {
            files(&path, &rel, out);
        } else {
            out.push((rel, path));
        }
    }
}

fn json(v: &Value) -> serde_json::Value {
    match v {
        Value::None => serde_json::Value::Null,
        Value::Bool(b) => (*b).into(),
        Value::Int(i) => (*i).into(),
        Value::Float(f) => f.get().into(),
        Value::String(s) => s.clone().into(),
        Value::List(items) => items.iter().map(json).collect(),
        Value::Record(fields) | Value::Map(fields) => {
            serde_json::Value::Object(fields.iter().map(|(k, v)| (k.clone(), json(v))).collect())
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [kind, filter, dirs @ ..] = args.as_slice() else {
        eprintln!("usage: dump KIND FILTER DIR...");
        std::process::exit(2);
    };
    let compiled = Registry::builtin()
        .compile(&Spec {
            kind: kind.clone(),
            args: Vec::new(),
            filter: Some(filter.clone()),
            prefilter: None,
        })
        .unwrap_or_else(|e| panic!("{e}"));
    let mut all = Vec::new();
    for d in dirs {
        files(Path::new(d), d.trim_end_matches('/'), &mut all);
    }
    all.sort();
    for (rel, path) in all {
        if !compiled.applies_to(&rel) {
            continue;
        }
        let line = match std::fs::read(&path)
            .map_err(|e| e.to_string())
            .and_then(|c| compiled.run_at(&rel, &c))
        {
            Ok(Some(v)) => serde_json::json!({"path": rel, "result": json(&v)}),
            Ok(None) => continue,
            Err(e) => serde_json::json!({"path": rel, "error": e}),
        };
        println!("{line}");
    }
}
