//! Embedded built-in task tree extraction.
//!
//! The `src/builtins/aspect` tree is embedded via `include_dir!` and
//! extracted to disk on first use so the AXL runtime can `load(...)`
//! files by path. Only cargo debug builds skip the embed and point
//! straight at the source tree, so `.axl` edits apply without a
//! recompile.
//!
//! The gate is `any(not(debug_assertions), feature = "bazel")`, not
//! `debug_assertions` alone: every Bazel build sets the `bazel` feature
//! (see `bazel/rust/defs.bzl`) and must embed regardless of assertion
//! flags — the source-tree path only exists on the build machine.
//!
//! The extraction directory is named by [`content_hash`] of the embedded
//! tree, which is taken on every start.
//!
//! Extraction is crash-safe: writes go to a temp directory and are
//! published with an atomic `rename`, gated by a `.complete` marker
//! written last. See [`extract_aspect_builtins`] for the full protocol.

#[cfg(any(not(debug_assertions), feature = "bazel", test))]
use std::path::Path;
use std::path::PathBuf;

#[cfg(any(not(debug_assertions), feature = "bazel"))]
use include_dir::{Dir, DirEntry, include_dir};

#[cfg(any(not(debug_assertions), feature = "bazel"))]
static ASPECT_DIR: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/builtins/aspect");

#[cfg(all(debug_assertions, not(feature = "bazel")))]
pub fn expand_builtins(
    _root_dir: PathBuf,
    _broot: PathBuf,
) -> std::io::Result<Vec<(String, PathBuf)>> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    Ok(vec![(
        axl_runtime::module::AXL_BUILTIN_MODULE_NAME.to_string(),
        manifest_dir.join("src/builtins/aspect"),
    )])
}

#[cfg(any(not(debug_assertions), feature = "bazel"))]
pub fn expand_builtins(
    _root_dir: PathBuf,
    broot: PathBuf,
) -> std::io::Result<Vec<(String, PathBuf)>> {
    let files: Vec<(PathBuf, &[u8])> = ASPECT_DIR
        .find("**/*")
        .unwrap()
        .filter_map(|entry| match entry {
            DirEntry::File(f) => Some((f.path().to_path_buf(), f.contents())),
            DirEntry::Dir(_) => None,
        })
        .collect();
    let aspect_dir = extract_aspect_builtins(&broot, &content_hash(&files), &files)?;
    Ok(vec![(
        axl_runtime::module::AXL_BUILTIN_MODULE_NAME.to_string(),
        aspect_dir,
    )])
}

/// A name for the tree `files` that changes whenever a path or its contents
/// does.
///
/// std's SipHash rather than a cryptographic digest: this runs on every
/// start over a ~5 MB tree, where SHA-256 cost ~10ms. Nothing adversarial
/// picks the input, and a different rustc hashing the same tree differently
/// costs one re-extraction. Each field is hashed with its length, so moving
/// bytes between a path and the contents beside it changes the name.
#[cfg(any(not(debug_assertions), feature = "bazel", test))]
fn content_hash(files: &[(PathBuf, &[u8])]) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::hash::DefaultHasher::new();
    for (path, contents) in files {
        path.as_os_str().as_encoded_bytes().hash(&mut hasher);
        contents.hash(&mut hasher);
    }
    format!("{:016x}", hasher.finish())
}

/// Marker written into `{content_hash}/` after every file is flushed.
/// Its presence is the sole signal that extraction is complete.
#[cfg(any(not(debug_assertions), feature = "bazel", test))]
const COMPLETE_MARKER: &str = ".complete";

