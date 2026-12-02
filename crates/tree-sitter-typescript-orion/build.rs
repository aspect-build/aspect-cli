//! Generates the TypeScript and TSX parsers from the vendored upstream
//! `grammar.json` files with `patches/<dialect>-grammar.json.diff` applied,
//! and compiles them with their scanners. See the crate docs.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const DIALECTS: &[&str] = &["typescript", "tsx"];
const UNPATCHED: &str = "TREE_SITTER_TYPESCRIPT_ORION_UNPATCHED";

/// `original` with the unified diff `patch` applied. Every hunk must apply
/// at its stated line with its context unchanged.
fn apply(original: &str, patch: &str) -> Result<String, String> {
    let lines: Vec<&str> = original.split_inclusive('\n').collect();
    let mut out = String::with_capacity(original.len() + patch.len());
    let mut next = 0usize;
    let mut patch_lines = patch.split_inclusive('\n').peekable();
    while let Some(line) = patch_lines.next() {
        let Some(header) = line.strip_prefix("@@ -") else {
            continue;
        };
        let start: usize = header
            .split([',', ' '])
            .next()
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| format!("bad hunk header {line:?}"))?;
        let at = start.saturating_sub(1);
        if at < next || at > lines.len() {
            return Err(format!("hunk at line {start} is out of order"));
        }
        lines[next..at].iter().for_each(|l| out.push_str(l));
        next = at;
        while let Some(&body) = patch_lines.peek() {
            let (tag, text) = match body.chars().next() {
                Some(c @ (' ' | '-' | '+')) => (c, &body[1..]),
                Some('\\') => {
                    patch_lines.next();
                    continue;
                }
                _ => break,
            };
            patch_lines.next();
            if tag == '+' {
                out.push_str(text);
                continue;
            }
            if lines.get(next).copied() != Some(text) {
                return Err(format!(
                    "hunk at line {start} does not match line {}",
                    next + 1
                ));
            }
            if tag == ' ' {
                out.push_str(text);
            }
            next += 1;
        }
    }
    lines[next..].iter().for_each(|l| out.push_str(l));
    Ok(out)
}

fn generate(manifest: &Path, out: &Path, dialect: &str, patched: bool) -> PathBuf {
    let src = manifest.join("upstream").join(dialect).join("src");
    let mut grammar = fs::read_to_string(src.join("grammar.json"))
        .expect("the upstream grammar.json is vendored");
    if patched {
        let patch = fs::read_to_string(
            manifest
                .join("patches")
                .join(format!("{dialect}-grammar.json.diff")),
        )
        .expect("the grammar.json patch exists");
        grammar = apply(&grammar, &patch)
            .unwrap_or_else(|e| panic!("patches/{dialect}-grammar.json.diff: {e}"));
    }
    let dir = out.join(dialect);
    fs::create_dir_all(dir.join("src")).unwrap();
    let grammar_path = dir.join("src").join("grammar.json");
    fs::write(&grammar_path, grammar).unwrap();
    tree_sitter_generate::generate_parser_in_directory(
        &dir,
        None,
        Some(grammar_path.to_str().unwrap()),
        14,
        None,
        None,
    )
    .unwrap_or_else(|e| panic!("generating the {dialect} parser: {e}"));
    dir.join("src")
}

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    println!("cargo:rerun-if-env-changed={UNPATCHED}");
    for p in ["build.rs", "upstream", "patches"] {
        println!("cargo:rerun-if-changed={}", manifest.join(p).display());
    }
    let patched = env::var_os(UNPATCHED).is_none();
    let mut cc = cc::Build::new();
    cc.std("c11").warnings(false);
    for dialect in DIALECTS {
        let generated = generate(&manifest, &out, dialect, patched);
        cc.include(&generated);
        cc.file(generated.join("parser.c"));
        cc.file(
            manifest
                .join("upstream")
                .join(dialect)
                .join("src")
                .join("scanner.c"),
        );
    }
    cc.compile("tree-sitter-typescript-orion");
}
