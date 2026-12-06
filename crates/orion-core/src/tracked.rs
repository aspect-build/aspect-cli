//! The files git tracks, which `.gitignore` files never leave out: a
//! `.gitignore` applies only to files git does not track, as git itself reads
//! it, so the walk lists a tracked file its patterns ([`crate::gitignore`])
//! leave out, and the directories that lead to it.
//!
//! [`Tracked::start`] asks git on a thread of its own, so the walk lists
//! directories meanwhile: `git rev-parse --git-path index --show-toplevel`
//! for the index the answer comes from and the top of the work tree, then
//! `git ls-files -z --recurse-submodules` run in the repository root, which
//! names the files git tracks under it, relative to it, whether the root is
//! the top of the work tree or a directory below it, and those each
//! initialised submodule below it tracks, as a submodule's own `.gitignore`
//! applies only to what it does not track. The walk asks about an entry only
//! when its own patterns leave it out, so it lists exactly what they leave
//! out and git tracks; git's own ignore rules, which read
//! `.git/info/exclude` and `core.excludesFile` and can disagree with the
//! patterns (go-git's `dist*/**` leaves out the directory itself, git's only
//! what it holds), play no part. On a file system that ignores case, a
//! tracked path whose case differs from the file's on disk (`Env/A.go`
//! tracked, `env/a.go` on disk) does not match it, and the walk leaves the
//! file out.
//!
//! Git runs with the repository variables ([`GIT_ENV`]: `GIT_DIR`,
//! `GIT_INDEX_FILE`, `GIT_WORK_TREE` and the like) this process has only
//! when the run inherits them ([`crate::Options::inherit_git_env`]), as
//! `aspect configure` does: run from a git hook, it then reads the index
//! the hook commits. Otherwise git finds the repository from the root
//! alone, so a test or harness run from a hook reads its own fixture's
//! repository.
//!
//! The answer is empty, and the walk leaves out all its patterns match, when
//! the root is not in a work tree (no `.git` in it or a directory above it,
//! and no inherited `GIT_DIR`), when git is not installed, or when it fails;
//! the debug log says why. A repository that tracks no file the patterns
//! match has nothing to restore, so a git that cannot answer is not worth a
//! warning.
//!
//! A watch session asks again ([`Tracked::refresh`]) when an index changes,
//! by its size, times or inode, as a `git add -f` or `git rm --cached` of an
//! ignored file changes it: the repository's own, or that of a submodule its
//! `.gitmodules` (or a submodule's, below it) names, each found from the
//! submodule's `.git`; for a submodule not initialised yet, its `.git`,
//! which `git submodule update --init` makes. A stat each is all a cycle
//! costs.

use std::collections::{BTreeSet, HashSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;

/// The variables that pick the repository git reads, its index or its
/// configuration: those `git rev-parse --local-env-vars` names, which git
/// itself clears when it runs in a submodule, and those that steer how it
/// finds the repository from the working directory.
pub(crate) const GIT_ENV: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_DIR",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_INTERNAL_SUPER_PREFIX",
    "GIT_NAMESPACE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// What identifies a version of the index file: its size, modification and
/// status change times, and inode, which a rewrite (git writes a new file
/// and renames it into place) changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    ino: u64,
}

impl Stamp {
    fn of(path: &Path) -> Option<Stamp> {
        let m = std::fs::metadata(path).ok()?;
        Some(Stamp {
            len: m.len(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
            ino: m.ino(),
        })
    }
}

/// Git's answer: the files it tracks, relative to the repository root, and
/// the files whose change can change it. The paths are `git ls-files -z`'s
/// output as it came, sorted bytewise, so a directory's files are one run
/// of them: a large repository's answer costs its paths' bytes and eight
/// more each.
#[derive(Debug, Default)]
pub(crate) struct Answer {
    names: Vec<u8>,
    /// Where each path is in `names`, sorted by path.
    paths: Vec<(u32, u32)>,
    /// The index files, the repository's and its submodules', and the
    /// `.git` of each submodule not initialised, each as it was before git
    /// read the indexes; empty when the root is not in a work tree.
    stamps: Vec<(PathBuf, Option<Stamp>)>,
}

impl Answer {
    /// The answer of `git ls-files -z` output `names`, at most 4 GiB.
    fn new(names: Vec<u8>, stamps: Vec<(PathBuf, Option<Stamp>)>) -> Answer {
        let mut paths = Vec::new();
        let mut start = 0;
        for (i, &b) in names.iter().enumerate() {
            if b == 0 {
                if i > start {
                    paths.push((start as u32, i as u32));
                }
                start = i + 1;
            }
        }
        if start < names.len() {
            paths.push((start as u32, names.len() as u32));
        }
        let mut a = Answer {
            names,
            paths,
            stamps,
        };
        let mut paths = std::mem::take(&mut a.paths);
        paths.sort_by(|x, y| a.at(*x).cmp(a.at(*y)));
        paths.dedup_by(|x, y| a.at(*x) == a.at(*y));
        a.paths = paths;
        a
    }