/// Atomically extract `files` into `{broot}/{content_hash}/aspect/` and
/// return that path.
///
/// Protocol:
///   1. `{content_hash}/.complete` present → reuse, no work.
///   2. Otherwise, write to a unique sibling temp dir, write
///      `.complete`, then `rename` it into place. Any pre-existing
///      partial `{content_hash}/` (no marker — left by a crashed run
///      or an older CLI version) is first moved aside via rename to a
///      unique trash path, then removed.
///
/// Concurrent invocations race on `rename(2)`: the winner publishes,
/// losers observe the winner's `.complete` and drop their temp dirs.
/// Using rename (not `remove_dir_all`) for both the stale-cleanup and
/// the publish step keeps every transition atomic, so a loser can
/// never delete a winner's just-published tree.
#[cfg(any(not(debug_assertions), feature = "bazel", test))]
fn extract_aspect_builtins(
    broot: &Path,
    content_hash: &str,
    files: &[(PathBuf, &[u8])],
) -> std::io::Result<PathBuf> {
    use std::fs;

    let final_dir = broot.join(content_hash);
    let aspect_dir = final_dir.join("aspect");

    if final_dir.join(COMPLETE_MARKER).exists() {
        return Ok(aspect_dir);
    }

    fs::create_dir_all(broot)?;

    let tmp_dir = broot.join(format!("{}.tmp.{}", content_hash, uuid::Uuid::new_v4()));
    let result = write_and_publish(&tmp_dir, &final_dir, files);
    // Clean up the temp dir whenever it still exists — error paths and
    // the loser-adopts-winner path both leave it behind. The success-
    // rename path moves tmp_dir into final_dir, so remove is a no-op.
    let _ = fs::remove_dir_all(&tmp_dir);
    result.map(|_| aspect_dir)
}

/// Write `files` into `tmp_dir/aspect/`, mark complete, and rename into
/// `final_dir`. Splits the body of [`extract_aspect_builtins`] so the
/// caller can centralize tmp-dir cleanup on any failure.
#[cfg(any(not(debug_assertions), feature = "bazel", test))]
fn write_and_publish(
    tmp_dir: &Path,
    final_dir: &Path,
    files: &[(PathBuf, &[u8])],
) -> std::io::Result<()> {
    use std::fs;

    let tmp_aspect = tmp_dir.join("aspect");
    for (rel_path, contents) in files {
        let out_path = tmp_aspect.join(rel_path);
        fs::create_dir_all(out_path.parent().unwrap())?;
        fs::write(&out_path, contents)?;
    }
    fs::write(tmp_dir.join(COMPLETE_MARKER), "")?;

    evict_stale_dir(final_dir);

    match fs::rename(tmp_dir, final_dir) {
        Ok(_) => Ok(()),
        // Concurrent winner published first — adopt their copy.
        Err(_) if final_dir.join(COMPLETE_MARKER).exists() => Ok(()),
        Err(e) => Err(e),
    }
}

/// Move a stale partial `final_dir` aside (rename-to-trash, then
/// remove) so the subsequent publish rename has a clear target. No-op
/// when `final_dir` doesn't exist or already carries `.complete`.
///
/// Best-effort throughout: a concurrent thread may have already
/// trashed the same dir, or our trash-remove may race a sibling's
/// remove. The post-rename marker check is the authoritative outcome.
#[cfg(any(not(debug_assertions), feature = "bazel", test))]
fn evict_stale_dir(final_dir: &Path) {
    use std::fs;

    if !final_dir.exists() || final_dir.join(COMPLETE_MARKER).exists() {
        return;
    }
    let Some(parent) = final_dir.parent() else {
        return;
    };
    let name = final_dir.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let trash = parent.join(format!("{}.trash.{}", name, uuid::Uuid::new_v4()));
    let _ = fs::rename(final_dir, &trash);
    let _ = fs::remove_dir_all(&trash);
}

/// Source-level assertions on the built-in tree's `exec_log_event` wiring.
#[cfg(test)]
mod exec_log_wiring;

