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
//! The extraction directory is named by [`tree_hashes`] of the embedded
//! tree, which is taken on every start. A debug build hashes the source tree
//! the same way, so either way [`Builtins::tree`] changes with any AXL file
//! of it.
//!
//! The task catalog (`task_catalog.json`, beside this file) records the tasks
//! of the builtin task files, so a run can evaluate only those it needs. It
//! is generated (`tools/gen_task_catalog.sh`), embedded, and checked by a
//! test that evaluates every builtin task file; [`task_catalog`] hands it out
//! only for the tree it was generated from.
//!
//! Extraction is crash-safe: writes go to a temp directory and are
//! published with an atomic `rename`, gated by a `.complete` marker
//! written last. See [`extract_aspect_builtins`] for the full protocol.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use axl_runtime::eval::TaskCatalog;

#[cfg(any(not(debug_assertions), feature = "bazel"))]
use include_dir::{Dir, DirEntry, include_dir};

#[cfg(any(not(debug_assertions), feature = "bazel"))]
static ASPECT_DIR: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/builtins/aspect");

/// The builtin module, ready to load.
pub struct Builtins {
    /// Each builtin module's name and root.
    pub roots: Vec<(String, PathBuf)>,
    /// The hash of the AXL files of the tree they were taken from
    /// ([`TreeHashes::axl`]).
    pub tree: String,
}

#[cfg(all(debug_assertions, not(feature = "bazel")))]
pub fn expand_builtins(_root_dir: PathBuf, _broot: PathBuf) -> std::io::Result<Builtins> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest_dir.join("src/builtins/aspect");
    let mut files = vec![];
    read_tree(&root, Path::new(""), &mut files)?;
    let files: Vec<(PathBuf, &[u8])> = files.iter().map(|(p, c)| (p.clone(), &c[..])).collect();
    Ok(Builtins {
        roots: vec![(
            axl_runtime::module::AXL_BUILTIN_MODULE_NAME.to_string(),
            root,
        )],
        tree: tree_hashes(&files).axl,
    })
}

/// Every file under `dir`, by its path relative to the tree's root (`rel`
/// being `dir`'s), with its contents.
#[cfg(all(debug_assertions, not(feature = "bazel")))]
fn read_tree(dir: &Path, rel: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let rel = rel.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            read_tree(&entry.path(), &rel, out)?;
        } else {
            out.push((rel, std::fs::read(entry.path())?));
        }
    }
    Ok(())
}

#[cfg(any(not(debug_assertions), feature = "bazel"))]
pub fn expand_builtins(_root_dir: PathBuf, broot: PathBuf) -> std::io::Result<Builtins> {
    let files: Vec<(PathBuf, &[u8])> = ASPECT_DIR
        .find("**/*")
        .unwrap()
        .filter_map(|entry| match entry {
            DirEntry::File(f) => Some((f.path().to_path_buf(), f.contents())),
            DirEntry::Dir(_) => None,
        })
        .collect();
    let hashes = tree_hashes(&files);
    let aspect_dir = extract_aspect_builtins(&broot, &hashes.all, &files)?;
    Ok(Builtins {
        roots: vec![(
            axl_runtime::module::AXL_BUILTIN_MODULE_NAME.to_string(),
            aspect_dir,
        )],
        tree: hashes.axl,
    })
}

/// The task catalog generated from the builtin tree; see the module docs.
const TASK_CATALOG: &[u8] = include_bytes!("task_catalog.json");

/// Where `tools/gen_task_catalog.sh` regenerates [`TASK_CATALOG`].
#[cfg(test)]
const TASK_CATALOG_PATH: &str = "src/builtins/task_catalog.json";

/// The embedded task catalog, when it describes the builtin tree `tree`
/// ([`Builtins::tree`]); `None` otherwise, as in a debug build whose AXL
/// was edited since, and when `ASPECT_TASK_CATALOG=off` asks every builtin
/// task file to be evaluated in phase 1.
pub fn task_catalog(tree: &str) -> Option<TaskCatalog> {
    if std::env::var_os("ASPECT_TASK_CATALOG").is_some_and(|v| v == "off") {
        return None;
    }
    TaskCatalog::from_json(TASK_CATALOG)
        .ok()
        .filter(|catalog| catalog.tree() == tree)
}