    /// An answer tracking `files`, for tests.
    #[cfg(test)]
    pub(crate) fn of_files(files: &[&str]) -> Answer {
        Answer::new(files.join("\0").into_bytes(), Vec::new())
    }

    fn at(&self, (start, end): (u32, u32)) -> &[u8] {
        &self.names[start as usize..end as usize]
    }

    fn path(&self, i: usize) -> &[u8] {
        self.at(self.paths[i])
    }

    /// The index of the first path not before `p`.
    fn lower_bound(&self, p: &[u8]) -> usize {
        self.paths.partition_point(|&r| self.at(r) < p)
    }

    /// Whether git tracks `rel`, a path relative to the repository root, or,
    /// for a directory (`is_dir`), a file below it.
    fn keeps(&self, rel: &str, is_dir: bool) -> bool {
        if is_dir {
            let prefix = format!("{rel}/");
            let i = self.lower_bound(prefix.as_bytes());
            i < self.paths.len() && self.path(i).starts_with(prefix.as_bytes())
        } else {
            let i = self.lower_bound(rel.as_bytes());
            i < self.paths.len() && self.path(i) == rel.as_bytes()
        }
    }

    /// The tracked files of one answer and not the other, and each directory
    /// above one of them that holds a tracked file in one and not the other.
    fn differences(&self, other: &Answer) -> BTreeSet<String> {
        let (mut i, mut j) = (0, 0);
        let mut files = Vec::new();
        while i < self.paths.len() || j < other.paths.len() {
            let a = (i < self.paths.len()).then(|| self.path(i));
            let b = (j < other.paths.len()).then(|| other.path(j));
            match (a, b) {
                (Some(a), Some(b)) if a == b => {
                    i += 1;
                    j += 1;
                }
                (Some(a), Some(b)) if a < b => {
                    files.push(a);
                    i += 1;
                }
                (Some(a), None) => {
                    files.push(a);
                    i += 1;
                }
                (_, Some(b)) => {
                    files.push(b);
                    j += 1;
                }
                (None, None) => unreachable!("one list has paths left"),
            }
        }
        let mut out = BTreeSet::new();
        for f in files {
            let Ok(f) = std::str::from_utf8(f) else {
                continue;
            };
            let mut at = f;
            while let Some((d, _)) = at.rsplit_once('/') {
                if self.keeps(d, true) != other.keeps(d, true) {
                    out.insert(d.to_owned());
                }
                at = d;
            }
            out.insert(f.to_owned());
        }
        out
    }
}

/// The files git tracks in one repository, asked of git once and again on
/// [`Tracked::refresh`]; see the module docs.
#[derive(Debug)]
pub(crate) struct Tracked {
    root: PathBuf,
    /// Whether the walk honours `.gitignore` files; otherwise nothing is
    /// asked and the answer is empty.
    honoured: bool,
    /// Whether git runs with this process's [`GIT_ENV`] variables.
    inherit_env: bool,
    asking: Mutex<Option<JoinHandle<Answer>>>,
    answer: RwLock<Option<Arc<Answer>>>,
}

impl Tracked {
    /// Starts asking git about the repository at `root`, on a thread of its
    /// own, with this process's [`GIT_ENV`] variables when `inherit_env`.
    pub(crate) fn start(root: &Path, inherit_env: bool) -> Tracked {
        let at = root.to_path_buf();
        let asking = std::thread::Builder::new()
            .name("orion-git".into())
            .spawn(move || ask(&at, inherit_env))
            .map_err(|e| tracing::debug!("not asking git which files it tracks: {e}"))
            .ok();
        Tracked {
            root: root.to_path_buf(),
            honoured: true,
            inherit_env,
            answer: RwLock::new(asking.is_none().then(Arc::default)),
            asking: Mutex::new(asking),
        }
    }

    /// An answer `asking` gives, for a test that holds it back.
    #[cfg(test)]
    pub(crate) fn asking(root: &Path, asking: JoinHandle<Answer>) -> Tracked {
        Tracked {
            root: root.to_path_buf(),
            honoured: true,
            inherit_env: false,
            asking: Mutex::new(Some(asking)),
            answer: RwLock::new(None),
        }
    }

    /// An empty answer, for a walk that does not honour `.gitignore` files.
    pub(crate) fn none(root: &Path) -> Tracked {
        Tracked {
            root: root.to_path_buf(),
            honoured: false,
            inherit_env: false,
            asking: Mutex::new(None),
            answer: RwLock::new(Some(Arc::default())),
        }
    }

