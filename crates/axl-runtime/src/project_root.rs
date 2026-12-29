//! Where a project starts: the Aspect root, the Bazel workspace root, and the
//! git root, found by walking up from a directory looking for the file each is
//! marked by.
//!
//! One implementation, because more than one part of the CLI needs an answer and
//! they have to agree. The CLI resolves all three once at startup, hands them to
//! AXL as `ctx.std.env.aspect_root_dir()` / `.bazel_root_dir()` /
//! `.git_root_dir()`, and records the Aspect root for code with no evaluator to
//! read it from (`engine::store::resolved_aspect_root`). Walking again is for
//! the one process that resolves nothing at startup: the `aspect get` credential
//! helper, which Bazel spawns as a bare subprocess.
//!
//! Every walk for an Aspect marker passes over the home directories
//! ([`Homes`], from the `aspect_home` crate the launcher shares), whose
//! `.aspect` is a user's own: it marks no root, and its `config.json` is
//! never a repository's.
//!
//! Synchronous on purpose: these are a handful of `stat`s up a path (and, for
//! the account's home, one password-database lookup a process), and the
//! credential helper runs before the CLI starts its async runtime.

use std::path::{Path, PathBuf};

use crate::module::AXL_MODULE_FILE;

pub use aspect_home::{Homes, account_homes};

/// Conventional name of the `.aspect` directory under an Aspect project root.
pub const DOT_ASPECT_FOLDER: &str = ".aspect";

/// Markers identifying an Aspect project root.
const ASPECT_BOUNDARY_FILES: &[&str] = &[AXL_MODULE_FILE, ".aspect/version.axl"];

/// Markers identifying a Bazel workspace root (see
/// <https://bazel.build/external/overview#repository>). As Bazel's client
/// reads them, one counts only if it is not a directory, so a `tools/workspace/`
/// folder on a case-insensitive disk is no `WORKSPACE`.
pub const BAZEL_BOUNDARY_FILES: &[&str] = &[
    "MODULE.bazel",
    "MODULE.bazel.lock",
    "REPO.bazel",
    "WORKSPACE",
    "WORKSPACE.bazel",
];

/// Aspect project root for axl / config loading.
///
/// Deepest ancestor of `start` containing `.aspect/version.axl` or
/// `MODULE.aspect`, the home directories excepted ([`Homes::of_process`]),
/// as the launcher excepts them: a home's `.aspect/version.axl` supplies
/// config, never a root. Falls back to the deepest Bazel workspace marker so
/// a pure-Bazel monorepo still resolves to a sane project anchor. `None`
/// only when neither marker exists anywhere in the ancestry.
pub fn find_aspect_root(start: &Path) -> Option<PathBuf> {
    find_aspect_root_past(start, &Homes::of_process())
}

/// [`find_aspect_root`] with `homes` the home directories it excepts.
pub fn find_aspect_root_past(start: &Path, homes: &Homes) -> Option<PathBuf> {
    find_aspect_marker(start, homes)
        .or_else(|| find_ancestor_with_any(start, BAZEL_BOUNDARY_FILES, not_a_dir))
}

/// Whether `dir` is `$HOME`, as given or with its symbolic links resolved.
pub fn is_env_home(dir: &Path) -> bool {
    Homes::of_process().is_env(dir)
}

/// The Aspect project root of the current working directory, for a caller with
/// no directory of its own to start from.
pub fn aspect_root_from_cwd() -> Option<PathBuf> {
    find_aspect_root(&std::env::current_dir().ok()?)
}

/// Bazel workspace root for bazelrc discovery, `bazel info workspace`, and BES
/// output paths.
///
/// Deepest ancestor of `start` containing a Bazel marker, falling back to the
/// deepest Aspect marker, the home directories' excepted as for
/// [`find_aspect_root`], so a pure-Aspect workspace still resolves.
///
/// Diverges from [`find_aspect_root`] when both markers exist in the ancestry:
/// with `/proj/.aspect/version.axl` and `/proj/e2e/MODULE.bazel`, starting from
/// `/proj/e2e/sub/` puts the Aspect root at `/proj` and the Bazel root at
/// `/proj/e2e`.
pub fn find_bazel_root(start: &Path) -> Option<PathBuf> {
    find_bazel_root_past(start, &Homes::of_process())
}

/// [`find_bazel_root`] with `homes` the home directories its fallback to an
/// Aspect marker excepts.
pub fn find_bazel_root_past(start: &Path, homes: &Homes) -> Option<PathBuf> {
    find_ancestor_with_any(start, BAZEL_BOUNDARY_FILES, not_a_dir)
        .or_else(|| find_aspect_marker(start, homes))
}

/// Whether `dir` is a workspace's root: a Bazel marker (`MODULE.bazel`,
/// `WORKSPACE`, ...) or, with none above it, an Aspect one (`MODULE.aspect`,
/// `.aspect/version.axl`) found there, as [`find_bazel_root`] finds the root
/// it gives; outside any workspace that is only the current directory.
pub fn is_workspace_root(dir: &Path) -> bool {
    find_bazel_root(dir).as_deref() == Some(dir)
}

