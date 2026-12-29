//! Every `.axl` file in the repository's crates parses under the builtin `axl`
//! profile, and printing it with that profile (without rewriting) reproduces it
//! byte for byte. CI formats the files with buildifier 8.5.1 and the profile
//! follows buildifier v10.2.0, so this checks that the two agree on every
//! file, that parsing loses nothing (comments, blank lines, layout) and that
//! AXL syntax such as typed parameters, `->` return types and annotated
//! assignments is covered.
//!
//! The profile, not a fixed feature set, decides the grammar: it is the profile
//! `bazel-starlark` formats `.axl` files with, so a file it accepts is valid AXL
//! here even where an older buildtools grammar would reject it. The grammar is
//! buildifier v10.2.0's, not starlark-rust's: `cast` and `isinstance` are
//! keywords (`cast_isinstance`), so a file that uses either as a name,
//! attribute or keyword argument (`cast = 1`, `x.cast`, `f(isinstance = 1)`),
//! or calls one with a type argument that is not a type expression
//! (`isinstance(x, type(y))`; the type is the second argument of `isinstance`
//! and the first of `cast`), fails here though AXL accepts it, and has to be
//! rewritten or left out of the walk. Every `.axl` file under `crates/` is a
//! real source (the CLI's and the runtime's builtins and
//! `crates/aspect-cli/.aspect/`); a deliberately malformed `.axl` fixture
//! added there would have to be left out of the walk too.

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
        "{name}: output differs at line {}; if buildifier v10.2.0 leaves the file \
         unchanged, it is a printer bug",
        first_difference(&out, text)
    ))
}

/// The 1-based line where two different texts first differ. Lines are compared
/// with their terminators, so a line ending that differs (`\r\n` against `\n`,
/// or a missing final newline) names that line. Where one text's lines are all
/// the other's first lines (extra trailing blank lines), it is the first line
/// the longer text adds.
fn first_difference(a: &str, b: &str) -> usize {
    let a: Vec<&str> = a.split_inclusive('\n').collect();
    let b: Vec<&str> = b.split_inclusive('\n').collect();
    a.iter()
        .zip(&b)
        .position(|(x, y)| x != y)
        .unwrap_or(a.len().min(b.len()))
        + 1
}

#[test]
fn first_difference_names_the_line() {
    assert_eq!(first_difference("a\nb\n", "a\nc\n"), 2);
    assert_eq!(first_difference("x = 1\n", "x = 1"), 1);
    assert_eq!(first_difference("a = 1\nb = 2\n", "a = 1\r\nb = 2\r\n"), 1);
    assert_eq!(first_difference("x = 1\n", "x = 1\n\n\n"), 2);
    assert_eq!(first_difference("", "x = 1\n"), 1);
}

/// `cast` and `isinstance` are keywords under the `axl` profile, though
/// starlark-rust reserves neither; see the module docstring.
#[test]
fn cast_and_isinstance_are_keywords() {
    let parses = |src: &str| parse_with("x.axl", src, axl_profile()).is_ok();
    assert!(!parses("cast = 1\n"));
    assert!(!parses("def f(isinstance):\n    pass\n"));
    assert!(!parses("y = x.cast\n"));
    assert!(!parses("f(isinstance = 1)\n"));
    assert!(!parses("ok = isinstance(x, type(y))\n"));
    assert!(parses("ok = isinstance(x, list[int])\n"));
    assert!(parses("y = cast(int, x)\n"));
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