    /// Git's answer; `None` while git has not answered, unless `wait`, which
    /// waits for it.
    pub(crate) fn answer(&self, wait: bool) -> Option<Arc<Answer>> {
        if let Some(a) = self.answer.read().unwrap().as_ref() {
            return Some(a.clone());
        }
        let mut asking = self.asking.lock().unwrap();
        if let Some(a) = self.answer.read().unwrap().as_ref() {
            return Some(a.clone());
        }
        if !wait && asking.as_ref().is_some_and(|h| !h.is_finished()) {
            return None;
        }
        let answer = Arc::new(
            asking
                .take()
                .and_then(|h| h.join().ok())
                .unwrap_or_default(),
        );
        *self.answer.write().unwrap() = Some(answer.clone());
        Some(answer)
    }

    /// Whether git tracks `rel`, a path relative to the repository root, or,
    /// for a directory (`is_dir`), a file below it; `None` while git has not
    /// answered, unless `wait`.
    pub(crate) fn keeps(&self, rel: &str, is_dir: bool, wait: bool) -> Option<bool> {
        self.answer(wait).map(|a| a.keeps(rel, is_dir))
    }

    /// Whether an index, the repository's or a submodule's, changed since
    /// git's answer was read from it, or a submodule was initialised.
    pub(crate) fn index_changed(&self) -> bool {
        if !self.honoured {
            return false;
        }
        let a = self.answer(true).expect("waited");
        a.stamps.iter().any(|(p, s)| Stamp::of(p) != *s)
    }

    /// Asks git again when an index changed since its answer, and returns
    /// the paths, relative to the root, git tracks now and did not, or the
    /// other way round, with each directory above one that holds a tracked
    /// file now and did not, or the other way round; nothing when the index
    /// did not change.
    pub(crate) fn refresh(&self) -> Vec<String> {
        if !self.index_changed() {
            return Vec::new();
        }
        let old = self.answer(true).expect("waited");
        let new = Arc::new(ask(&self.root, self.inherit_env));
        *self.answer.write().unwrap() = Some(new.clone());
        old.differences(&new).into_iter().collect()
    }
}

/// A git command run in `dir`, with this process's [`GIT_ENV`] variables
/// only when `inherit_env`.
fn git_command(dir: &Path, inherit_env: bool) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir).stdin(Stdio::null());
    if !inherit_env {
        for v in GIT_ENV {
            cmd.env_remove(v);
        }
    }
    cmd
}

/// Asks git which files it tracks under `root`, with this process's
/// [`GIT_ENV`] variables when `inherit_env`; empty, with the reason in the
/// debug log, when it cannot say.
fn ask(root: &Path, inherit_env: bool) -> Answer {
    if !(inherit_env && std::env::var_os("GIT_DIR").is_some())
        && !root
            .ancestors()
            .any(|d| std::fs::symlink_metadata(d.join(".git")).is_ok())
    {
        return Answer::default();
    }
    let git = |dir: &Path, args: &[&str]| -> Option<Vec<u8>> {
        match git_command(dir, inherit_env).args(args).output() {
            Ok(out) if out.status.success() => Some(out.stdout),
            Ok(out) => {
                tracing::debug!(
                    "git {} in {} failed ({}): {}",
                    args.join(" "),
                    dir.display(),
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim_end()
                );
                None
            }
            Err(e) => {
                tracing::debug!("cannot run git in {}: {e}", dir.display());
                None
            }
        }
    };
    let Some(out) = git(
        root,
        &["rev-parse", "--git-path", "index", "--show-toplevel"],
    ) else {
        return Answer::default();
    };
    let mut lines = out.split(|&b| b == b'\n');
    let (Some(index), Some(top)) = (lines.next(), lines.next()) else {
        tracing::debug!("git rev-parse in {} named no index or top", root.display());
        return Answer::default();
    };
    let mut watched = vec![root.join(OsStr::from_bytes(index))];
    let top = Path::new(OsStr::from_bytes(top));
    let mut seen = HashSet::new();
    if let Some(id) = dir_id(top) {
        seen.insert(id);
    }
    submodules(&git, top, &mut seen, &mut watched);
    let stamps = watched
        .into_iter()
        .map(|p| {
            let s = Stamp::of(&p);
            (p, s)
        })
        .collect();
    let mut names = git(root, &["ls-files", "-z", "--recurse-submodules"]).unwrap_or_default();
    if u32::try_from(names.len()).is_err() {
        tracing::debug!(
            "git ls-files in {} named over 4 GiB of paths",
            root.display()
        );
        names.clear();
    }
    Answer::new(names, stamps)
}