/// Whether `dir` is an Aspect workspace's root, as [`find_aspect_root`] finds
/// it: a marker of either kind there, none of the first kind above it.
/// False for a directory in no workspace at all, which the CLI then uses as
/// its root.
pub fn is_aspect_root(dir: &Path) -> bool {
    find_aspect_root(dir).as_deref() == Some(dir)
}

/// Git repository root — the directory holding the `.git` entry, which is a
/// directory in a normal clone and a file in a worktree. `None` outside a
/// repository.
pub fn find_git_root(start: &Path) -> Option<PathBuf> {
    find_ancestor_with_any(start, &[".git"], exists)
}

/// Whether `path` exists, as a file or a directory.
fn exists(path: &Path) -> bool {
    path.try_exists().unwrap_or(false)
}

/// Whether `path` exists and is not a directory, as Bazel's client tests a
/// workspace boundary file.
fn not_a_dir(path: &Path) -> bool {
    path.metadata().is_ok_and(|m| !m.is_dir())
}

/// The deepest ancestor of `start` (itself included) holding one of
/// `markers` that `counts`. A root found by a primary marker set is looked
/// for whole before a fallback set, so a shallower primary marker still beats
/// a deeper fallback one.
fn find_ancestor_with_any(
    start: &Path,
    markers: &[&str],
    counts: fn(&Path) -> bool,
) -> Option<PathBuf> {
    aspect_home::find_ancestor_past(start, |dir| has_any(dir, markers, counts), |_| false)
}

/// The deepest ancestor of `start` holding an Aspect marker that is none of
/// `homes`, which are asked only of a marked ancestor.
fn find_aspect_marker(start: &Path, homes: &Homes) -> Option<PathBuf> {
    aspect_home::find_ancestor_past(
        start,
        |dir| has_any(dir, ASPECT_BOUNDARY_FILES, exists),
        |dir| homes.is(dir),
    )
}

