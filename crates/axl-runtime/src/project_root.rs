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
//! Also whether a directory is a home ([`Homes`], [`is_env_home`]), whose
//! `.aspect/config.json` is a user's own, never a repository's.
//!
//! Synchronous on purpose: these are a handful of `stat`s up a path (and, for
//! the account's home, one password-database lookup), and the credential
//! helper runs before the CLI starts its async runtime.

use std::path::{Path, PathBuf};

use crate::module::AXL_MODULE_FILE;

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
/// `MODULE.aspect`, the home directory excepted, as the launcher excepts it:
/// the user-level `~/.aspect/version.axl` supplies config, never a root.
/// Falls back to the deepest Bazel workspace marker so a pure-Bazel monorepo
/// still resolves to a sane project anchor. `None` only when neither marker
/// exists anywhere in the ancestry.
pub fn find_aspect_root(start: &Path) -> Option<PathBuf> {
    find_aspect_root_with_home(start, dirs::home_dir().as_deref())
}

/// [`find_aspect_root`] with `home` the home directory it excepts, however
/// it is spelled ([`HomeDir`]).
pub fn find_aspect_root_with_home(start: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let home = HomeDir::of(home);
    find_ancestor_except(start, ASPECT_BOUNDARY_FILES, exists, &home)
        .or_else(|| find_ancestor_with_any(start, BAZEL_BOUNDARY_FILES, not_a_dir))
}

/// The home directory, as given (`$HOME` as written) and with its symbolic
/// links resolved, since a path walked up from the current directory spells
/// it physically: an ancestor that is either is home. Mirrored in the
/// launcher's `config.rs`, whose root finding must agree.
#[derive(Clone)]
struct HomeDir {
    given: Option<PathBuf>,
    resolved: Option<PathBuf>,
}

impl HomeDir {
    fn of(home: Option<&Path>) -> HomeDir {
        HomeDir {
            given: home.map(Path::to_path_buf),
            resolved: home.and_then(|h| std::fs::canonicalize(h).ok()),
        }
    }

    fn is(&self, dir: &Path) -> bool {
        self.given.as_deref() == Some(dir) || self.resolved.as_deref() == Some(dir)
    }
}

/// Whether `dir` is `$HOME`, as given or with its symbolic links resolved
/// ([`HomeDir`]).
pub fn is_env_home(dir: &Path) -> bool {
    HomeDir::of(dirs::home_dir().as_deref()).is(dir)
}

/// The home directories: `$HOME`, and the account's own from the password
/// database, which differs when `$HOME` is set elsewhere, with any folder a
/// test adds ([`account_homes`]). Each is matched as given or with its
/// symbolic links resolved ([`HomeDir`]). A home's `.aspect/config.json` is a
/// user's own, never a repository's, whatever root is found there.
#[derive(Clone)]
pub struct Homes {
    env: HomeDir,
    accounts: Vec<HomeDir>,
}

impl Homes {
    /// The process's: `$HOME` as it is now, and the account homes
    /// ([`account_homes`]), looked up once a process, as the first lookup
    /// can wait on a directory service for milliseconds. Where the lookup
    /// fails (no entry for the user), only `$HOME` and a test's folder are
    /// homes.
    pub fn of_process() -> Homes {
        static ACCOUNTS: std::sync::OnceLock<Vec<HomeDir>> = std::sync::OnceLock::new();
        Homes {
            env: HomeDir::of(dirs::home_dir().as_deref()),
            accounts: ACCOUNTS
                .get_or_init(|| {
                    account_homes(account_home(), std::env::var_os("ASPECT_TEST_ACCOUNT_HOME"))
                        .iter()
                        .map(|home| HomeDir::of(Some(home)))
                        .collect()
                })
                .clone(),
        }
    }

    /// `env` as `$HOME` and each of `accounts` as an account's home.
    pub fn of(env: Option<&Path>, accounts: &[&Path]) -> Homes {
        Homes {
            env: HomeDir::of(env),
            accounts: accounts
                .iter()
                .map(|home| HomeDir::of(Some(home)))
                .collect(),
        }
    }

    /// Whether `dir` is any home.
    pub fn is(&self, dir: &Path) -> bool {
        self.env.is(dir) || self.is_account(dir)
    }

    /// Whether `dir` is an account's home.
    pub fn is_account(&self, dir: &Path) -> bool {
        self.accounts.iter().any(|home| home.is(dir))
    }
}

/// The account homes: `real`, the password database's, and `test`, the
/// `ASPECT_TEST_ACCOUNT_HOME` folder a test adds to it, when set. The
/// test's folder never stands in for the real home, whose
/// `.aspect/config.json` stays a user's own with it set.
pub(crate) fn account_homes(
    real: Option<PathBuf>,
    test: Option<std::ffi::OsString>,
) -> Vec<PathBuf> {
    real.into_iter()
        .chain(test.filter(|home| !home.is_empty()).map(PathBuf::from))
        .collect()
}