/// A directory's device and inode, which tell it apart however it is named.
fn dir_id(dir: &Path) -> Option<(u64, u64)> {
    let m = std::fs::metadata(dir).ok()?;
    Some((m.dev(), m.ino()))
}

/// Adds to `watched`, for each submodule the `.gitmodules` of the work tree
/// at `top` names, and for theirs in turn, the file whose change can change
/// what git tracks there: an initialised submodule's index, or the `.git`
/// an uninitialised one gets when initialised. A path that is not relative
/// and below `top` is skipped, and a work tree in `seen` (by device and
/// inode) is not visited again, so a link back up ends the recursion. Git
/// recurses only into active submodules, so a change to an inactive one's
/// index asks again for the same answer.
fn submodules(
    git: &impl Fn(&Path, &[&str]) -> Option<Vec<u8>>,
    top: &Path,
    seen: &mut HashSet<(u64, u64)>,
    watched: &mut Vec<PathBuf>,
) {
    if !top.join(".gitmodules").is_file() {
        return;
    }
    let args = [
        "config",
        "-z",
        "--file",
        ".gitmodules",
        "--get-regexp",
        r"^submodule\..*\.path$",
    ];
    let Some(out) = git(top, &args) else {
        return;
    };
    for entry in out.split(|&b| b == 0) {
        let Some(at) = entry.iter().position(|&b| b == b'\n') else {
            continue;
        };
        let path = Path::new(OsStr::from_bytes(&entry[at + 1..]));
        if path.as_os_str().is_empty()
            || !path.components().all(|c| matches!(c, Component::Normal(_)))
        {
            continue;
        }
        let dir = top.join(path);
        match git_dir(&dir) {
            Some(git_dir) => {
                watched.push(git_dir.join("index"));
                if dir_id(&dir).is_some_and(|id| seen.insert(id)) {
                    submodules(git, &dir, seen, watched);
                }
            }
            None => watched.push(dir.join(".git")),
        }
    }
}

/// The git directory of the work tree at `dir`: its `.git` directory, or the
/// one its `.git` file names (`gitdir: <path>`, relative to `dir` or
/// absolute), as an initialised submodule's is; None when it has neither.
fn git_dir(dir: &Path) -> Option<PathBuf> {
    let dot_git = dir.join(".git");
    let m = std::fs::metadata(&dot_git).ok()?;
    if m.is_dir() {
        return Some(dot_git);
    }
    let text = std::fs::read(&dot_git).ok()?;
    let target = text.strip_prefix(b"gitdir: ")?.trim_ascii_end();
    Some(dir.join(OsStr::from_bytes(target)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_is_kept_when_a_tracked_file_is_below_it() {
        let a = Answer::of_files(&[
            "go/kube/t.go",
            "go/base/env/a.go",
            "go/base-x",
            "go/kube/t.go",
        ]);
        assert!(a.keeps("go/base/env/a.go", false));
        assert!(!a.keeps("go/base/env/a.go", true));
        assert!(a.keeps("go/base/env", true));
        assert!(a.keeps("go", true));
        assert!(!a.keeps("go/base/env", false));
        assert!(!a.keeps("go/base/env/b.go", false));
        assert!(!a.keeps("go/base-x", true));
        assert!(!a.keeps("go/bas", true));
        assert!(!Answer::default().keeps("go", true));
    }

    #[test]
    fn git_env_names_every_variable_git_clears_in_a_submodule() {
        let out = git_command(Path::new("."), false)
            .args(["rev-parse", "--local-env-vars"])
            .output()
            .expect("git runs");
        assert!(out.status.success(), "{out:?}");
        let local = String::from_utf8(out.stdout).unwrap();
        let missing: Vec<&str> = local.lines().filter(|v| !GIT_ENV.contains(v)).collect();
        assert!(missing.is_empty(), "{missing:?}");
    }

    #[test]
    fn git_runs_with_the_git_env_only_when_inherited() {
        let removed = |inherit: bool| -> Vec<String> {
            git_command(Path::new("."), inherit)
                .get_envs()
                .filter(|(_, v)| v.is_none())
                .map(|(k, _)| k.to_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(removed(false), GIT_ENV);
        assert!(removed(true).is_empty());
    }

    #[test]
    fn differences_name_the_files_and_the_directories_that_change() {
        let old = Answer::of_files(&["a/b/c.go", "a/x.go", "d/e.go"]);
        let new = Answer::of_files(&["a/b/c.go", "d/e.go", "d/f/g.go", "h/i/j.go"]);
        assert_eq!(
            old.differences(&new).into_iter().collect::<Vec<_>>(),
            ["a/x.go", "d/f", "d/f/g.go", "h", "h/i", "h/i/j.go"]
        );
        assert!(new.differences(&new).is_empty());
    }
}
