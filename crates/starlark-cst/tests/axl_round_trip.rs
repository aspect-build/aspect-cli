//! Every `.axl` file in the repository's crates parses, and printing it in the
//! default style reproduces it byte for byte, at both buildtools commits. The
//! files are kept formatted by buildifier, so this checks that parsing loses
//! nothing (comments, blank lines, layout) and that AXL syntax such as typed
//! parameters and `->` return types is covered.

use std::path::{Path, PathBuf};

use starlark_cst::{Buildtools, PrintOptions, Style, parse_with, print_file};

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
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    collect(&crates, &mut files);
    files.sort();
    assert!(
        !files.is_empty(),
        "no .axl files under {}",
        crates.display()
    );

    let mut failures = Vec::new();
    for buildtools in [Buildtools::At2eb4fcc, Buildtools::AtEaa4d125] {
        let mut opts = PrintOptions::new(Style::Default);
        opts.buildtools = buildtools;
        for path in &files {
            let text = std::fs::read_to_string(path).unwrap();
            let name = path.display().to_string();
            match parse_with(&name, &text, buildtools) {
                Err(e) => failures.push(format!("{name} ({buildtools:?}): {e}")),
                Ok(f) => {
                    let out = print_file(&f, &opts);
                    if out != text {
                        let line = out
                            .lines()
                            .zip(text.lines())
                            .position(|(a, b)| a != b)
                            .map_or(0, |i| i + 1);
                        failures.push(format!(
                            "{name} ({buildtools:?}): output differs at line {line}"
                        ));
                    }
                }
            }
        }
    }
    eprintln!(
        "{} of {} .axl files and commits round-trip",
        2 * files.len() - failures.len(),
        2 * files.len()
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