/// The current user's home directory from the password database, whatever
/// `$HOME` says; `None` where the lookup fails.
#[cfg(unix)]
fn account_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut size = 16 * 1024;
    loop {
        let mut buf = vec![0 as libc::c_char; size];
        // SAFETY: an all-zero `passwd` is a valid value for `getpwuid_r` to fill.
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found = std::ptr::null_mut();
        // SAFETY: every pointer is to a live local, and `buf.len()` is its size.
        let status = unsafe {
            libc::getpwuid_r(
                libc::getuid(),
                &mut entry,
                buf.as_mut_ptr(),
                buf.len(),
                &mut found,
            )
        };
        if status == libc::ERANGE && size < 1024 * 1024 {
            size *= 4;
            continue;
        }
        if status != 0 || found.is_null() || entry.pw_dir.is_null() {
            return None;
        }
        // SAFETY: `pw_dir` points into `buf`, NUL-terminated by `getpwuid_r`.
        let dir = unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) };
        return Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())));
    }
}

#[cfg(not(unix))]
fn account_home() -> Option<PathBuf> {
    None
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
/// deepest Aspect marker, the home directory's excepted as for
/// [`find_aspect_root`], so a pure-Aspect workspace still resolves.
///
/// Diverges from [`find_aspect_root`] when both markers exist in the ancestry:
/// with `/proj/.aspect/version.axl` and `/proj/e2e/MODULE.bazel`, starting from
/// `/proj/e2e/sub/` puts the Aspect root at `/proj` and the Bazel root at
/// `/proj/e2e`.
pub fn find_bazel_root(start: &Path) -> Option<PathBuf> {
    find_bazel_root_with_home(start, dirs::home_dir().as_deref())
}

/// [`find_bazel_root`] with `home` the home directory its fallback to an
/// Aspect marker excepts, however it is spelled.
pub fn find_bazel_root_with_home(start: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let home = HomeDir::of(home);
    find_ancestor_with_any(start, BAZEL_BOUNDARY_FILES, not_a_dir)
        .or_else(|| find_ancestor_except(start, ASPECT_BOUNDARY_FILES, exists, &home))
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
    find_ancestor_except(start, markers, counts, &HomeDir::of(None))
}

/// [`find_ancestor_with_any`], the home directory `home` passed over.
fn find_ancestor_except(
    start: &Path,
    markers: &[&str],
    counts: fn(&Path) -> bool,
    home: &HomeDir,
) -> Option<PathBuf> {
    start
        .ancestors()
        .filter(|ancestor| !home.is(ancestor))
        .find(|ancestor| markers.iter().any(|marker| counts(&ancestor.join(marker))))
        .map(Path::to_path_buf)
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

    /// The home directory's `.aspect/version.axl` is config, not a root: a
    /// Bazel workspace under it is its own root, and a plain folder has none,
    /// whether home is given as the walk spells it or through a symbolic
    /// link; the Bazel root's fallback to an Aspect marker excepts it too.
    #[test]
    fn the_home_marker_is_no_root() {
        let (_tmp, home) = setup(&[".aspect/version.axl", "ws/MODULE.bazel", "plain/x"]);
        let ws = subdir(&home, "ws/sub");
        assert_eq!(
            find_aspect_root_with_home(&ws, Some(&home)),
            Some(home.join("ws"))
        );
        assert_eq!(
            find_aspect_root_with_home(&home.join("plain"), Some(&home)),
            None
        );
        assert_eq!(
            find_aspect_root_with_home(&home.join("plain"), None),
            Some(home.clone()),
            "a marker anywhere else counts"
        );
        let pure = subdir(&home, "pure");
        assert_eq!(
            find_bazel_root_with_home(&pure, Some(&home)),
            None,
            "the Bazel root's fallback excepts home too"
        );
        assert_eq!(find_bazel_root_with_home(&pure, None), Some(home.clone()));
        #[cfg(unix)]
        {
            let links = tempdir().unwrap();
            let link = links.path().join("home");
            std::os::unix::fs::symlink(&home, &link).unwrap();
            let physical = std::fs::canonicalize(&home).unwrap();
            // The current directory, as `getcwd` gives it, spells it
            // physically.
            assert_eq!(
                find_aspect_root_with_home(&physical.join("plain"), Some(&link)),
                None,
                "home given through a link"
            );
        }
    }

    /// Either home is a home, and neither a folder under one nor another
    /// folder is; the account's home is a home whatever `$HOME` says.
    #[test]
    fn homes_are_env_and_account() {
        let (_tmp, root) = setup(&[]);
        let env = subdir(&root, "scratch");
        let account = subdir(&root, "account");
        let homes = Homes::of(Some(&env), &[&account]);
        assert!(homes.is(&env));
        assert!(homes.is(&account), "the account's home under another $HOME");
        assert!(!homes.is(&account.join("plain")));
        assert!(!homes.is(&root));
        assert!(!Homes::of(None, &[]).is(&env));
    }

    /// A test's folder is an account home besides the real one, never in
    /// its place; an empty one is none.
    #[test]
    fn a_test_account_home_adds_to_the_real_one() {
        let (real, test) = (PathBuf::from("/real"), PathBuf::from("/test"));
        assert_eq!(
            account_homes(Some(real.clone()), Some(test.clone().into())),
            [real.clone(), test.clone()]
        );
        assert_eq!(account_homes(None, Some(test.clone().into())), [test]);
        assert_eq!(account_homes(Some(real.clone()), Some("".into())), [real]);
        assert_eq!(account_homes(None, None), Vec::<PathBuf>::new());
    }

    /// The process's account home is the password database's. Skipped
    /// where it has no entry for the test's user.
    #[test]
    fn the_process_account_home_is_a_home() {
        let Some(account) = account_home() else {
            return;
        };
        assert!(account.is_absolute(), "{account:?}");
        assert!(Homes::of_process().is_account(&account));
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