/// Whether `dir` holds one of `markers` that `counts`.
fn has_any(dir: &Path, markers: &[&str], counts: fn(&Path) -> bool) -> bool {
    markers.iter().any(|marker| counts(&dir.join(marker)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{TempDir, tempdir};

    /// A temp directory holding `layout`, each entry a path relative to its
    /// root, written empty. Returns the handle (kept alive for the test) and
    /// the root.
    fn setup(layout: &[&str]) -> (TempDir, PathBuf) {
        let tmp = tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        for rel in layout {
            let path = root.join(rel);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&path, "").unwrap();
        }
        (tmp, root)
    }

    fn subdir(root: &Path, rel: &str) -> PathBuf {
        let dir = root.join(rel);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Aspect marker outside, Bazel marker in a sub-workspace: the two roots
    /// diverge at exactly the boundary their consumers care about.
    #[test]
    fn aspect_and_bazel_roots_diverge_in_sub_workspace() {
        let (_tmp, root) = setup(&[".aspect/version.axl", "e2e/MODULE.bazel"]);
        let cwd = subdir(&root, "e2e/sub");

        assert_eq!(find_aspect_root(&cwd), Some(root.clone()));
        assert_eq!(find_bazel_root(&cwd), Some(root.join("e2e")));
    }

    /// A directory named like a boundary file marks no workspace, as Bazel's
    /// client reads it: a `tools/workspace/` folder is not a `WORKSPACE` on a
    /// case-insensitive disk.
    #[test]
    fn a_directory_named_like_a_marker_is_no_workspace() {
        let (_tmp, root) = setup(&["MODULE.bazel"]);
        for name in ["WORKSPACE", "workspace", "MODULE.bazel", "REPO.bazel"] {
            let tools = root.join("tools");
            std::fs::create_dir_all(tools.join(name)).unwrap();
            let cwd = subdir(&root, "tools/sub");
            assert_eq!(find_bazel_root(&cwd), Some(root.clone()), "{name}");
            std::fs::remove_dir_all(&tools).unwrap();
        }
    }

    /// Pure-Aspect workspace → both roots resolve to the Aspect marker.
    #[test]
    fn bazel_root_falls_back_to_aspect_marker() {
        let (_tmp, root) = setup(&[".aspect/version.axl"]);
        let cwd = subdir(&root, "sub");

        assert_eq!(find_aspect_root(&cwd), Some(root.clone()));
        assert_eq!(find_bazel_root(&cwd), Some(root));
    }

    /// A home directory's `.aspect/version.axl` is config, not a root: a
    /// Bazel workspace under it is its own root, and a plain folder has none,
    /// whether home is given as the walk spells it or through a symbolic
    /// link, and whether it is `$HOME` or an account's home under a `$HOME`
    /// set elsewhere; the Bazel root's fallback to an Aspect marker excepts
    /// it too.
    #[test]
    fn the_home_marker_is_no_root() {
        let (_tmp, home) = setup(&[".aspect/version.axl", "ws/MODULE.bazel", "plain/x"]);
        let ws = subdir(&home, "ws/sub");
        let scratch = subdir(&home, "../scratch");
        for (what, homes) in [
            ("$HOME", Homes::of(Some(&home), &[])),
            ("an account's home", Homes::of(Some(&scratch), &[&home])),
        ] {
            assert_eq!(
                find_aspect_root_past(&ws, &homes),
                Some(home.join("ws")),
                "{what}"
            );
            assert_eq!(
                find_aspect_root_past(&home.join("plain"), &homes),
                None,
                "{what}"
            );
            let pure = subdir(&home, "pure");
            assert_eq!(
                find_bazel_root_past(&pure, &homes),
                None,
                "{what}: the Bazel root's fallback excepts home too"
            );
        }
        assert_eq!(
            find_aspect_root_past(&home.join("plain"), &Homes::none()),
            Some(home.clone()),
            "a marker anywhere else counts"
        );
        assert_eq!(
            find_bazel_root_past(&home.join("pure"), &Homes::none()),
            Some(home.clone())
        );
        #[cfg(unix)]
        {
            let links = tempdir().unwrap();
            let link = links.path().join("home");
            std::os::unix::fs::symlink(&home, &link).unwrap();
            let physical = std::fs::canonicalize(&home).unwrap();
            // The current directory, as `getcwd` gives it, spells it
            // physically.
            for homes in [Homes::of(Some(&link), &[]), Homes::of(None, &[&link])] {
                assert_eq!(
                    find_aspect_root_past(&physical.join("plain"), &homes),
                    None,
                    "home given through a link"
                );
            }
        }
    }

    /// Pure-Bazel monorepo → both roots resolve to the Bazel marker.
    #[test]
    fn aspect_root_falls_back_to_bazel_marker() {
        let (_tmp, root) = setup(&["MODULE.bazel"]);
        let cwd = subdir(&root, "sub");

        assert_eq!(find_aspect_root(&cwd), Some(root.clone()));
        assert_eq!(find_bazel_root(&cwd), Some(root));
    }

    /// No markers anywhere → both roots are `None`; callers supply their own
    /// fallback (typically cwd).
    #[test]
    fn both_roots_are_none_when_no_markers() {
        let (_tmp, root) = setup(&[]);
        let cwd = subdir(&root, "sub");

        assert_eq!(find_aspect_root(&cwd), None);
        assert_eq!(find_bazel_root(&cwd), None);
    }

    /// `MODULE.aspect` is recognized as an Aspect marker.
    #[test]
    fn aspect_root_recognizes_module_aspect() {
        let (_tmp, root) = setup(&["MODULE.aspect"]);
        let cwd = subdir(&root, "sub");

        assert_eq!(find_aspect_root(&cwd), Some(root.clone()));
        assert_eq!(find_bazel_root(&cwd), Some(root));
    }

    /// Every documented Bazel marker is recognized — guards against silent
    /// drift in `BAZEL_BOUNDARY_FILES`.
    #[test]
    fn bazel_root_recognizes_every_marker() {
        for marker in BAZEL_BOUNDARY_FILES {
            let (_tmp, root) = setup(&[marker]);
            let cwd = subdir(&root, "sub");
            assert_eq!(find_bazel_root(&cwd), Some(root), "marker: {marker}");
        }
    }

    /// `.git` directory found by walking up from a subdirectory.
    #[test]
    fn git_root_found_from_subdirectory() {
        let (_tmp, root) = setup(&[]);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let cwd = subdir(&root, "a/b/c");

        assert_eq!(find_git_root(&cwd), Some(root));
    }

    /// `.git` file (git worktree) is recognized.
    #[test]
    fn git_root_recognizes_worktree_git_file() {
        let (_tmp, root) = setup(&[".git"]);
        let cwd = subdir(&root, "sub");

        assert_eq!(find_git_root(&cwd), Some(root));
    }

    /// Returns `None` when not inside any git repository.
    #[test]
    fn git_root_none_outside_repo() {
        let (_tmp, root) = setup(&[]);
        let cwd = subdir(&root, "sub");

        assert_eq!(find_git_root(&cwd), None);
    }

    /// The git root is the outermost ancestor holding `.git`, independent of
    /// where the Bazel and Aspect roots land.
    #[test]
    fn git_root_is_independent_of_bazel_and_aspect_roots() {
        let (_tmp, root) = setup(&[".git", "e2e/MODULE.bazel"]);
        let cwd = subdir(&root, "e2e/sub");

        assert_eq!(find_git_root(&cwd), Some(root.clone()));
        assert_eq!(find_bazel_root(&cwd), Some(root.join("e2e")));
    }

    /// The directory the caller passes counts as its own ancestor, so a marker
    /// sitting in it resolves there rather than above it.
    #[test]
    fn the_starting_directory_is_its_own_root() {
        let (_tmp, root) = setup(&[".aspect/version.axl"]);

        assert_eq!(find_aspect_root(&root), Some(root));
    }
}