/// `lib/agent.axl` and the runtime detect a coding agent from the same
/// variables.
#[cfg(test)]
mod agent_env_vars;

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn sample_files() -> Vec<(PathBuf, &'static [u8])> {
        vec![
            (
                PathBuf::from("feature/github_status_checks.axl"),
                b"load(\"../private/lib/artifacts.axl\", \"ArtifactsTrait\")\n" as &[u8],
            ),
            (
                PathBuf::from("private/lib/artifacts.axl"),
                b"artifacts = struct()\n",
            ),
            (PathBuf::from("format.axl"), b"format = task()\n"),
        ]
    }

    #[test]
    fn content_hash_is_stable_and_follows_the_tree() {
        let files = sample_files();
        assert_eq!(content_hash(&files), content_hash(&sample_files()));
        assert_eq!(content_hash(&files).len(), 16);

        let mut edited = sample_files();
        edited[2].1 = b"format = task(summary = \"x\")\n";
        assert_ne!(content_hash(&files), content_hash(&edited));

        let mut renamed = sample_files();
        renamed[2].0 = PathBuf::from("fmt.axl");
        assert_ne!(content_hash(&files), content_hash(&renamed));
    }

    #[test]
    fn content_hash_separates_a_path_from_its_contents() {
        let a = [(PathBuf::from("ab"), b"c" as &[u8])];
        let b = [(PathBuf::from("a"), b"bc" as &[u8])];
        assert_ne!(content_hash(&a), content_hash(&b));
    }

    fn assert_full_tree(aspect_dir: &Path) {
        assert!(aspect_dir.join("feature/github_status_checks.axl").exists());
        assert!(aspect_dir.join("private/lib/artifacts.axl").exists());
        assert!(aspect_dir.join("format.axl").exists());
    }

    fn assert_no_debris(broot: &Path) {
        for entry in fs::read_dir(broot).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            assert!(
                !name.contains(".tmp.") && !name.contains(".trash."),
                "leftover debris: {name}"
            );
        }
    }

    #[test]
    fn cold_extract_writes_full_tree_and_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let aspect_dir = extract_aspect_builtins(tmp.path(), "abc123", &sample_files()).unwrap();
        assert_full_tree(&aspect_dir);
        assert!(tmp.path().join("abc123").join(COMPLETE_MARKER).exists());
        assert_no_debris(tmp.path());
    }

    #[test]
    fn warm_call_with_marker_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        extract_aspect_builtins(tmp.path(), "abc123", &sample_files()).unwrap();
        let mtime_before = fs::metadata(tmp.path().join("abc123/aspect/format.axl"))
            .unwrap()
            .modified()
            .unwrap();
        let aspect_dir = extract_aspect_builtins(tmp.path(), "abc123", &sample_files()).unwrap();
        let mtime_after = fs::metadata(aspect_dir.join("format.axl"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(mtime_before, mtime_after);
    }

    #[test]
    fn partial_extraction_without_marker_is_repaired() {
        let tmp = tempfile::tempdir().unwrap();
        let stale_dir = tmp.path().join("abc123");
        let stale_aspect = stale_dir.join("aspect");
        fs::create_dir_all(stale_aspect.join("feature")).unwrap();
        fs::write(
            stale_aspect.join("feature/github_status_checks.axl"),
            b"stale partial content",
        )
        .unwrap();
        assert!(!stale_dir.join(COMPLETE_MARKER).exists());

        let aspect_dir = extract_aspect_builtins(tmp.path(), "abc123", &sample_files()).unwrap();
        assert_full_tree(&aspect_dir);
        assert!(tmp.path().join("abc123").join(COMPLETE_MARKER).exists());
        assert_eq!(
            fs::read(aspect_dir.join("feature/github_status_checks.axl")).unwrap(),
            b"load(\"../private/lib/artifacts.axl\", \"ArtifactsTrait\")\n"
        );
        assert_no_debris(tmp.path());
    }

    #[test]
    fn extraction_is_concurrency_safe() {
        use std::sync::Arc;
        use std::thread;

        let tmp = Arc::new(tempfile::tempdir().unwrap());
        let files = Arc::new(sample_files());

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let tmp = Arc::clone(&tmp);
                let files = Arc::clone(&files);
                thread::spawn(move || {
                    extract_aspect_builtins(tmp.path(), "abc123", &files).unwrap()
                })
            })
            .collect();
        for h in handles {
            assert_full_tree(&h.join().unwrap());
        }
        assert!(tmp.path().join("abc123").join(COMPLETE_MARKER).exists());
        assert_no_debris(tmp.path());
    }

    #[test]
    fn evict_stale_dir_skips_complete_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let final_dir = tmp.path().join("abc123");
        fs::create_dir_all(final_dir.join("aspect")).unwrap();
        fs::write(final_dir.join(COMPLETE_MARKER), "").unwrap();
        fs::write(final_dir.join("aspect/keepme"), b"x").unwrap();

        evict_stale_dir(&final_dir);

        assert!(final_dir.join("aspect/keepme").exists());
    }

    #[test]
    fn evict_stale_dir_removes_partial_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let final_dir = tmp.path().join("abc123");
        fs::create_dir_all(final_dir.join("aspect/feature")).unwrap();

        evict_stale_dir(&final_dir);

        assert!(!final_dir.exists());
        assert_no_debris(tmp.path());
    }

    #[test]
    fn evict_stale_dir_no_op_when_absent() {
        let tmp = tempfile::tempdir().unwrap();
        evict_stale_dir(&tmp.path().join("never-existed"));
    }

    /// Normalize a POSIX-ish path (resolve `.`/`..`, drop redundant `/`)
    /// without touching the filesystem. Used to resolve a relative load
    /// against the loading file's directory.
    fn norm(path: &str) -> String {
        let mut out: Vec<&str> = Vec::new();
        for seg in path.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    if matches!(out.last(), Some(&s) if s != "..") {
                        out.pop();
                    } else {
                        out.push("..");
                    }
                }
                s => out.push(s),
            }
        }
        out.join("/")
    }

    /// The loads a file makes, as the parser reads them: a `load(` in a
    /// docstring, a string, a comment or AXL source a test writes out is
    /// text, however its quotes are mixed or escaped.
    #[test]
    fn load_paths_come_from_the_parsed_file() {
        let src = r##""""Docs.

    load("@aspect//private/lib/doc.axl", "x")
"""

load("./real.axl", "y")

_PROBE = """
load("@aspect//private/lib/probe.axl", "z")
"""
_ONE_LINE = """load("@aspect//inline.axl")"""
_IN_STRING = ['"""', "'''"]  # as `bazel_ignores.axl` matches triple quotes
_ESCAPED = "\"\"\" load(\"@aspect//escaped.axl\")"
_MIXED = '""" load("@aspect//mixed.axl") """'
# load("@aspect//comment.axl") and a """ in a comment

load(
    "../multi.axl",
    "w",
)

def _after():
    return 1

load("./after.axl", "v")
"##;
        assert_eq!(
            load_paths("t.axl", src),
            vec!["./real.axl", "../multi.axl", "./after.axl"]
        );
    }

    /// Within the @aspect builtin tree, every load must use its canonical
    /// *form*, which encodes the public/private boundary in the path syntax:
    ///
    ///   - a load whose target resolves OUTSIDE `private/` (a public
    ///     task/facade or `feature/*`) is fully-qualified `@aspect//…`;
    ///   - a load whose target resolves UNDER `private/` is RELATIVE
    ///     (`./…` / `../…`) from the loading file.
    ///
    /// External namespaces (`@bazel//`, `@std//`, …) are always public and
    /// left as-is. This makes buildifier's canonical single-block sort group
    /// public (`@`-prefixed) loads above private (`.`-prefixed) ones with no
    /// manual blocks. The guard fails on any load written in the wrong form.
    ///
    /// The tree is read from a compile-time `include_dir!` embed rather than
    /// the filesystem so the test passes under Bazel's sandbox (where the
    /// cargo workspace layout isn't on disk).
    #[test]
    fn loads_use_canonical_public_private_form() {
        use include_dir::{Dir, include_dir};
        static ASPECT_DIR: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/builtins/aspect");

        let mut violations = Vec::new();
        for f in ASPECT_DIR.find("**/*.axl").unwrap() {
            let rel = f.path();
            let file_dir = rel
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let Some(contents) = f.as_file().and_then(|file| file.contents_utf8()) else {
                continue;
            };
            for path in load_paths(&rel.to_string_lossy(), contents) {
                let want = canonical_form(&path, &file_dir);
                if let Some(want) = want {
                    if want != path {
                        violations.push(format!(
                            "{}: load(\"{}\") should be load(\"{}\")",
                            rel.display(),
                            path,
                            want
                        ));
                    }
                }
            }
        }
        assert!(
            violations.is_empty(),
            "@aspect builtin loads must use canonical form (public → @aspect//…, \
             private → relative ./ or ../). Offenders:\n  {}",
            violations.join("\n  ")
        );
    }

    /// Every built-in theme that sets a `phase.<id>` icon sets one for every
    /// phase id a builtin declares, so no phase of a built-in task shows its
    /// stock emoji under it: the literal `name` of each `Phase(...)` call in
    /// the builtins (not one in a comment, or after a backtick in a
    /// docstring), the `build` and `test` phases `bazel_results.axl` names
    /// after its command, the setup phase's id and the runtime's `init`. A
    /// call whose `name` is no literal, or that has none, fails the test
    /// unless [`PHASE_SITES_WITHOUT_A_LITERAL_ID`] lists it with the reason
    /// it needs no icon of its own.
    #[test]
    fn themes_with_phase_icons_cover_every_builtin_phase() {
        use include_dir::{Dir, include_dir};
        static ASPECT_DIR: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/builtins/aspect");

        let mut ids =
            std::collections::BTreeSet::from(["init", "build", "test"].map(str::to_owned));
        let mut unknown = Vec::new();
        let mut allowed = std::collections::BTreeSet::new();
        for f in ASPECT_DIR.find("**/*.axl").unwrap() {
            let rel = f.path().to_string_lossy().to_string();
            let Some(contents) = f.as_file().and_then(|file| file.contents_utf8()) else {
                continue;
            };
            if rel.ends_with("_test.axl") {
                continue;
            }
            if let Some(setup) = contents.split("_SETUP_PHASE = \"").nth(1) {
                ids.insert(setup[..setup.find('"').unwrap()].to_owned());
            }
            for (at, _) in contents.match_indices("Phase(") {
                let before = contents[..at].chars().next_back();
                if before.is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '`') {
                    continue;
                }
                let line = &contents[contents[..at].rfind('\n').map_or(0, |n| n + 1)..at];
                if in_a_comment(line) {
                    continue;
                }
                let args = phase_call_args(&contents[at + "Phase(".len()..]);
                let name = args
                    .iter()
                    .find_map(|(k, v)| (k == "name").then_some(v.as_str()));
                let literal = name
                    .and_then(|v| v.strip_prefix('"')?.strip_suffix('"'))
                    .filter(|id| {
                        !id.is_empty()
                            && id
                                .chars()
                                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                    });
                if let Some(id) = literal {
                    ids.insert(id.to_owned());
                    continue;
                }
                let key = name.map_or_else(|| phase_call_text(&contents[at..]), str::to_owned);
                match PHASE_SITES_WITHOUT_A_LITERAL_ID
                    .iter()
                    .find(|(file, site, _)| *file == rel && *site == key)
                {
                    Some(entry) => {
                        allowed.insert(*entry);
                    }
                    None => unknown.push(match name {
                        Some(value) => format!("{rel}: name = {value}"),
                        None => format!("{rel}: Phase({key})"),
                    }),
                }
            }
        }
        assert!(
            unknown.is_empty(),
            "Phase(...) calls whose id the scan cannot read; give them a literal `name` or \
             list them in PHASE_SITES_WITHOUT_A_LITERAL_ID with a reason:\n  {}",
            unknown.join("\n  ")
        );
        let stale: Vec<_> = PHASE_SITES_WITHOUT_A_LITERAL_ID
            .iter()
            .filter(|entry| !allowed.contains(entry))
            .collect();
        assert!(
            stale.is_empty(),
            "PHASE_SITES_WITHOUT_A_LITERAL_ID entries no call matches: {stale:?}"
        );
        let mut checked = 0;
        for name in aspect_theme::builtin_names() {
            let theme = aspect_theme::Theme::builtin(name).unwrap();
            if !theme.icons.keys().any(|k| k.starts_with("phase.")) {
                continue;
            }
            checked += 1;
            let missing: Vec<&String> = ids
                .iter()
                .filter(|id| !theme.icons.contains_key(&format!("phase.{id}")))
                .collect();
            assert!(
                missing.is_empty(),
                "{name}.json sets phase icons but none for: {missing:?}"
            );
        }
        assert!(checked > 0, "no built-in theme sets a phase icon");
    }

    /// Whether `line`, the text of a line up to some point, has a `#` outside
    /// a string before that point, so the point is in a comment.
    fn in_a_comment(line: &str) -> bool {
        let mut quote = None::<char>;
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            match (quote, c) {
                (Some(_), '\\') => {
                    chars.next();
                }
                (Some(q), _) if c == q => quote = None,
                (Some(_), _) => {}
                (None, '"' | '\'') => quote = Some(c),
                (None, '#') => return true,
                _ => {}
            }
        }
        false
    }

    /// The `Phase(` calls the phase-icon coverage scan cannot read an id
    /// from, by file and their `name` argument as written (or the call's text
    /// when it has none), and why each needs no icon of its own.
    const PHASE_SITES_WITHOUT_A_LITERAL_ID: [(&str, &str, &str); 4] = [
        (
            "run.axl",
            "\"rebuild_%d\" % cycle[0]",
            "a `run --watch` rebuild, which keeps its declared emoji",
        ),
        (
            "delivery.axl",
            "phases.retry_phase_name(\"build\", attempt + 1)",
            "a retry of `build`, which takes `phase.build`'s icon through `retry_of`",
        ),
        (
            "private/lib/lifecycle.axl",
            "_SETUP_PHASE",
            "the setup phase, whose id `_SETUP_PHASE` the scan reads",
        ),
        (
            "private/lib/bazel_results.axl",
            "phase_id",
            "the command's phase (`build`, `test`, scanned by name), its retries and its \
             `--watch` reruns",
        ),
    ];

    /// `phase_call_args` reads a call's arguments however they are spaced,
    /// with strings and nested calls holding commas, parentheses and `=`,
    /// and comments, an apostrophe in one included, left out.
    #[test]
    fn phase_call_args_split_at_the_top_level() {
        let args = phase_call_args(
            "description = f(\"a, (b)\", c = 1),  # the phase's own (x\n name=\"step_2\", emoji = \"x)\", note = \"a \\\"q) b\" ) + rest",
        );
        assert_eq!(
            args,
            [
                ("description".to_owned(), r#"f("a, (b)", c = 1)"#.to_owned()),
                ("name".to_owned(), r#""step_2""#.to_owned()),
                ("emoji".to_owned(), r#""x)""#.to_owned()),
                ("note".to_owned(), r#""a \"q) b""#.to_owned()),
            ]
        );
    }

    /// The top-level `key = value` arguments of the call whose text starts
    /// right after its `(`, up to its matching `)`, strings (an escaped quote
    /// included) and nested calls kept whole, and `#` comments left out. An
    /// argument with no `=` is listed with an empty key.
    fn phase_call_args(text: &str) -> Vec<(String, String)> {
        let mut args = Vec::new();
        let mut current = String::new();
        let (mut depth, mut quote) = (0usize, None::<char>);
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            match (quote, c) {
                (Some(_), '\\') => {
                    current.push(c);
                    current.extend(chars.next());
                    continue;
                }
                (Some(q), _) if c == q => quote = None,
                (Some(_), _) => {}
                (None, '"' | '\'') => quote = Some(c),
                (None, '#') => {
                    for c in chars.by_ref() {
                        if c == '\n' {
                            current.push(c);
                            break;
                        }
                    }
                    continue;
                }
                (None, '(' | '[' | '{') => depth += 1,
                (None, ')' | ']' | '}') if depth == 0 => break,
                (None, ')' | ']' | '}') => depth -= 1,
                (None, ',') if depth == 0 => {
                    args.push(std::mem::take(&mut current));
                    continue;
                }
                _ => {}
            }
            current.push(c);
        }
        args.push(current);
        args.into_iter()
            .filter(|a| !a.trim().is_empty())
            .map(|a| match a.split_once('=') {
                Some((k, v)) => (k.trim().to_owned(), v.trim().to_owned()),
                None => (String::new(), a.trim().to_owned()),
            })
            .collect()
    }

    /// The text inside the call that starts `text` (`Phase(...)`), up to its
    /// first `)`.
    fn phase_call_text(text: &str) -> String {
        let inner = &text["Phase(".len()..];
        inner[..inner.find(')').unwrap_or(inner.len())].to_owned()
    }

    /// Printed text links to the docsite only through `aspect.build/go/<slug>`
    /// permalinks (`private/lib/links.axl`), which follow a page when it moves.
    /// A module docstring is never printed, so it may link a page directly.
    /// Covers the embedded AXL builtins only; the Rust sources keep their links
    /// in `axl_runtime::links`.
    #[test]
    fn printed_docs_links_use_go_permalinks() {
        use include_dir::{Dir, include_dir};
        static ASPECT_DIR: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/builtins/aspect");

        let mut violations = Vec::new();
        for f in ASPECT_DIR.find("**/*.axl").unwrap() {
            let Some(contents) = f.as_file().and_then(|file| file.contents_utf8()) else {
                continue;
            };
            let docstring_lines = contents
                .strip_prefix("\"\"\"")
                .and_then(|rest| rest.find("\"\"\""))
                .map_or(0, |end| contents[..end + 6].lines().count());
            for (n, line) in contents.lines().enumerate().skip(docstring_lines) {
                if line.contains("aspect.build/docs") {
                    violations.push(format!("{}:{}: {}", f.path().display(), n + 1, line.trim()));
                }
            }
        }
        assert!(
            violations.is_empty(),
            "link the docsite through an aspect.build/go/<slug> permalink from \
             private/lib/links.axl (add the slug to the site's docs.json first). Offenders:\n  {}",
            violations.join("\n  ")
        );
    }

    /// Resolve a load path to its module-relative target and return the
    /// canonical load string, or None for external namespaces (left as-is)
    /// or unparseable input.
    fn canonical_form(load_path: &str, file_dir: &str) -> Option<String> {
        let target = if let Some(sub) = load_path.strip_prefix("@aspect//") {
            norm(sub.trim_start_matches(':'))
        } else if load_path.starts_with('@') {
            return None; // external namespace
        } else {
            // relative: resolve against the loading file's dir
            let joined = if file_dir.is_empty() {
                load_path.to_string()
            } else {
                format!("{file_dir}/{load_path}")
            };
            norm(&joined)
        };
        let under_private = target == "private" || target.starts_with("private/");
        if !under_private {
            return Some(format!("@aspect//{target}"));
        }
        // relative form from file_dir to target
        Some(rel_from(file_dir, &target))
    }

    /// Compute a relative `./`/`../` path from `from_dir` to `to` (both
    /// module-relative, normalized). Mirrors posixpath.relpath + ensuring a
    /// leading `./` for same-or-descendant targets.
    fn rel_from(from_dir: &str, to: &str) -> String {
        let from: Vec<&str> = if from_dir.is_empty() {
            Vec::new()
        } else {
            from_dir.split('/').collect()
        };
        let to_parts: Vec<&str> = to.split('/').collect();
        let mut i = 0;
        while i < from.len() && i < to_parts.len() && from[i] == to_parts[i] {
            i += 1;
        }
        let mut rel: Vec<String> = Vec::new();
        for _ in i..from.len() {
            rel.push("..".to_string());
        }
        for seg in &to_parts[i..] {
            rel.push(seg.to_string());
        }
        let joined = rel.join("/");
        if joined.starts_with("..") {
            joined
        } else {
            format!("./{joined}")
        }
    }

    /// The module of every `load` in `contents`, read off the parsed file
    /// with the runtime's dialect, so only real loads count. Panics when the
    /// file does not parse.
    fn load_paths(path: &str, contents: &str) -> Vec<String> {
        let ast = starlark::syntax::AstModule::parse(
            path,
            contents.to_owned(),
            &axl_runtime::eval::api::dialect(),
        )
        .unwrap_or_else(|e| panic!("{path} does not parse: {e}"));
        ast.loads()
            .into_iter()
            .map(|load| load.module_id.to_owned())
            .collect()
    }
}
