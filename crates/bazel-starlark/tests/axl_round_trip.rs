//! Every `.axl` file in the repository's crates parses under the builtin `axl`
//! profile, and printing it with that profile (without rewriting) reproduces it
//! byte for byte. The files are kept formatted by buildifier, so this checks
//! that parsing loses nothing (comments, blank lines, layout) and that AXL
//! syntax such as typed parameters, `->` return types and annotated
//! assignments is covered.
//!
//! The profile, not a fixed feature set, decides the grammar: it is the profile
//! `bazel-starlark` formats `.axl` files with, so a file it accepts is valid AXL
//! here even where an older buildtools grammar would reject it. The grammar is
//! buildifier's, not starlark-rust's: `cast` and `isinstance` are keywords
//! (`cast_isinstance`), so a file using either as a name (`cast = 1`,
//! `def f(cast):`) fails here though AXL accepts it, and has to be renamed or
//! left out of the walk. Every `.axl` file under `crates/` is a real source
//! (the CLI's and the runtime's builtins and `crates/aspect-cli/.aspect/`); a
//! deliberately malformed `.axl` fixture added there would have to be left out
//! of the walk too.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use bazel_starlark::starlark_cst::{self, Features};
use bazel_starlark::{Profile, parse_with, print, profiles};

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

fn axl_profile() -> Arc<Profile> {
    profiles::get("axl").expect("the axl profile is builtin")
}

/// Parses and prints `text` under the `axl` profile, describing a failure.
fn round_trip(name: &str, text: &str) -> Result<(), String> {
    let f = parse_with(name, text, axl_profile()).map_err(|e| format!("{name}: {e}"))?;
    let out = print(&f);
    if out == text {
        return Ok(());
    }
    Err(format!(
        "{name}: output differs at line {}; not printer-canonical: run `aspect buildifier` \
         on it; if buildifier leaves it unchanged, it is a printer bug",
        first_difference(&out, text)
    ))
}

/// The 1-based line where two different texts first differ. Where the lines
/// they share all match (a missing final newline, extra trailing blank lines),
/// it is the line after the last shared one.
fn first_difference(a: &str, b: &str) -> usize {
    a.lines()
        .zip(b.lines())
        .position(|(x, y)| x != y)
        .unwrap_or_else(|| a.lines().count().min(b.lines().count()))
        + 1
}

#[test]
fn first_difference_names_the_line() {
    assert_eq!(first_difference("a\nb\n", "a\nc\n"), 2);
    assert_eq!(first_difference("x = 1\n", "x = 1"), 2);
    assert_eq!(first_difference("x = 1\n", "x = 1\n\n\n"), 2);
    assert_eq!(first_difference("", "x = 1\n"), 1);
}

/// `cast` and `isinstance` are keywords under the `axl` profile, though
/// starlark-rust reserves neither; see the module docstring.
#[test]
fn cast_and_isinstance_are_keywords() {
    assert!(parse_with("x.axl", "cast = 1\n", axl_profile()).is_err());
    assert!(parse_with("x.axl", "def f(isinstance):\n    pass\n", axl_profile()).is_err());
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

    let failures: Vec<String> = files
        .iter()
        .filter_map(|path| {
            let text = std::fs::read_to_string(path).unwrap();
            round_trip(&path.display().to_string(), &text).err()
        })
        .collect();
    eprintln!(
        "{} of {} .axl files round-trip",
        files.len() - failures.len(),
        files.len()
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// An annotated assignment is valid AXL, though buildtools 2eb4fccefb52's
/// grammar rejects it.
#[test]
fn annotated_assignment_round_trips() {
    let src = "LIMIT: int = 3\n\ndef f(n: int = LIMIT) -> list[int]:\n    xs: list[int] = [n]\n    return xs\n";
    round_trip("x.axl", src).unwrap();
    assert!(starlark_cst::parse_with("x.axl", src, Features::NONE).is_err());
}