/// The builtin task files a repository's configs evaluated last time that
/// phase 1 had not, by `use_task` label: for its next run to evaluate in
/// phase 1, where their parse runs ahead on other threads, rather than defer
/// (`MultiPhaseEval::defer_tasks`). Kept at `path`, in the repository's part
/// of the CLI cache, for the builtin tree `tree`; a list kept for another
/// tree is no list. Only ever a hint: whichever way a file is evaluated, a
/// run sees the same tasks.
pub fn read_eager_task_files(path: &Path, tree: &str) -> HashSet<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashSet::new();
    };
    let mut lines = text.lines();
    if lines.next() != Some(tree) {
        return HashSet::new();
    }
    lines.map(str::to_owned).collect()
}

/// Keep `labels` at `path` for [`read_eager_task_files`], by a rename.
/// Best-effort: without it a run only defers more.
pub fn write_eager_task_files(path: &Path, tree: &str, labels: &HashSet<String>) {
    let mut sorted: Vec<&str> = labels.iter().map(String::as_str).collect();
    sorted.sort();
    let mut text = format!("{tree}\n");
    for label in sorted {
        text.push_str(label);
        text.push('\n');
    }
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
    if std::fs::write(&tmp, text).is_err() || std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// The hashes [`tree_hashes`] takes of a builtin tree.
struct TreeHashes {
    /// Of its AXL files (`.axl` and `MODULE.aspect`, what evaluation reads
    /// and every build embeds): what the task catalog is keyed by.
    axl: String,
    /// Of every file: what the extraction directory is named by.
    #[cfg_attr(all(debug_assertions, not(feature = "bazel")), allow(dead_code))]
    all: String,
}

/// Names for the tree `files` that change whenever a path or its contents
/// does: its AXL files' and all of its ([`TreeHashes`]), in one pass, the
/// files taken in path order so how they were listed does not matter.
///
/// std's SipHash rather than a cryptographic digest: this runs on every
/// start over a ~5 MB tree, where SHA-256 cost ~10ms. Nothing adversarial
/// picks the input. A different rustc hashing the same tree differently
/// costs one re-extraction, and the task catalog's test fails until it is
/// regenerated. Each field is hashed with its length, so moving bytes
/// between a path and the contents beside it changes the name.
fn tree_hashes(files: &[(PathBuf, &[u8])]) -> TreeHashes {
    use std::hash::{Hash, Hasher};
    let axl = |path: &Path| {
        path.extension()
            .is_some_and(|ext| ext == "axl" || ext == "aspect")
    };
    let mut sorted: Vec<&(PathBuf, &[u8])> = files.iter().collect();
    sorted.sort_by(|a, b| (!axl(&a.0), &a.0).cmp(&(!axl(&b.0), &b.0)));
    let mut hasher = std::hash::DefaultHasher::new();
    let mut axl_hash = None;
    for (path, contents) in sorted {
        if !axl(path) && axl_hash.is_none() {
            axl_hash = Some(hasher.finish());
        }
        path.as_os_str().as_encoded_bytes().hash(&mut hasher);
        contents.hash(&mut hasher);
    }
    let all = hasher.finish();
    TreeHashes {
        axl: format!("{:016x}", axl_hash.unwrap_or(all)),
        all: format!("{all:016x}"),
    }
}

/// Marker written into `{content_hash}/` after every file is flushed, the
/// hash being [`TreeHashes::all`].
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
    fn tree_hashes_are_stable_and_follow_the_tree() {
        let files = sample_files();
        let hashes = tree_hashes(&files);
        assert_eq!(hashes.axl, tree_hashes(&sample_files()).axl);
        assert_eq!(hashes.all, tree_hashes(&sample_files()).all);
        assert_eq!(hashes.axl.len(), 16);

        let mut reordered = sample_files();
        reordered.reverse();
        assert_eq!(tree_hashes(&reordered).axl, hashes.axl, "listing order");
        assert_eq!(tree_hashes(&reordered).all, hashes.all, "listing order");

        let mut edited = sample_files();
        edited[2].1 = b"format = task(summary = \"x\")\n";
        assert_ne!(tree_hashes(&edited).axl, hashes.axl);
        assert_ne!(tree_hashes(&edited).all, hashes.all);

        let mut renamed = sample_files();
        renamed[2].0 = PathBuf::from("fmt.axl");
        assert_ne!(tree_hashes(&renamed).axl, hashes.axl);

        let mut documented = sample_files();
        documented.push((PathBuf::from("DEVELOPMENT.md"), b"# notes\n"));
        assert_eq!(tree_hashes(&documented).axl, hashes.axl, "not AXL");
        assert_ne!(
            tree_hashes(&documented).all,
            hashes.all,
            "extracted all the same"
        );
    }

    #[test]
    fn tree_hashes_separate_a_path_from_its_contents() {
        let a = [(PathBuf::from("ab.axl"), b"c" as &[u8])];
        let b = [(PathBuf::from("a"), b"b.axlc" as &[u8])];
        assert_ne!(tree_hashes(&a).all, tree_hashes(&b).all);
    }

    #[test]
    fn eager_task_files_read_back_only_for_their_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".eager-task-files");
        assert!(read_eager_task_files(&path, "tree").is_empty(), "none kept");
        let labels: HashSet<String> = ["lint.axl", "build.axl"].map(str::to_owned).into();
        write_eager_task_files(&path, "tree", &labels);
        assert_eq!(read_eager_task_files(&path, "tree"), labels);
        assert!(
            read_eager_task_files(&path, "other").is_empty(),
            "kept for another tree"
        );
        assert_eq!(
            fs::read_dir(tmp.path()).unwrap().count(),
            1,
            "no temp file left"
        );
    }

    /// The catalog of the builtin tree, from evaluating every builtin task
    /// file as a run that defers nothing does.
    fn evaluated_catalog() -> TaskCatalog {
        use axl_runtime::eval::{Loader, ModuleEnv, MultiPhaseEval};
        use axl_runtime::module::{AXL_ROOT_MODULE_NAME, Mod, ModEvaluator};
        let tmp = tempfile::tempdir().unwrap();
        let builtins = expand_builtins(tmp.path().to_path_buf(), tmp.path().join("builtins"))
            .expect("builtins");
        let modules: Vec<Mod> = builtins
            .roots
            .iter()
            .map(|(name, root)| {
                ModEvaluator::new(root.clone())
                    .evaluate(name.clone(), root.clone())
                    .expect("builtin MODULE.aspect")
            })
            .collect();
        let root = Mod::new(
            tmp.path().to_path_buf(),
            AXL_ROOT_MODULE_NAME.to_string(),
            tmp.path().to_path_buf(),
        );
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _g = rt.enter();
        ModuleEnv::with(|env| -> anyhow::Result<TaskCatalog> {
            let loader = Loader::new(
                "test".to_string(),
                tmp.path().to_path_buf(),
                tmp.path().to_path_buf(),
                None,
                &modules,
            );
            let mut mpe = MultiPhaseEval::new(env, &loader);
            mpe.load_internal_tasks(false);
            let failures = mpe.eval(&[], &root, &modules);
            assert!(failures.is_empty(), "{failures:?}");
            Ok(mpe.task_catalog(builtins.tree.clone()))
        })
        .unwrap()
    }

    /// The embedded catalog is the one evaluating the builtin tree makes,
    /// tree hash included, so a run defers only against a catalog that
    /// shows the CLI what the files define. `UPDATE_GOLDEN=1` (what
    /// `tools/gen_task_catalog.sh` sets) writes it instead.
    #[test]
    fn the_task_catalog_is_what_the_builtin_tree_evaluates_to() {
        let evaluated = evaluated_catalog();
        if std::env::var_os("UPDATE_GOLDEN").is_some() {
            let manifest =
                std::env::var("CARGO_MANIFEST_DIR").expect("UPDATE_GOLDEN runs under cargo");
            let path = Path::new(&manifest).join(TASK_CATALOG_PATH);
            fs::write(&path, evaluated.to_json()).expect("write the task catalog");
            return;
        }
        let embedded = TaskCatalog::from_json(TASK_CATALOG).expect("the embedded catalog reads");
        assert!(
            embedded == evaluated,
            "{TASK_CATALOG_PATH} is out of date with the builtin tree; \
             regenerate it with tools/gen_task_catalog.sh"
        );
        assert_eq!(
            embedded.to_json().as_bytes(),
            TASK_CATALOG,
            "stored as generated"
        );
        assert!(task_catalog(evaluated.tree()).is_some());
    }

    #[test]
    fn another_tree_gets_no_catalog() {
        assert!(task_catalog("0000000000000000").is_none());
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
