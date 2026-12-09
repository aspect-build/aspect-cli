//! Every `.axl` file in the repository's crates parses, and printing it in the
//! default style reproduces it byte for byte, with no features (buildtools
//! 2eb4fccefb52), buildtools eaa4d125b423's and every feature. The
//! files are kept formatted by buildifier, so this checks that parsing loses
//! nothing (comments, blank lines, layout) and that AXL syntax such as typed
//! parameters and `->` return types is covered.

use std::path::{Path, PathBuf};

use starlark_cst::{Buildtools, Feature, Features, PrintOptions, Style, parse_with, print_file};

fn collect(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n != "target") {
                collect(&p, out);
            }
        } else if p.extension().is_some_and(|x| x == "axl") {
            out.push(p);
        }
    }
}

#[test]
fn axl_files_round_trip() {
    // Read when the test runs: cargo sets `CARGO_MANIFEST_DIR`, and a Bazel-run
    // test starts at the root of its runfiles. `env!` would embed the build path.
    let crates = match std::env::var_os("CARGO_MANIFEST_DIR") {
        Some(dir) => Path::new(&dir).join(".."),
        None => std::env::current_dir().unwrap().join("crates"),
    };
    let mut files = Vec::new();
    collect(&crates, &mut files);
    files.sort();
    assert!(
        !files.is_empty(),
        "no .axl files under {}",
        crates.display()
    );

    let mut failures = Vec::new();
    let feature_sets = [
        Features::NONE,
        Buildtools::AtEaa4d125.features(),
        Feature::ALL.into_iter().collect(),
    ];
    for features in feature_sets {
        let mut opts = PrintOptions::new(Style::Default);
        opts.features = features;
        for path in &files {
            let text = std::fs::read_to_string(path).unwrap();
            let name = path.display().to_string();
            match parse_with(&name, &text, features) {
                Err(e) => failures.push(format!("{name} ({features:?}): {e}")),
                Ok(f) => {
                    let out = print_file(&f, &opts);
                    if out != text {
                        let line = out
                            .lines()
                            .zip(text.lines())
                            .position(|(a, b)| a != b)
                            .map_or(0, |i| i + 1);
                        failures.push(format!(
                            "{name} ({features:?}): output differs at line {line}"
                        ));
                    }
                }
            }
        }
    }
    eprintln!(
        "{} of {} .axl files and feature sets round-trip",
        feature_sets.len() * files.len() - failures.len(),
        feature_sets.len() * files.len()
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
