//! The directory walk: which directories a run visits and updates, what each
//! holds, and the walk's own directives, as Gazelle v2's `walk` package.
//!
//! A [`DirCache`] lists each directory once: its subdirectories and regular
//! files, minus what `.bazelignore`, `REPO.bazel`'s `ignore_directories`,
//! `exclude` and `.git` leave out, and when the run honours them, what
//! `.gitignore` files match ([`crate::gitignore`]) other than the files git
//! tracks and the directories that lead to them (the `tracked` module); in a
//! directory the patterns leave out, all else is left out, as git leaves it.
//! Git answers on a thread of its own while directories are listed; an entry
//! listed before it answers is decided when the walk gets the listing
//! ([`DirCache::get`]). Its BUILD file, parsed, with
//! `directive_file` directives expanded; and its [`WalkConfig`], its parent's
//! plus its own `build_file_name`, `generation_mode`, `exclude`, `follow` and
//! `ignore` directives. A symbolic link is followed only where `follow`
//! says; otherwise it counts as a file. A watch session keeps the cache
//! across cycles and drops what changed paths reach
//! ([`DirCache::invalidate`]); a listing listed again is a new [`DirInfo`],
//! so its identity tells a cycle whether the directory changed. Its first
//! cycle's listings record what they list in a [`Snapshot`]
//! ([`DirCache::record_into`]).
//!
//! [`walk`] visits directories in Gazelle's order, configuring each before
//! its subdirectories (pre-order) and recording a [`Visit`] for it after them
//! (post-order). Which directories are visited and updated follows the walk
//! mode, from `--recursive`, `--index` and the directories given:
//!
//! | mode | visits | updates |
//! | --- | --- | --- |
//! | visit all, update subdirectories | every directory | the given ones and below |
//! | visit all, update directories | every directory | the given ones |
//! | update subdirectories | the given ones and below, and their parents | the given ones and below |
//! | update directories | the given ones and their parents | the given ones |
//!
//! Under `generation_mode update_only`, a directory without a BUILD file
//! belongs to its parent's package: it gets no visit, and its files and
//! subdirectories are listed in the parent's, with their paths.
//!
//! [`bazel_build_files`] lists the BUILD files Bazel itself reads, whatever
//! the walk leaves out, for the run that switches a repository's globs to
//! the generator.
//!
//! A [`Walker`] keeps what it visited, so after the walk it can visit the
//! directories lazy indexing asks for ([`Walker::visit_rels`]), as Gazelle
//! v2's walk visits `RelsToVisit`: each with the unvisited directories above
//! it, configured from its parent and only indexed.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::directive;
use crate::errno::go_io_error;
use crate::failure::{self, Coded, Note};
use crate::gitignore::GitIgnore;
use crate::glob;
use crate::rule::{File, match_build_file};
use crate::snapshot::{Snapshot, may_follow};
use crate::tracked::Tracked;

/// What `.bazelignore` and `REPO.bazel` leave out of the walk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IgnoreFilter {
    /// Paths from `.bazelignore`.
    paths: BTreeSet<String>,
    /// Globs from `ignore_directories`.
    dir_globs: Vec<String>,
}

impl IgnoreFilter {
    /// Reads `.bazelignore` and `REPO.bazel` under `root`; problems go to
    /// `log`.
    pub fn load(root: &Path, log: &mut Vec<String>) -> IgnoreFilter {
        let mut f = IgnoreFilter::default();
        match std::fs::read_to_string(root.join(".bazelignore")) {
            Ok(text) => {
                for line in text.lines() {
                    let ignore = line.trim();
                    if ignore.is_empty() || ignore.starts_with('#') {
                        continue;
                    }
                    if ignore.contains(['*', '?', '[']) {
                        log.push(format!(
                            "the .bazelignore exclusion pattern must not be a glob {ignore}"
                        ));
                        continue;
                    }
                    f.paths.insert(clean(ignore));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => log.push(format!(
                "error loading .bazelignore: .bazelignore exists but couldn't be read: {e}"
            )),
        }
        match repo_ignore_directories(root, log) {
            Ok(globs) => f.dir_globs = globs,
            Err(e) => log.push(format!(
                "error loading REPO.bazel ignore_directories(): {e}"
            )),
        }
        f
    }

    fn is_dir_ignored(&self, p: &str) -> bool {
        self.paths.contains(p) || glob::matches_any(&self.dir_globs, p)
    }

    fn is_file_ignored(&self, p: &str) -> bool {
        self.paths.contains(p)
    }
}

/// A BUILD file Bazel reads, from [`bazel_build_files`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct BazelBuildFile {
    /// Its directory, relative to the root, as Bazel names the package.
    pub rel: String,
    /// `BUILD.bazel` or `BUILD`.
    pub name: &'static str,
    /// The file with every link resolved, which tells two packages that
    /// read one file through links apart from two files.
    pub real: PathBuf,
}

/// The BUILD files Bazel reads in the repository at `root`, sorted: in each
/// directory `ignored` does not leave out (`.bazelignore` and `REPO.bazel`),
/// its `BUILD.bazel`, else its `BUILD`, whichever is a regular file or a
/// link to one. A link to a directory is entered, as Bazel reads packages
/// through it, except one that would enter a directory already on the
/// path, which Bazel reports as an infinite symlink expansion, and one
/// into a Bazel output base (below a directory holding Bazel's
/// `DO_NOT_BUILD_HERE` marker). Bazel itself skips only links into its
/// execroot, which the convenience links `bazel-*` are, and reads packages
/// through a link to anywhere else in an output base, such as
/// `external/`; skipping the whole output base leaves those out too. That
/// is harmless: what Bazel keeps there is its own and rewritten by it, so
/// a `# keep` would not last, and no run regenerates such a package unless
/// `# gazelle:follow` names the link. Why a directory could not be listed
/// goes to `errors`.
pub fn bazel_build_files(
    root: &Path,
    ignored: &dyn Fn(&str) -> bool,
    errors: &mut Vec<String>,
) -> Vec<BazelBuildFile> {
    /// A directory to list: its path from the root, its path with links
    /// resolved, and the resolved directories each link on its path was
    /// taken from.
    struct Pending {
        rel: String,
        real: PathBuf,
        links_from: Arc<Vec<PathBuf>>,
    }
    let real_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let mut out = Vec::new();
    let mut pending = vec![Pending {
        rel: String::new(),
        real: real_root.clone(),
        links_from: Arc::default(),
    }];
    while let Some(Pending {
        rel,
        real,
        links_from,
    }) = pending.pop()
    {
        let dir = root.join(&rel);
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                errors.push(format!("{}: {e}", dir.display()));
                continue;
            }
        };
        let mut build_files = BTreeSet::new();
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    errors.push(format!("{}: {e}", dir.display()));
                    continue;
                }
            };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let sub = join(&rel, &name);
            match entry.file_type() {
                Ok(t) if t.is_dir() => {
                    if !ignored(&sub) {
                        pending.push(Pending {
                            rel: sub,
                            real: real.join(&name),
                            links_from: links_from.clone(),
                        });
                    }
                }
                Ok(t) if t.is_symlink() && entry.path().is_dir() => {
                    if ignored(&sub) {
                        continue;
                    }
                    let target = match entry.path().canonicalize() {
                        Ok(t) => t,
                        Err(e) => {
                            errors.push(format!("{}: {e}", entry.path().display()));
                            continue;
                        }
                    };
                    let cycle = std::iter::once(&real)
                        .chain(links_from.iter())
                        .any(|d| d.starts_with(&target));
                    if cycle || in_output_base(&target, &real_root) {
                        continue;
                    }
                    let mut from = (*links_from).clone();
                    from.push(real.clone());
                    pending.push(Pending {
                        rel: sub,
                        real: target,
                        links_from: Arc::new(from),
                    });
                }
                Ok(_) if name == "BUILD.bazel" || name == "BUILD" => {
                    if entry.path().is_file() {
                        build_files.insert(name);
                    }
                }
                Ok(_) => {}
                Err(e) => errors.push(format!("{}: {e}", entry.path().display())),
            }
        }
        if let Some(name) = ["BUILD.bazel", "BUILD"]
            .into_iter()
            .find(|n| build_files.contains(*n))
        {
            let path = real.join(name);
            out.push(BazelBuildFile {
                rel,
                name,
                real: path.canonicalize().unwrap_or(path),
            });
        }
    }
    out.sort();
    out
}

/// Whether `dir`, with its links resolved, is in a Bazel output base: it or
/// a directory above it, below the directories above `real_root`, holds the
/// `DO_NOT_BUILD_HERE` file Bazel writes at the top of every output base.
fn in_output_base(dir: &Path, real_root: &Path) -> bool {
    dir.ancestors()
        .take_while(|d| !real_root.starts_with(d))
        .any(|d| d.join("DO_NOT_BUILD_HERE").is_file())
}

/// The patterns of the first `ignore_directories([...])` in `REPO.bazel`.
fn repo_ignore_directories(root: &Path, log: &mut Vec<String>) -> Result<Vec<String>, String> {
    let path = root.join("REPO.bazel");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("REPO.bazel exists but couldn't be read: {e}")),
    };
    let f = starlark_cst::parse(&root.to_string_lossy(), &text)
        .map_err(|e| format!("failed to parse REPO.bazel: {e}"))?;
    let mut out = Vec::new();
    for stmt in &f.stmts {
        let Some(call) = stmt.as_call() else { continue };
        if call.x.as_ident() != Some("ignore_directories") {
            continue;
        }
        if call.list.len() != 1 {
            return Err("REPO.bazel ignore_directories() expects one argument".to_owned());
        }
        let starlark_cst::Expr::List(list) = &call.list[0] else {
            return Err(format!(
                "REPO.bazel ignore_directories() unexpected argument type: *build.{}Expr",
                call.list[0].kind_name()
            ));
        };
        for item in &list.list {
            if let Some(s) = crate::rule::string_value(item) {
                if glob::validate(&s).is_err() {
                    log.push(format!(
                        "the ignore_directories() pattern {s:?} is not valid: syntax error in pattern"
                    ));
                    continue;
                }
                out.push(s);
            }
        }
        break;
    }
    Ok(out)
}

/// `path.Clean` for a relative slash-separated path; `"."` becomes empty.
pub fn clean(p: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|l| *l != "..") {
                    parts.pop();
                } else if !p.starts_with('/') {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if p.starts_with('/') {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    }
}

/// `path.Join(a, b)` for slash-separated paths, empty for the root.
pub fn join(a: &str, b: &str) -> String {
    if a.is_empty() {
        let c = clean(b);
        return if c == "." { String::new() } else { c };
    }
    let c = clean(&format!("{a}/{b}"));
    if c == "." { String::new() } else { c }
}

/// The parent of `rel`, empty for a top-level directory.
pub fn parent(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(p, _)| p)
}

/// The walk's configuration of a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkConfig {
    /// `generation_mode update_only`: directories without a BUILD file belong
    /// to their parent's package.
    pub update_only: bool,
    ignore_filter: Arc<IgnoreFilter>,
    /// The `exclude` patterns without glob syntax, relative to the
    /// repository root, which match only themselves: one lookup matches
    /// them all, as in Gazelle. Shared with the parent's configuration
    /// until a directive adds one.
    literal_excludes: Arc<HashSet<String>>,
    /// The other `exclude` patterns.
    glob_excludes: Vec<String>,
    /// `ignore`: the directory is not updated.
    pub ignore: bool,
    /// `follow` globs.
    pub follow: Vec<String>,
    pub valid_build_file_names: Vec<String>,
    /// The `.gitignore` patterns in effect, when the walk honours them.
    pub gitignore: Option<GitIgnore>,
    /// Whether `.gitignore` patterns leave the directory out: it is listed
    /// for the files git tracks in it (the `tracked` module), and they leave
    /// out all else it holds, as git does.
    pub gitignored: bool,
}

impl WalkConfig {
    /// The repository root's starting configuration; with `gitignore`, the
    /// walk honours `.gitignore` files.
    pub fn root(
        root: &Path,
        excludes: &[String],
        build_file_names: &[String],
        gitignore: bool,
        log: &mut Vec<String>,
    ) -> WalkConfig {
        let mut wc = WalkConfig {
            update_only: false,
            ignore_filter: Arc::new(IgnoreFilter::load(root, log)),
            literal_excludes: Arc::default(),
            glob_excludes: Vec::new(),
            ignore: false,
            follow: Vec::new(),
            valid_build_file_names: build_file_names.to_vec(),
            gitignore: gitignore.then(GitIgnore::default),
            gitignored: false,
        };
        wc.add_excludes(excludes.to_vec());
        wc
    }

    /// Adds `exclude` patterns, as Gazelle's `addExcludes`: one without
    /// glob syntax or an escape matches by equality, so it goes in the set.
    fn add_excludes(&mut self, patterns: Vec<String>) {
        let mut literals: Option<HashSet<String>> = None;
        for p in patterns {
            if p.contains(['*', '?', '[', ']', '{', '}', '\\']) {
                self.glob_excludes.push(p);
            } else {
                literals
                    .get_or_insert_with(|| (*self.literal_excludes).clone())
                    .insert(p);
            }
        }
        if let Some(literals) = literals {
            self.literal_excludes = Arc::new(literals);
        }
    }

    /// Whether an `exclude` pattern matches `p`.
    fn is_excluded_by_pattern(&self, p: &str) -> bool {
        self.literal_excludes.contains(p) || glob::matches_any(&self.glob_excludes, p)
    }

    /// Whether `.gitignore` patterns leave out `p`, an entry of this
    /// directory, a directory when `is_dir`: one in effect matches it, or
    /// they leave out this directory.
    fn is_gitignored(&self, p: &str, is_dir: bool) -> bool {
        self.gitignore
            .as_ref()
            .is_some_and(|g| self.gitignored || g.excludes(p, is_dir))
    }

    /// Whether the walk leaves out directory `p`.
    pub fn is_excluded_dir(&self, p: &str) -> bool {
        p.rsplit('/').next() == Some(".git")
            || self.ignore_filter.is_dir_ignored(p)
            || self.is_excluded_by_pattern(p)
    }

    /// Whether `.bazelignore` or `REPO.bazel` leave out directory `p`, which
    /// Bazel itself then never reads: no package, and no `glob()` reaches
    /// it.
    pub fn bazel_ignores_dir(&self, p: &str) -> bool {
        self.ignore_filter.is_dir_ignored(p)
    }

    /// Whether the walk leaves out file `p`.
    pub fn is_excluded_file(&self, p: &str) -> bool {
        self.ignore_filter.is_file_ignored(p) || self.is_excluded_by_pattern(p)
    }

    fn should_follow(&self, p: &str) -> bool {
        glob::matches_any(&self.follow, p)
    }

    /// This configuration updated by the walk directives of `f`, the BUILD
    /// file of `rel`. Messages about a directive it refuses go to `log`,
    /// coded [`failure::INVALID_DIRECTIVE`]; an unknown generation mode is
    /// fatal.
    fn child(&self, rel: &str, f: Option<&File>, log: &mut Vec<Note>) -> Result<WalkConfig, Coded> {
        let refused = |text: String| Note {
            text,
            code: Some(failure::INVALID_DIRECTIVE),
            subject: Some(rel.to_owned()),
        };
        let mut wc = self.clone();
        wc.ignore = false;
        let Some(f) = f else { return Ok(wc) };
        let mut excludes = Vec::new();
        for d in &f.directives {
            match d.key.as_str() {
                "build_file_name" => {
                    wc.valid_build_file_names = d.value.split(',').map(str::to_owned).collect();
                }
                "generation_mode" => match d.value.trim() {
                    "update_only" => wc.update_only = true,
                    "create_and_update" => wc.update_only = false,
                    _ => {
                        return Err(Coded::new(
                            failure::INVALID_DIRECTIVE,
                            format!("unknown generation_mode {:?} in //{}", d.value, f.pkg),
                        ));
                    }
                },
                "exclude" => {
                    let p = join(rel, &d.value);
                    if glob::validate(&p).is_err() {
                        log.push(refused(format!(
                            "the exclusion pattern is not valid {p:?}: syntax error in pattern"
                        )));
                        continue;
                    }
                    excludes.push(p);
                }
                "follow" => {
                    let p = join(rel, &d.value);
                    if glob::validate(&p).is_err() {
                        log.push(refused(format!(
                            "the follow pattern is not valid {p:?}: syntax error in pattern"
                        )));
                        continue;
                    }
                    wc.follow.push(p);
                }
                "ignore" => {
                    if !d.value.is_empty() {
                        log.push(refused(format!(
                            "the ignore directive does not take any arguments. Did you mean to use gazelle:exclude instead? in //{} '# gazelle:ignore {}'",
                            f.pkg, d.value
                        )));
                    }
                    wc.ignore = true;
                }
                _ => {}
            }
        }
        wc.add_excludes(excludes);
        Ok(wc)
    }
}

/// The directives the walk reads.
pub const WALK_DIRECTIVES: &[&str] = &[
    "build_file_name",
    "directive_file",
    "generation_mode",
    "exclude",
    "follow",
    "ignore",
];

/// What a directory holds.
#[derive(Debug, Clone)]
pub struct DirInfo {
    /// Subdirectories the walk does not leave out.
    pub subdirs: Vec<String>,
    /// Regular files the walk does not leave out, symbolic links not followed
    /// included.
    pub regular_files: Vec<String>,
    /// Files rules of the BUILD file generate (`out`, `outs`).
    pub gen_files: Vec<String>,
    /// The BUILD file, or `None` when there is none or it does not load.
    pub file: Option<File>,
    /// The name of the BUILD file, by the names the `build_file_name`
    /// directive in effect allows, whether or not it loads; `None` when there
    /// is none. It stays when a one-shot run takes `file`
    /// ([`Walker::take_file`]).
    pub build_file_name: Option<String>,
    pub walk: Arc<WalkConfig>,
    /// The files outside the listing the entry read, relative to the
    /// repository root: the `directive_file`s its BUILD file names, and its
    /// `.gitignore` when the walk honours them.
    pub deps: Vec<String>,
    /// What listing it logged.
    pub log: Vec<Logged>,
    /// Whether the directory could be read when it was listed: callbacks
    /// look up directories that do not exist, which list as empty.
    pub exists: bool,
    /// Entries `.gitignore` patterns leave out, with whether each is a
    /// directory, listed before git said which files it tracks:
    /// [`DirCache::get`] adds those it tracks to `subdirs` and
    /// `regular_files`.
    undecided: Vec<(String, bool)>,
}

/// A message the walk reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Logged {
    /// A line logged, as Gazelle's `log.Printf` writes one to stderr.
    Log(String),
    /// A line printed to stdout and also logged, as aspect-gazelle's runner
    /// reports a `.gitignore` it cannot read.
    StdoutAndLog(String),
    /// A coded line logged ([`Note`]).
    Note(Note),
}

impl From<Note> for Logged {
    fn from(n: Note) -> Logged {
        match n.code {
            None => Logged::Log(n.text),
            Some(_) => Logged::Note(n),
        }
    }
}

/// Each listed directory's information and the errors listing it gave, by
/// repository-relative path.
type Entries = BTreeMap<String, (Arc<DirInfo>, Vec<Coded>)>;

/// Each directory's [`DirInfo`], listed once. Clones share their listings,
/// so callbacks on worker threads can list directories the walk has not
/// ([`DirCache::has_file`]).
///
/// [`DirCache::prefetch`] lists whole subtrees on several threads ahead of
/// the walk, which then finds each directory listed. What listing a
/// directory logs is kept with it ([`DirInfo::log`]) and goes to everyone
/// who gets it; the walk logs it the first time, so its messages come out as
/// they would without the prefetch.
#[derive(Clone)]
pub struct DirCache {
    root: PathBuf,
    profile: Arc<bazel_starlark::Profile>,
    root_walk: Arc<WalkConfig>,
    entries: Arc<Mutex<Entries>>,
    threads: usize,
    /// Where listings record what they list, while it is open and its
    /// session keeps it.
    snapshot: Arc<OnceLock<Weak<Snapshot>>>,
    /// The files git tracks, which the listings keep where `.gitignore`
    /// patterns leave them out.
    tracked: Arc<Tracked>,
}

impl DirCache {
    /// A cache for the repository at `root`, parsing BUILD files with
    /// `profile`. When `root_walk` honours `.gitignore` files, it starts
    /// asking git which files it tracks, which the listings keep where the
    /// patterns leave them out, with this process's `GIT_DIR`,
    /// `GIT_INDEX_FILE` and other repository variables when
    /// `inherit_git_env` (see [`crate::Options::inherit_git_env`]).
    pub fn new(
        root: &Path,
        root_walk: Arc<WalkConfig>,
        profile: impl bazel_starlark::IntoProfile,
        inherit_git_env: bool,
    ) -> DirCache {
        let tracked = if root_walk.gitignore.is_some() {
            Tracked::start(root, inherit_git_env)
        } else {
            Tracked::none(root)
        };
        DirCache {
            root: root.to_path_buf(),
            profile: profile.into_profile(),
            root_walk,
            entries: Arc::default(),
            threads: 1,
            snapshot: Arc::default(),
            tracked: Arc::new(tracked),
        }
    }

    /// This cache, keeping the tracked files `tracked` says.
    #[cfg(test)]
    fn with_tracked(mut self, tracked: Tracked) -> DirCache {
        self.tracked = Arc::new(tracked);
        self
    }

    /// Whether the walk lists `p`, an entry of a directory whose walk
    /// configuration is `walk`, a directory when `is_dir`. An entry
    /// `.gitignore` patterns leave out is listed when git tracks it, or a
    /// file below it; `None` when git has not said yet, unless `wait`.
    fn lists(&self, walk: &WalkConfig, p: &str, is_dir: bool, wait: bool) -> Option<bool> {
        let excluded = if is_dir {
            walk.is_excluded_dir(p)
        } else {
            walk.is_excluded_file(p)
        };
        if excluded {
            Some(false)
        } else if walk.is_gitignored(p, is_dir) {
            self.tracked.keeps(p, is_dir, wait)
        } else {
            Some(true)
        }
    }

    /// `info`, the listing of `rel`, with the entries it could not decide
    /// on that git tracks added; the cache holds it from now on.
    fn decide(&self, rel: &str, info: Arc<DirInfo>) -> Arc<DirInfo> {
        let keeps = |(name, is_dir): &(String, bool)| {
            self.tracked.keeps(&join(rel, name), *is_dir, true) == Some(true)
        };
        if !info.undecided.iter().any(keeps) {
            return info;
        }
        let mut decided = (*info).clone();
        let (kept, rest): (Vec<_>, Vec<_>) = decided.undecided.drain(..).partition(keeps);
        decided.undecided = rest;
        let snapshot = self.snapshot();
        for (name, is_dir) in kept {
            if is_dir {
                decided.subdirs.push(name);
            } else {
                if let Some(s) = &snapshot {
                    s.record_file(&self.root, &join(rel, &name));
                }
                decided.regular_files.push(name);
            }
        }
        decided.subdirs.sort();
        decided.regular_files.sort();
        let decided = Arc::new(decided);
        let mut entries = self.entries.lock().unwrap();
        match entries.get_mut(rel) {
            Some((cached, _)) if Arc::ptr_eq(cached, &info) => {
                *cached = decided.clone();
                decided
            }
            Some((cached, _)) => cached.clone(),
            None => decided,
        }
    }

    /// Asks git again which files it tracks when the index changed since it
    /// last answered. Returns the paths, relative to the root, whose
    /// listing that changes: each that git now tracks, or tracks a file
    /// below, and did not before, or the other way round, and that the
    /// `.gitignore` patterns leave out of its listed parent's listing. A
    /// listing the cache drops ([`DirCache::invalidate`]) is listed again
    /// with the new answer.
    pub fn refresh_tracked(&self) -> Vec<String> {
        let changed = self.tracked.refresh();
        if changed.is_empty() {
            return changed;
        }
        let entries = self.entries.lock().unwrap();
        changed
            .into_iter()
            .filter(|p| {
                entries.get(parent(p)).is_some_and(|(info, _)| {
                    info.walk.is_gitignored(p, true) || info.walk.is_gitignored(p, false)
                })
            })
            .collect()
    }

    /// Whether the git index changed since git last said which files it
    /// tracks.
    pub fn tracked_index_changed(&self) -> bool {
        self.tracked.index_changed()
    }

    /// Records what this cache and its clones list from now on in
    /// `snapshot`, while it is open and not dropped; a cache records into
    /// one snapshot at most, the first given.
    pub(crate) fn record_into(&self, snapshot: &Arc<Snapshot>) {
        let _ = self.snapshot.set(Arc::downgrade(snapshot));
    }

    /// The snapshot listings record in, while its session keeps it.
    fn snapshot(&self) -> Option<Arc<Snapshot>> {
        self.snapshot.get()?.upgrade()
    }

    /// Notes that the run is about to read `rel`, a file or directory
    /// relative to the repository root, maybe before listing it (see
    /// [`Snapshot::note_read`]).
    pub(crate) fn note_read(&self, rel: &str) {
        if let Some(s) = self.snapshot() {
            s.note_read(&join("", rel));
        }
    }

    /// This cache, prefetching with `threads` threads; with one, the default,
    /// [`DirCache::prefetch`] does nothing.
    pub fn with_threads(mut self, threads: usize) -> DirCache {
        self.threads = threads.max(1);
        self
    }

    /// Lists every directory under each of `roots` that the walk would reach
    /// from it (subdirectories it does not leave out), on up to the cache's
    /// threads, as many as the tree keeps busy ([`prefetch_worker`]), so the
    /// walk finds them listed. Each root's parents are listed first.
    /// A directory whose listing is fatal is left for the walk to list, and
    /// fail on, again.
    pub fn prefetch(&self, roots: &[String]) {
        if self.threads <= 1 {
            return;
        }
        let mut queue = Vec::new();
        for root in roots {
            let mut at = String::new();
            let mut reachable = self.prefetch_one("").is_some();
            for part in root.split('/').filter(|p| !p.is_empty()) {
                at = join(&at, part);
                reachable = reachable && self.prefetch_one(&at).is_some();
            }
            if reachable {
                queue.push(at);
            }
        }
        let state = Mutex::new(Prefetching {
            queue,
            busy: 0,
            started: 1,
        });
        let cond = std::sync::Condvar::new();
        std::thread::scope(|scope| {
            scope.spawn(|| prefetch_worker(self, &state, &cond, scope));
        });
    }

    /// Lists `rel`, whose parent is listed, unless it is: its subdirectories,
    /// or None when its listing is fatal.
    fn prefetch_one(&self, rel: &str) -> Option<Vec<String>> {
        let parent_walk = {
            let entries = self.entries.lock().unwrap();
            if let Some((info, _)) = entries.get(rel) {
                return Some(info.subdirs.clone());
            }
            if rel.is_empty() {
                self.root_walk.clone()
            } else {
                entries.get(parent(rel))?.0.walk.clone()
            }
        };
        let mut log = Vec::new();
        let (mut info, errs) = self.load(rel, &parent_walk, &mut log).ok()?;
        info.log = log;
        let subdirs = info.subdirs.clone();
        self.entries
            .lock()
            .unwrap()
            .entry(rel.to_owned())
            .or_insert_with(|| (Arc::new(info), errs));
        Some(subdirs)
    }

    /// Whether the walk lists the regular file `path`, relative to the
    /// repository root, as aspect-gazelle's `WalkHasPath` asks: each
    /// directory on the way, listed now if need be, has the next as a
    /// subdirectory the walk does not leave out, and the last lists the file.
    pub fn has_file(&self, path: &str) -> bool {
        let path = clean(path);
        if path == "." || path == ".." || path.starts_with("../") || path.starts_with('/') {
            return false;
        }
        let (dir, name) = match path.rsplit_once('/') {
            Some((d, n)) => (d, n),
            None => ("", path.as_str()),
        };
        self.listing(dir, false)
            .is_some_and(|info| info.regular_files.iter().any(|f| f == name))
    }

    /// Directory `rel`, relative to the repository root, as the walk lists
    /// it, when each directory on the way, listed now if need be, has the
    /// next as a subdirectory the walk does not leave out; `None` otherwise.
    /// Unless `ignore_errors`, also `None` when listing it or a directory
    /// above it hit an error (a BUILD file that cannot be read or parsed),
    /// as Gazelle's `GetDirInfo` fails.
    pub fn listing(&self, rel: &str, ignore_errors: bool) -> Option<Arc<DirInfo>> {
        let rel = clean(rel);
        if rel == ".." || rel.starts_with("../") || rel.starts_with('/') {
            return None;
        }
        let listed = |at: &str| match self.get(at, &mut Vec::new()) {
            Ok((info, errs)) if ignore_errors || errs.is_empty() => Some(info),
            _ => None,
        };
        let mut info = listed("")?;
        if rel == "." {
            return Some(info);
        }
        let mut at = String::new();
        for part in rel.split('/') {
            if !info.subdirs.iter().any(|d| d == part) {
                return None;
            }
            at = join(&at, part);
            info = listed(&at)?;
        }
        Some(info)
    }

    /// The directory `rel` and the errors listing it hit; its parent must have
    /// been listed. `log` gets what listing it logged, whether it is listed
    /// now or was before; an unknown generation mode is fatal. Entries a
    /// listing made before git answered could not decide on are decided
    /// here, waiting for git.
    pub fn get(
        &self,
        rel: &str,
        log: &mut Vec<Logged>,
    ) -> Result<(Arc<DirInfo>, Vec<Coded>), Coded> {
        let parent_walk = {
            let entries = self.entries.lock().unwrap();
            if let Some((info, errs)) = entries.get(rel) {
                log.extend(info.log.iter().cloned());
                let (info, errs) = (info.clone(), errs.clone());
                drop(entries);
                return Ok((self.decide(rel, info), errs));
            }
            if rel.is_empty() {
                self.root_walk.clone()
            } else {
                entries
                    .get(parent(rel))
                    .map(|(i, _)| i.walk.clone())
                    .unwrap_or_else(|| self.root_walk.clone())
            }
        };
        let mut logged = Vec::new();
        let (mut info, errs) = self.load(rel, &parent_walk, &mut logged)?;
        info.log = logged;
        let (info, errs) = self
            .entries
            .lock()
            .unwrap()
            .entry(rel.to_owned())
            .or_insert_with(|| (Arc::new(info), errs))
            .clone();
        log.extend(info.log.iter().cloned());
        Ok((self.decide(rel, info), errs))
    }

    /// Drops what the cache knows of the paths `changed`, relative to the
    /// repository root, files or directories, existing or not: the listing
    /// of each path's directory, the path's own and those below it, and the
    /// listings of the directories whose BUILD files read it as a
    /// `directive_file`. A dropped directory its parent still lists is listed
    /// again at once; when its walk configuration changed, which the
    /// directories below it inherit, their listings are dropped too. Returns
    /// the directories whose walk configuration changed, parents first.
    pub fn invalidate(&self, changed: &[String]) -> Vec<String> {
        let mut dirs: BTreeSet<String> = BTreeSet::new();
        {
            let mut entries = self.entries.lock().unwrap();
            for c in changed {
                let c = join("", c);
                if c.is_empty() {
                    entries.clear();
                    return Vec::new();
                }
                dirs.insert(parent(&c).to_owned());
                remove_tree(&mut entries, &c);
                for (rel, (info, _)) in entries.iter() {
                    if info.deps.contains(&c) {
                        dirs.insert(rel.clone());
                    }
                }
            }
        }
        let mut order: Vec<String> = dirs.into_iter().collect();
        order.sort_by_key(|d| (d.split('/').filter(|p| !p.is_empty()).count(), d.clone()));
        let mut walk_changed = Vec::new();
        for d in order {
            let old = {
                let mut entries = self.entries.lock().unwrap();
                let old = entries.remove(&d);
                let listed = d.is_empty()
                    || entries
                        .get(parent(&d))
                        .is_some_and(|(p, _)| p.subdirs.iter().any(|s| join(parent(&d), s) == d));
                if !listed {
                    remove_tree(&mut entries, &d);
                    continue;
                }
                old
            };
            let Some((old, _)) = old else { continue };
            let same = self
                .get(&d, &mut Vec::new())
                .is_ok_and(|(new, _)| new.walk == old.walk);
            if !same {
                let mut entries = self.entries.lock().unwrap();
                let kept = entries.remove(&d);
                remove_tree(&mut entries, &d);
                if let Some(kept) = kept {
                    entries.insert(d.clone(), kept);
                }
                walk_changed.push(d);
            }
        }
        walk_changed
    }

    /// The paths, relative to the repository root, that may have changed at
    /// or after `since` among what the listed directories hold, judged by
    /// status change time (`ctime`, which no tool sets back) alone, taking a
    /// time as at or after `since` when within
    /// [`crate::watch::RESCAN_MARGIN`] before it, or
    /// [`crate::watch::COARSE_MARGIN`] when in whole seconds, as a file
    /// system's stamp can fall that far behind the change: each listed
    /// directory that is gone, or that did not exist when listed and does
    /// now; in each listed directory changed since, the
    /// entries the walk would list now that it does not, those it lists
    /// that are gone, and, when the walk honours `.gitignore` files, a
    /// `.gitignore` it has not read, which it reads even when a `.gitignore`
    /// above leaves it out; and each listed file, and each `directive_file`
    /// a listed BUILD file reads or `.gitignore` the walk read, changed
    /// since. Reads no file; directories
    /// not listed (excluded, or not visited yet) are not looked at. Lists on
    /// the cache's threads.
    pub fn changed_since(&self, since: std::time::SystemTime) -> Vec<String> {
        let listed: Vec<(String, Arc<DirInfo>)> = self
            .entries
            .lock()
            .unwrap()
            .iter()
            .map(|(rel, (info, _))| (rel.clone(), info.clone()))
            .collect();
        let threads = self.threads.max(1).min(listed.len().max(1));
        let chunk = listed.len().div_ceil(threads).max(1);
        let mut out: Vec<String> = std::thread::scope(|s| {
            let handles: Vec<_> = listed
                .chunks(chunk)
                .map(|part| {
                    s.spawn(move || {
                        let mut found = Vec::new();
                        for (rel, info) in part {
                            self.dir_changed_since(rel, info, since, &mut found);
                        }
                        found
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().expect("a rescan thread panicked"))
                .collect()
        });
        out.sort();
        out.dedup();
        out
    }

    /// [`DirCache::changed_since`] for the listed directory `rel`.
    fn dir_changed_since(
        &self,
        rel: &str,
        info: &DirInfo,
        since: std::time::SystemTime,
        found: &mut Vec<String>,
    ) {
        let dir = self.root.join(rel);
        let changed = match (info.exists, changed_at(&dir)) {
            (false, None) => return,
            (true, Some(t)) => t,
            (_, _) => {
                if !rel.is_empty() {
                    found.push(rel.to_owned());
                }
                return;
            }
        };
        if may_follow(changed, since) && !info.walk.is_excluded_dir(rel) {
            let mut now = BTreeSet::new();
            if let Ok(rd) = std::fs::read_dir(&dir) {
                for e in rd.flatten() {
                    let (Ok(name), Ok(ty)) = (e.file_name().into_string(), e.file_type()) else {
                        continue;
                    };
                    let entry_rel = join(rel, &name);
                    if name == ".gitignore"
                        && info.walk.gitignore.is_some()
                        && !info.deps.contains(&entry_rel)
                    {
                        found.push(entry_rel.clone());
                    }
                    let is_dir = if ty.is_symlink() && info.walk.should_follow(&entry_rel) {
                        std::fs::metadata(dir.join(&name)).is_ok_and(|m| m.is_dir())
                    } else {
                        ty.is_dir()
                    };
                    if self.lists(&info.walk, &entry_rel, is_dir, true) == Some(true) {
                        now.insert(name);
                    }
                }
            }
            let kept = info.undecided.iter().filter(|(name, is_dir)| {
                self.tracked.keeps(&join(rel, name), *is_dir, true) == Some(true)
            });
            let before: BTreeSet<&String> = info
                .subdirs
                .iter()
                .chain(&info.regular_files)
                .chain(kept.map(|(name, _)| name))
                .collect();
            for name in &now {
                if !before.contains(name) {
                    found.push(join(rel, name));
                }
            }
            for name in before {
                if !now.contains(name) {
                    found.push(join(rel, name));
                }
            }
        }
        for name in &info.regular_files {
            if changed_at(&dir.join(name)).is_some_and(|t| may_follow(t, since)) {
                found.push(join(rel, name));
            }
        }
        for dep in &info.deps {
            if changed_at(&self.root.join(dep)).is_none_or(|t| may_follow(t, since)) {
                found.push(dep.clone());
            }
        }
    }

    fn load(
        &self,
        rel: &str,
        parent_walk: &WalkConfig,
        log: &mut Vec<Logged>,
    ) -> Result<(DirInfo, Vec<Coded>), Coded> {
        let mut errs = Vec::new();
        let dir = self.root.join(rel);
        let mut entries: Vec<(String, std::fs::FileType)> = Vec::new();
        let mut exists = false;
        match std::fs::read_dir(&dir) {
            Ok(rd) => {
                exists = true;
                for e in rd.flatten() {
                    if let (Ok(name), Ok(ty)) = (e.file_name().into_string(), e.file_type()) {
                        entries.push((name, ty));
                    }
                }
            }
            Err(e) => errs.push(
                Coded::new(
                    failure::UNREADABLE_DIR,
                    format!("open {}: {}", dir.display(), go_io_error(&e)),
                )
                .about(rel),
            ),
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));

        let listing: Vec<(String, bool)> = entries
            .iter()
            .map(|(n, t)| (n.clone(), t.is_dir()))
            .collect();
        let snapshot = self.snapshot();
        if let Some(s) = &snapshot
            && exists
        {
            s.record_dir(&self.root, rel, &listing);
        }
        let mut file = None;
        let found = match_build_file(&dir, &parent_walk.valid_build_file_names, &listing);
        let build_file_name = found
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned());
        if let Some(path) = found {
            if let (Some(s), Some(name)) = (&snapshot, &build_file_name) {
                s.record_file(&self.root, &join(rel, name));
            }
            match File::load(&path, rel, &self.profile) {
                Ok(f) => file = Some(f),
                Err(e) => errs.push(Coded::new(failure::BUILD_FILE, e.to_string()).about(rel)),
            }
        }
        let mut deps = Vec::new();
        if let Some(f) = &mut file
            && let Err(e) =
                expand_directive_files(f, &self.root, &mut deps, &|dep| self.note_read(dep))
        {
            errs.push(Coded::new(failure::DIRECTIVE_FILE, e).about(rel));
        }
        let mut child_log = Vec::new();
        let child = parent_walk.child(rel, file.as_ref(), &mut child_log);
        log.extend(child_log.into_iter().map(Logged::from));
        let mut walk = child?;
        walk.gitignored = !rel.is_empty() && parent_walk.is_gitignored(rel, true);
        if let Some(g) = &walk.gitignore
            && listing.iter().any(|(n, _)| n == ".gitignore")
        {
            let path = join(rel, ".gitignore");
            if let Some(s) = &snapshot {
                s.record_file(&self.root, &path);
            }
            match read_gitignore(&dir.join(".gitignore"), &path) {
                Ok(text) => {
                    walk.gitignore = Some(g.with_file(rel, &String::from_utf8_lossy(&text)));
                }
                Err(line) => log.push(Logged::StdoutAndLog(line)),
            }
            deps.push(path);
        }
        if walk.is_excluded_dir(rel) {
            entries.clear();
        }
        let mut subdirs = Vec::new();
        let mut regular_files = Vec::new();
        let mut undecided = Vec::new();
        for (name, ty) in entries {
            let entry_rel = join(rel, &name);
            let is_dir = if ty.is_symlink() && walk.should_follow(&entry_rel) {
                std::fs::metadata(dir.join(&name)).is_ok_and(|m| m.is_dir())
            } else {
                ty.is_dir()
            };
            match self.lists(&walk, &entry_rel, is_dir, false) {
                None => undecided.push((name, is_dir)),
                Some(false) => {}
                Some(true) if is_dir => subdirs.push(name),
                Some(true) => {
                    if let Some(s) = &snapshot {
                        s.record_file(&self.root, &entry_rel);
                    }
                    regular_files.push(name);
                }
            }
        }
        let gen_files = gen_files(&walk, file.as_ref());
        Ok((
            DirInfo {
                subdirs,
                regular_files,
                gen_files,
                file,
                build_file_name,
                walk: Arc::new(walk),
                deps,
                log: Vec::new(),
                exists,
                undecided,
            },
            errs,
        ))
    }
}

/// Removes the entry of `rel` and those below it.
fn remove_tree(entries: &mut Entries, rel: &str) {
    entries.remove(rel);
    let below: Vec<String> = if rel.is_empty() {
        entries.keys().cloned().collect()
    } else {
        entries
            .range(format!("{rel}/")..format!("{rel}0"))
            .map(|(k, _)| k.clone())
            .collect()
    };
    for k in below {
        entries.remove(&k);
    }
}

/// The directories [`DirCache::prefetch`] has yet to list, how many are being
/// listed, and how many threads list them.
struct Prefetching {
    queue: Vec<String>,
    busy: usize,
    started: usize,
}

/// Lists directories of the queue until none is left and none is being
/// listed, queueing their subdirectories. A thread starts another while the
/// queue holds more than [`crate::pool::JOBS_PER_THREAD`] directories for
/// each thread started, up to the cache's threads, so a small tree is
/// listed on few threads.
fn prefetch_worker<'scope, 'env: 'scope>(
    cache: &'env DirCache,
    state: &'env Mutex<Prefetching>,
    cond: &'env std::sync::Condvar,
    scope: &'scope std::thread::Scope<'scope, 'env>,
) {
    loop {
        let rel = {
            let mut st = state.lock().unwrap();
            loop {
                if let Some(rel) = st.queue.pop() {
                    st.busy += 1;
                    break rel;
                }
                if st.busy == 0 {
                    return;
                }
                st = cond.wait(st).unwrap();
            }
        };
        let subdirs = cache.prefetch_one(&rel).unwrap_or_default();
        let mut st = state.lock().unwrap();
        st.queue.extend(subdirs.into_iter().map(|d| join(&rel, &d)));
        st.busy -= 1;
        let grow = st.started < cache.threads
            && st.queue.len() > st.started * crate::pool::JOBS_PER_THREAD;
        if grow {
            st.started += 1;
        }
        drop(st);
        cond.notify_all();
        if grow {
            scope.spawn(move || prefetch_worker(cache, state, cond, scope));
        }
    }
}

/// Reads the `.gitignore` file `abs`, `rel` relative to the repository root,
/// opening and then reading it as aspect-gazelle's runner does; when either
/// fails, the line the runner prints and logs, such as `Failed to read
/// sub/.gitignore: read /repo/sub/.gitignore: is a directory`.
fn read_gitignore(abs: &Path, rel: &str) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut f = std::fs::File::open(abs).map_err(|e| {
        format!(
            "Failed to open {rel}: open {}: {}",
            abs.display(),
            go_io_error(&e)
        )
    })?;
    let mut text = Vec::new();
    f.read_to_end(&mut text).map_err(|e| {
        format!(
            "Failed to read {rel}: read {}: {}",
            abs.display(),
            go_io_error(&e)
        )
    })?;
    Ok(text)
}

fn gen_files(wc: &WalkConfig, f: Option<&File>) -> Vec<String> {
    let Some(f) = f else { return Vec::new() };
    let mut out = Vec::new();
    for r in &f.rules {
        for key in ["out", "outs"] {
            if let Some(s) = r.attr_string(key).filter(|s| !s.is_empty()) {
                out.push(s);
            } else if let Some(ss) = r.attr_strings(key) {
                out.extend(ss);
            }
        }
    }
    out.retain(|s| !wc.is_excluded_file(&join(&f.pkg, s)));
    out
}

/// Replaces each `directive_file` directive of `f` with the directives of the
/// file it names, relative to the package, adding the files named to `deps`,
/// relative to the repository root, and passing each to `reading` before
/// reading it.
fn expand_directive_files(
    f: &mut File,
    root: &Path,
    deps: &mut Vec<String>,
    reading: &dyn Fn(&str),
) -> Result<(), String> {
    if !f.directives.iter().any(|d| d.key == "directive_file") {
        return Ok(());
    }
    let pkg_dir = root.join(&f.pkg);
    let mut expanded = Vec::new();
    let mut errs = Vec::new();
    for d in std::mem::take(&mut f.directives) {
        if d.key != "directive_file" {
            expanded.push(d);
            continue;
        }
        let path = pkg_dir.join(&d.value);
        let dep = join(&f.pkg, &d.value);
        reading(&dep);
        deps.push(dep);
        let loaded = std::fs::read_to_string(&path)
            .map_err(|e| {
                format!(
                    "reading directive file: open {}: {}",
                    path.display(),
                    go_io_error(&e)
                )
            })
            .and_then(|t| directive::parse_file_lines(&t));
        match loaded {
            Err(e) => errs.push(format!("{}: {e}", f.path.display())),
            Ok(ds) => {
                for ld in ds {
                    if ld.key == "directive_file" {
                        errs.push(format!(
                            "{}: directive_file in {}: recursive directive_file is not supported",
                            f.path.display(),
                            d.value
                        ));
                        continue;
                    }
                    expanded.push(ld);
                }
            }
        }
    }
    f.directives = expanded;
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("\n"))
    }
}

/// Which directories a walk visits and updates; see the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkMode {
    VisitAllUpdateSubdirs,
    VisitAllUpdateDirs,
    UpdateSubdirs,
    UpdateDirs,
}

/// A directory the walk calls back for, in post-order.
pub struct Visit<C> {
    pub rel: String,
    /// The directory's configuration.
    pub config: C,
    /// Whether its BUILD file is updated; otherwise it is only indexed.
    pub update: bool,
    pub subdirs: Vec<String>,
    pub regular_files: Vec<String>,
    pub gen_files: Vec<String>,
    /// Messages logged since the previous visit.
    pub log: Vec<Logged>,
    /// The listings the visit is made of: the directory's, then those of the
    /// directories below it that belong to its package.
    pub infos: Vec<Arc<DirInfo>>,
}

impl<C> Visit<C> {
    /// The directory's BUILD file, or `None` when there is none or it does
    /// not load.
    pub fn file(&self) -> Option<&File> {
        self.infos[0].file.as_ref()
    }
}

/// What [`walk`] found.
pub struct WalkResult<C> {
    pub visits: Vec<Visit<C>>,
    /// Errors in listing and configuring directories, reported after
    /// generation, as Gazelle reports them: one entry for each directory's
    /// listing and one for its configuration, each joined with newlines.
    pub errors: Vec<Coded>,
    /// Messages logged after the last visit.
    pub log: Vec<Logged>,
    /// The directories configured, in the order they were (parents first).
    pub configured: Vec<String>,
}

/// Configures a directory: given its parent's configuration (the root's for
/// the root), its path, its BUILD file and walk configuration, returns its
/// configuration, its errors and the messages to log as it is configured, or
/// a fatal error.
pub type Configure<'a, C> = dyn FnMut(&C, &str, Option<&File>, &Arc<WalkConfig>) -> Result<(C, Vec<Coded>, Vec<Note>), Coded>
    + 'a;

/// The walk of one run: the directory cache and what was visited, which
/// [`Walker::walk`] fills and [`Walker::visit_rels`] extends.
pub struct Walker<C> {
    cache: DirCache,
    should_update_rel: BTreeMap<String, bool>,
    /// Each visited directory: its configuration, whether it belongs to its
    /// parent's package, and its listing.
    visits: BTreeMap<String, (C, bool, Arc<DirInfo>)>,
    /// The directories lazy indexing asked for so far.
    rels_seen: BTreeSet<String>,
    /// The directories whose listing messages were logged.
    logged: BTreeSet<String>,
    configured: Vec<String>,
    out: Vec<Visit<C>>,
    errors: Vec<Coded>,
    log: Vec<Logged>,
}

/// Walks the repository from its root in `mode`, updating `rels` (relative
/// paths, empty for the root). Fails only on a fatal error.
pub fn walk<C: Clone>(
    cache: DirCache,
    root_config: &C,
    rels: &[String],
    mode: WalkMode,
    configure: &mut Configure<'_, C>,
) -> Result<WalkResult<C>, Coded> {
    Walker::new(cache, rels).walk(root_config, mode, configure)
}

impl<C: Clone> Walker<C> {
    /// A walker over `cache` that updates `rels` (relative paths, empty for
    /// the root).
    pub fn new(cache: DirCache, rels: &[String]) -> Walker<C> {
        let mut should_update_rel = BTreeMap::new();
        for rel in rels {
            let mut prefix = String::new();
            for part in rel.split('/').filter(|p| !p.is_empty()) {
                should_update_rel.entry(prefix.clone()).or_insert(false);
                prefix = join(&prefix, part);
            }
            should_update_rel.insert(prefix, true);
        }
        Walker {
            cache,
            should_update_rel,
            visits: BTreeMap::new(),
            rels_seen: BTreeSet::new(),
            logged: BTreeSet::new(),
            configured: Vec::new(),
            out: Vec::new(),
            errors: Vec::new(),
            log: Vec::new(),
        }
    }

    /// The directory cache.
    pub fn cache(&mut self) -> &mut DirCache {
        &mut self.cache
    }

    /// Moves the BUILD file out of directory `rel`'s listing, `info`, which
    /// the cache and the walker hold too, for a run that reads it no more
    /// once it takes it: the listing stays, without its file. Returns `None`,
    /// changing nothing, when the listing has no file or anything else holds
    /// it.
    pub fn take_file(&mut self, rel: &str, info: &mut Arc<DirInfo>) -> Option<File> {
        info.file.as_ref()?;
        let mut entries = self.cache.entries.lock().unwrap();
        let (cached, errs) = entries.remove(rel)?;
        let visit = self.visits.remove(rel);
        let held = Arc::ptr_eq(&cached, info)
            && visit.as_ref().is_none_or(|v| Arc::ptr_eq(&v.2, info))
            && Arc::strong_count(info) == 2 + usize::from(visit.is_some());
        if !held {
            entries.insert(rel.to_owned(), (cached, errs));
            if let Some(v) = visit {
                self.visits.insert(rel.to_owned(), v);
            }
            return None;
        }
        drop(cached);
        let visit = visit.map(|(config, contained, _)| (config, contained));
        let file = Arc::get_mut(info).and_then(|i| i.file.take());
        entries.insert(rel.to_owned(), (info.clone(), errs));
        if let Some((config, contained)) = visit {
            self.visits
                .insert(rel.to_owned(), (config, contained, info.clone()));
        }
        file
    }

    /// Walks the repository from its root in `mode`. Fails only on a fatal
    /// error.
    pub fn walk(
        &mut self,
        root_config: &C,
        mode: WalkMode,
        configure: &mut Configure<'_, C>,
    ) -> Result<WalkResult<C>, Coded> {
        let roots: Vec<String> = match mode {
            WalkMode::VisitAllUpdateSubdirs | WalkMode::VisitAllUpdateDirs => vec![String::new()],
            WalkMode::UpdateSubdirs => self
                .should_update_rel
                .iter()
                .filter(|(_, update)| **update)
                .map(|(rel, _)| rel.clone())
                .collect(),
            WalkMode::UpdateDirs => Vec::new(),
        };
        self.cache.prefetch(&roots);
        self.visit(mode, root_config, "", false, configure)?;
        Ok(self.result())
    }

    /// Visits each of `rels` (relative paths, cleaned here; `""` and `.` are
    /// the root) not visited yet, each after the unvisited directories above
    /// it, configured from its parent and only indexed, as Gazelle v2's lazy
    /// indexing does. A directory its parent's walk configuration excludes,
    /// or whose listing fails, ends its chain. A rel asked for before, or one
    /// outside the repository, is skipped. Fails only on a fatal error.
    pub fn visit_rels(
        &mut self,
        rels: &[String],
        configure: &mut Configure<'_, C>,
    ) -> Result<WalkResult<C>, Coded> {
        for rel in rels {
            let rel = clean(rel);
            let rel = if rel == "." { String::new() } else { rel };
            if rel == ".."
                || rel.starts_with("../")
                || rel.starts_with('/')
                || !self.rels_seen.insert(rel.clone())
            {
                continue;
            }
            let mut prefixes = vec![String::new()];
            let mut prefix = String::new();
            for part in rel.split('/').filter(|p| !p.is_empty()) {
                prefix = join(&prefix, part);
                prefixes.push(prefix.clone());
            }
            for r in prefixes {
                if self.visits.contains_key(&r) {
                    continue;
                }
                let parent_rel = parent(&r);
                let Some(parent_config) = self.visits.get(parent_rel).map(|v| v.0.clone()) else {
                    break;
                };
                let parent_walk = self.get(parent_rel)?.0.walk.clone();
                if parent_walk.is_excluded_dir(&r) {
                    break;
                }
                let (_, errs) = self.get(&r)?;
                if !errs.is_empty() {
                    break;
                }
                self.visit(WalkMode::UpdateDirs, &parent_config, &r, false, configure)?;
            }
        }
        Ok(self.result())
    }

    /// What was visited since the last result.
    fn result(&mut self) -> WalkResult<C> {
        WalkResult {
            visits: std::mem::take(&mut self.out),
            errors: std::mem::take(&mut self.errors),
            log: std::mem::take(&mut self.log),
            configured: std::mem::take(&mut self.configured),
        }
    }

    /// Directory `rel` from the cache, logging what listing it logged the
    /// first time the walker gets it.
    fn get(&mut self, rel: &str) -> Result<(Arc<DirInfo>, Vec<Coded>), Coded> {
        let mut log = Vec::new();
        let got = self.cache.get(rel, &mut log)?;
        if self.logged.insert(rel.to_owned()) {
            self.log.extend(log);
        }
        Ok(got)
    }

    fn should_visit(&self, mode: WalkMode, rel: &str, update_parent: bool) -> bool {
        match mode {
            WalkMode::VisitAllUpdateSubdirs | WalkMode::VisitAllUpdateDirs => true,
            WalkMode::UpdateSubdirs => self.should_update_rel.contains_key(rel) || update_parent,
            WalkMode::UpdateDirs => self.should_update_rel.contains_key(rel),
        }
    }

    fn should_update(&self, mode: WalkMode, rel: &str, update_parent: bool) -> bool {
        if matches!(
            mode,
            WalkMode::VisitAllUpdateSubdirs | WalkMode::UpdateSubdirs
        ) && update_parent
        {
            return true;
        }
        self.should_update_rel.get(rel).copied().unwrap_or(false)
    }

    /// Visits `rel`, which inherits configuration `parent`.
    fn visit(
        &mut self,
        mode: WalkMode,
        parent: &C,
        rel: &str,
        update_parent: bool,
        configure: &mut Configure<'_, C>,
    ) -> Result<(), Coded> {
        let (info, errs) = self.get(rel)?;
        let has_build_file_error = !errs.is_empty();
        self.errors.extend(Coded::joined(errs));
        let wc = info.walk.clone();
        if wc.is_excluded_dir(rel) {
            return Ok(());
        }
        let contained_by_parent = info.file.is_none() && wc.update_only;
        let config = if !contained_by_parent && !self.visits.contains_key(rel) {
            let (c, errs, log) = configure(parent, rel, info.file.as_ref(), &wc)?;
            self.errors.extend(Coded::joined(errs));
            self.log.extend(log.into_iter().map(Logged::from));
            self.configured.push(rel.to_owned());
            c
        } else {
            parent.clone()
        };
        let should_update = self.should_update(mode, rel, update_parent);
        self.visits.insert(
            rel.to_owned(),
            (config.clone(), contained_by_parent, info.clone()),
        );
        for sub in &info.subdirs {
            let sub_rel = join(rel, sub);
            if self.should_visit(mode, &sub_rel, should_update) {
                self.visit(mode, &config, &sub_rel, should_update, configure)?;
            }
        }
        if contained_by_parent {
            return Ok(());
        }
        let mut regular_files = info.regular_files.clone();
        let mut subdirs = info.subdirs.clone();
        let mut infos = vec![info.clone()];
        for sub in &info.subdirs {
            self.collect(
                &join(rel, sub),
                sub,
                &mut regular_files,
                &mut subdirs,
                &mut infos,
            );
        }
        self.out.push(Visit {
            rel: rel.to_owned(),
            config,
            update: !wc.ignore && should_update && !has_build_file_error,
            subdirs,
            regular_files,
            gen_files: info.gen_files.clone(),
            log: std::mem::take(&mut self.log),
            infos,
        });
        Ok(())
    }

    /// Adds the files, subdirectories and listing of `rel`, a directory that
    /// belongs to its parent's package, and of its own such subdirectories,
    /// with paths from `prefix`.
    fn collect(
        &self,
        rel: &str,
        prefix: &str,
        files: &mut Vec<String>,
        subdirs: &mut Vec<String>,
        infos: &mut Vec<Arc<DirInfo>>,
    ) {
        let Some((_, contained, info)) = self.visits.get(rel) else {
            return;
        };
        if !*contained {
            return;
        }
        files.extend(info.regular_files.iter().map(|f| join(prefix, f)));
        subdirs.extend(info.subdirs.iter().map(|d| join(prefix, d)));
        infos.push(info.clone());
        for d in &info.subdirs {
            self.collect(&join(rel, d), &join(prefix, d), files, subdirs, infos);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (p, c) in files {
            let p = dir.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, c).unwrap();
        }
        dir
    }

    fn run(dir: &Path, rels: &[&str], mode: WalkMode) -> WalkResult<String> {
        run_with(dir, rels, mode, 1)
    }

    fn run_with(dir: &Path, rels: &[&str], mode: WalkMode, threads: usize) -> WalkResult<String> {
        let mut log = Vec::new();
        let names = vec!["BUILD.bazel".to_owned(), "BUILD".to_owned()];
        let cache = DirCache::new(
            dir,
            Arc::new(WalkConfig::root(dir, &[], &names, false, &mut log)),
            bazel_starlark::Buildtools::default(),
            false,
        )
        .with_threads(threads);
        let rels: Vec<String> = rels.iter().map(|s| s.to_string()).collect();
        let mut configure = |_: &String, rel: &str, _: Option<&File>, _: &Arc<WalkConfig>| {
            Ok((rel.to_owned(), Vec::new(), Vec::new()))
        };
        walk(cache, &String::new(), &rels, mode, &mut configure).unwrap()
    }

    fn visited(r: &WalkResult<String>) -> Vec<(String, bool)> {
        r.visits.iter().map(|v| (v.rel.clone(), v.update)).collect()
    }

    #[test]
    fn post_order_and_modes() {
        let dir = tree(&[("WORKSPACE", ""), ("a/b/f", ""), ("a/c/f", ""), ("d/f", "")]);
        let all = run(dir.path(), &[""], WalkMode::UpdateSubdirs);
        let v = |s: &[(&str, bool)]| {
            s.iter()
                .map(|(a, b)| (a.to_string(), *b))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            visited(&all),
            v(&[
                ("a/b", true),
                ("a/c", true),
                ("a", true),
                ("d", true),
                ("", true)
            ])
        );
        let dirs = run(dir.path(), &["a"], WalkMode::UpdateDirs);
        assert_eq!(visited(&dirs), v(&[("a", true), ("", false)]));
        let sub = run(dir.path(), &["a"], WalkMode::UpdateSubdirs);
        assert_eq!(
            visited(&sub),
            v(&[("a/b", true), ("a/c", true), ("a", true), ("", false)])
        );
        let visit_all = run(dir.path(), &["a"], WalkMode::VisitAllUpdateDirs);
        assert_eq!(
            visited(&visit_all),
            v(&[
                ("a/b", false),
                ("a/c", false),
                ("a", true),
                ("d", false),
                ("", false)
            ])
        );
    }

    #[test]
    fn exclude_patterns_match_literals_by_lookup_and_globs_by_matching() {
        let dir = tree(&[("WORKSPACE", "")]);
        let mut log = Vec::new();
        let names = vec!["BUILD.bazel".to_owned()];
        let excludes = ["lit/a.txt".to_owned(), "g/*.txt".to_owned()];
        let root = WalkConfig::root(dir.path(), &excludes, &names, false, &mut log);
        assert_eq!(root.literal_excludes.len(), 1);
        assert_eq!(root.glob_excludes, vec!["g/*.txt"]);
        let f = File::from_data(
            Path::new("d/BUILD.bazel"),
            "d",
            b"# gazelle:exclude b.txt\n# gazelle:exclude c[x].txt\n".to_vec(),
        )
        .unwrap();
        let child = root.child("d", Some(&f), &mut Vec::new()).unwrap();
        for (p, excluded) in [
            ("lit/a.txt", true),
            ("g/b.txt", true),
            ("d/b.txt", true),
            ("d/cx.txt", true),
            ("d/c.txt", false),
            ("b.txt", false),
        ] {
            assert_eq!(child.is_excluded_file(p), excluded, "{p}");
        }
        assert!(!root.is_excluded_file("d/b.txt"));
        assert_eq!(root.literal_excludes.len(), 1);
        let unchanged = root.child("e", None, &mut Vec::new()).unwrap();
        assert!(Arc::ptr_eq(
            &unchanged.literal_excludes,
            &root.literal_excludes
        ));
    }

    #[test]
    fn ignores_excludes_and_update_only() {
        let dir = tree(&[
            ("WORKSPACE", ""),
            (".bazelignore", "skip\n"),
            ("REPO.bazel", "ignore_directories([\"**/gen\"])\n"),
            (
                "BUILD.bazel",
                "# gazelle:exclude x.txt\n# gazelle:generation_mode update_only\n",
            ),
            ("x.txt", ""),
            ("y.txt", ""),
            ("skip/f", ""),
            ("a/gen/f", ""),
            ("a/f", ""),
            ("a/b/g", ""),
            ("c/BUILD.bazel", ""),
            ("c/h", ""),
            (".git/config", ""),
        ]);
        let r = run(dir.path(), &[""], WalkMode::UpdateSubdirs);
        let root = r.visits.iter().find(|v| v.rel.is_empty()).unwrap();
        assert_eq!(
            root.regular_files,
            vec![
                ".bazelignore",
                "BUILD.bazel",
                "REPO.bazel",
                "WORKSPACE",
                "y.txt",
                "a/f",
                "a/b/g"
            ]
        );
        assert_eq!(root.subdirs, vec!["a", "c", "a/b"]);
        assert_eq!(
            visited(&r),
            vec![("c".to_owned(), true), (String::new(), true)]
        );
    }

    #[test]
    fn prefetching_changes_nothing_the_walk_reports() {
        let mut files = vec![
            ("WORKSPACE", ""),
            (
                "BUILD.bazel",
                "# gazelle:exclude x/skip\n# gazelle:exclude [bad\n",
            ),
            ("i/BUILD.bazel", "# gazelle:ignore *.go\n"),
            ("u/BUILD.bazel", "# gazelle:generation_mode update_only\n"),
            ("u/in/f", ""),
            ("x/skip/f", ""),
            ("x/keep/BUILD", "# gazelle:follow [bad\n"),
        ];
        let deep: Vec<String> = (0..40).map(|i| format!("d{}/e{}/f", i % 7, i)).collect();
        files.extend(deep.iter().map(|p| (p.as_str(), "")));
        let dir = tree(&files);
        let summary = |r: &WalkResult<String>| {
            let visits: Vec<_> = r
                .visits
                .iter()
                .map(|v| {
                    (
                        v.rel.clone(),
                        v.update,
                        v.subdirs.clone(),
                        v.regular_files.clone(),
                        v.log.clone(),
                    )
                })
                .collect();
            (
                visits,
                r.errors.clone(),
                r.log.clone(),
                r.configured.clone(),
            )
        };
        for (rels, mode) in [
            (vec![""], WalkMode::UpdateSubdirs),
            (vec![""], WalkMode::VisitAllUpdateSubdirs),
            (vec!["x", "d3"], WalkMode::UpdateSubdirs),
            (vec!["d3"], WalkMode::VisitAllUpdateDirs),
            (vec!["d3/e3"], WalkMode::UpdateDirs),
        ] {
            let serial = summary(&run_with(dir.path(), &rels, mode, 1));
            assert!(!serial.0.is_empty());
            for threads in [2, 8] {
                assert_eq!(
                    summary(&run_with(dir.path(), &rels, mode, threads)),
                    serial,
                    "{rels:?} {mode:?} with {threads} threads"
                );
            }
        }
        let logs: Vec<String> = summary(&run_with(dir.path(), &[""], WalkMode::UpdateSubdirs, 8))
            .0
            .into_iter()
            .flat_map(|v| v.4)
            .map(|l| match l {
                Logged::Log(t) | Logged::StdoutAndLog(t) | Logged::Note(Note { text: t, .. }) => t,
            })
            .collect();
        assert!(
            logs.iter()
                .any(|l| l.contains("exclusion pattern is not valid")),
            "{logs:?}"
        );
        assert!(
            logs.iter()
                .any(|l| l.contains("follow pattern is not valid")),
            "{logs:?}"
        );
    }

    #[test]
    fn ignore_directive_logs_arguments_and_stops_updates() {
        let dir = tree(&[
            ("WORKSPACE", ""),
            ("i/BUILD.bazel", "# gazelle:ignore *.go\n"),
        ]);
        let r = run(dir.path(), &[""], WalkMode::UpdateSubdirs);
        assert_eq!(visited(&r)[0], ("i".to_owned(), false));
        assert!(
            matches!(&r.visits[0].log[0], Logged::Note(Note { text, code, subject })
            if text.contains(
                "Did you mean to use gazelle:exclude instead? in //i '# gazelle:ignore *.go'"
            ) && *code == Some(failure::INVALID_DIRECTIVE) && subject.as_deref() == Some("i"))
        );
    }

    #[test]
    fn lazy_visits_follow_parents_and_stop_at_excluded_or_missing_dirs() {
        let dir = tree(&[
            ("WORKSPACE", ""),
            ("BUILD.bazel", "# gazelle:exclude skip\n"),
            ("a/f", ""),
            ("b/c/d/f", ""),
            ("skip/e/f", ""),
        ]);
        let names = vec!["BUILD.bazel".to_owned(), "BUILD".to_owned()];
        let cache = DirCache::new(
            dir.path(),
            Arc::new(WalkConfig::root(
                dir.path(),
                &[],
                &names,
                false,
                &mut Vec::new(),
            )),
            bazel_starlark::Buildtools::default(),
            false,
        );
        let mut configure = |_: &String, rel: &str, _: Option<&File>, _: &Arc<WalkConfig>| {
            Ok((rel.to_owned(), Vec::new(), Vec::new()))
        };
        let mut w = Walker::new(cache, &["a".to_owned()]);
        let main = w
            .walk(&String::new(), WalkMode::UpdateDirs, &mut configure)
            .unwrap();
        assert_eq!(
            visited(&main),
            vec![("a".to_owned(), true), (String::new(), false)]
        );
        let rels = ["b/c/d/", "skip/e", "nope/x", "a", "./b/c/d"].map(str::to_owned);
        let lazy = w.visit_rels(&rels, &mut configure).unwrap();
        assert_eq!(
            visited(&lazy),
            vec![
                ("b".to_owned(), false),
                ("b/c".to_owned(), false),
                ("b/c/d".to_owned(), false)
            ]
        );
        assert_eq!(lazy.configured, vec!["b", "b/c", "b/c/d"]);
        assert!(
            w.visit_rels(&["b/c".to_owned()], &mut configure)
                .unwrap()
                .visits
                .is_empty()
        );
    }

    #[test]
    fn gitignore_files_leave_out_what_they_match_below_them_when_honoured() {
        let dir = tree(&[
            ("WORKSPACE", ""),
            (".gitignore", "*.log\nout/\n"),
            ("a.log", ""),
            ("a.ts", ""),
            ("out/x.ts", ""),
            ("sub/.gitignore", "gen.ts\n!keep.log\n"),
            ("sub/gen.ts", ""),
            ("sub/keep.log", ""),
            ("sub/b.log", ""),
            ("gen.ts", ""),
        ]);
        let names = vec!["BUILD.bazel".to_owned()];
        let list = |honour: bool| {
            let cache = DirCache::new(
                dir.path(),
                Arc::new(WalkConfig::root(
                    dir.path(),
                    &[],
                    &names,
                    honour,
                    &mut Vec::new(),
                )),
                bazel_starlark::Buildtools::default(),
                false,
            );
            let root = cache.listing("", false).unwrap();
            let sub = cache.listing("sub", false).unwrap();
            (
                root.regular_files.clone(),
                root.subdirs.clone(),
                sub.regular_files.clone(),
                sub.deps.clone(),
            )
        };
        let (files, subdirs, sub_files, sub_deps) = list(true);
        assert_eq!(files, vec![".gitignore", "WORKSPACE", "a.ts", "gen.ts"]);
        assert_eq!(subdirs, vec!["sub"]);
        assert_eq!(sub_files, vec![".gitignore", "keep.log"]);
        assert_eq!(sub_deps, vec!["sub/.gitignore"]);
        let (files, subdirs, sub_files, sub_deps) = list(false);
        assert_eq!(files.len(), 5);
        assert_eq!(subdirs, vec!["out", "sub"]);
        assert_eq!(sub_files.len(), 4);
        assert!(sub_deps.is_empty());
    }

    #[test]
    fn a_listing_gives_up_its_file_only_when_nothing_else_holds_it() {
        let dir = tree(&[
            ("WORKSPACE", ""),
            ("a/BUILD.bazel", "x(name = \"a\")\n"),
            ("b/BUILD.bazel", "x(name = \"b\")\n"),
        ]);
        let names = vec!["BUILD.bazel".to_owned()];
        let cache = DirCache::new(
            dir.path(),
            Arc::new(WalkConfig::root(
                dir.path(),
                &[],
                &names,
                false,
                &mut Vec::new(),
            )),
            bazel_starlark::Buildtools::default(),
            false,
        );
        let mut configure = |_: &String, rel: &str, _: Option<&File>, _: &Arc<WalkConfig>| {
            Ok((rel.to_owned(), Vec::new(), Vec::new()))
        };
        let mut w = Walker::new(cache, &[String::new()]);
        let mut visits = w
            .walk(&String::new(), WalkMode::UpdateSubdirs, &mut configure)
            .unwrap()
            .visits;
        let mut info = |rel: &str| {
            let i = visits.iter().position(|v| v.rel == rel).unwrap();
            std::mem::take(&mut visits[i].infos)
        };

        let mut a = info("a");
        let file = w.take_file("a", &mut a[0]).unwrap();
        assert_eq!(file.rules.len(), 1);
        assert!(a[0].file.is_none());
        let (cached, _) = w.cache().get("a", &mut Vec::new()).unwrap();
        assert!(Arc::ptr_eq(&cached, &a[0]), "the cache keeps the listing");
        drop(cached);
        assert!(w.take_file("a", &mut a[0]).is_none(), "nothing is left");

        let mut b = info("b");
        let other = b[0].clone();
        assert!(w.take_file("b", &mut b[0]).is_none());
        assert!(b[0].file.is_some() && Arc::ptr_eq(&b[0], &other));
        let (cached, _) = w.cache().get("b", &mut Vec::new()).unwrap();
        assert!(
            Arc::ptr_eq(&cached, &b[0]),
            "a refused take changes nothing"
        );
    }

    #[test]
    fn has_file_lists_directories_the_walk_did_not() {
        let dir = tree(&[
            ("WORKSPACE", ""),
            ("BUILD.bazel", "# gazelle:exclude skip\n"),
            ("a/b/f.yaml", ""),
            ("skip/g", ""),
        ]);
        let names = vec!["BUILD.bazel".to_owned()];
        let cache = DirCache::new(
            dir.path(),
            Arc::new(WalkConfig::root(
                dir.path(),
                &[],
                &names,
                false,
                &mut Vec::new(),
            )),
            bazel_starlark::Buildtools::default(),
            false,
        );
        let shared = cache.clone();
        assert!(shared.has_file("a/b/f.yaml"));
        assert!(shared.has_file("./a//b/f.yaml"));
        assert!(!shared.has_file("a/b"));
        assert!(
            !shared.has_file("skip/g"),
            "an excluded directory hides its files"
        );
        assert!(!shared.has_file("../x"));
        assert!(
            cache.get("a/b", &mut Vec::new()).is_ok(),
            "the clones share listings"
        );
    }

    #[test]
    fn a_listing_below_a_build_file_that_does_not_parse() {
        let dir = tree(&[
            ("WORKSPACE", ""),
            ("a/BUILD.bazel", "filegroup(\n"),
            ("a/b/f.py", ""),
        ]);
        let names = vec!["BUILD.bazel".to_owned()];
        let cache = DirCache::new(
            dir.path(),
            Arc::new(WalkConfig::root(
                dir.path(),
                &[],
                &names,
                false,
                &mut Vec::new(),
            )),
            bazel_starlark::Buildtools::default(),
            false,
        );
        assert!(cache.listing("a", false).is_none());
        assert!(cache.listing("a/b", false).is_none());
        assert!(!cache.has_file("a/b/f.py"), "as Gazelle's GetDirInfo fails");
        assert_eq!(
            cache.listing("a/b", true).map(|i| i.regular_files.clone()),
            Some(vec!["f.py".to_owned()])
        );
        assert!(cache.listing("a", true).is_some());
    }

    /// Runs git in `dir` with no system or global configuration and none of
    /// the repository variables this process has.
    fn git(dir: &Path, args: &[&str]) {
        let mut cmd = std::process::Command::new("git");
        for v in crate::tracked::GIT_ENV {
            cmd.env_remove(v);
        }
        let out = cmd
            .args(["-c", "init.defaultBranch=main"])
            .args([
                "-c",
                "user.name=orion",
                "-c",
                "user.email=orion@example.com",
            ])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    }

    /// The tree of a repository whose `.gitignore` leaves out `env/`,
    /// `*.gen` and what is below a `dist*` directory but `distx/keep.go`,
    /// git tracking `env/a.go`, `x.gen` and `distx/keep.go` and not
    /// `env/b.go`, `env/sub/c.go`, `y.gen` or `distx/u.go`, and
    /// `.git/info/exclude` leaving out `info.txt`, which the walk does not
    /// read. The walk's patterns, read as go-git reads them, leave out
    /// `distx` itself, which git's do not.
    fn tracked_tree(dir: &Path) {
        for (p, c) in [
            ("WORKSPACE", ""),
            (".gitignore", "env/\n*.gen\ndist*/**\n!distx/keep.go\n"),
            ("distx/keep.go", ""),
            ("distx/u.go", ""),
            ("a.go", ""),
            ("env/a.go", ""),
            ("env/b.go", ""),
            ("env/sub/c.go", ""),
            ("x.gen", ""),
            ("y.gen", ""),
            ("info.txt", ""),
        ] {
            let p = dir.join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, c).unwrap();
        }
        git(dir, &["init", "-q"]);
        git(dir, &["add", "."]);
        git(dir, &["add", "-f", "env/a.go", "x.gen"]);
        std::fs::write(dir.join(".git/info/exclude"), "info.txt\n").unwrap();
    }

    fn gitignore_cache(root: &Path) -> DirCache {
        DirCache::new(
            root,
            Arc::new(WalkConfig::root(
                root,
                &[],
                &["BUILD.bazel".to_owned()],
                true,
                &mut Vec::new(),
            )),
            bazel_starlark::Buildtools::default(),
            false,
        )
    }

    fn listed(cache: &DirCache, rel: &str) -> (Vec<String>, Vec<String>) {
        let info = cache.listing(rel, false).unwrap();
        (info.subdirs.clone(), info.regular_files.clone())
    }

    #[test]
    fn gitignore_files_leave_out_only_what_git_does_not_track() {
        let dir = tempfile::tempdir().unwrap();
        tracked_tree(dir.path());
        let cache = gitignore_cache(dir.path());
        assert_eq!(
            listed(&cache, ""),
            (
                vec!["distx".to_owned(), "env".to_owned()],
                [".gitignore", "WORKSPACE", "a.go", "info.txt", "x.gen"]
                    .map(str::to_owned)
                    .to_vec()
            )
        );
        assert_eq!(listed(&cache, "env"), (vec![], vec!["a.go".to_owned()]));
        assert!(cache.listing("env/sub", false).is_none());
        assert_eq!(listed(&cache, "distx").1, ["keep.go"]);
    }

    #[test]
    fn a_root_below_the_top_of_the_work_tree_keeps_its_own_tracked_files() {
        let dir = tempfile::tempdir().unwrap();
        tracked_tree(&dir.path().join("ws"));
        std::fs::remove_dir_all(dir.path().join("ws/.git")).unwrap();
        std::fs::write(dir.path().join("top.gen"), "").unwrap();
        git(dir.path(), &["init", "-q"]);
        git(dir.path(), &["add", "."]);
        git(
            dir.path(),
            &["add", "-f", "ws/env/a.go", "ws/x.gen", "top.gen"],
        );
        let cache = gitignore_cache(&dir.path().join("ws"));
        assert_eq!(listed(&cache, "env"), (vec![], vec!["a.go".to_owned()]));
        assert!(listed(&cache, "").1.contains(&"x.gen".to_owned()));
        assert!(!listed(&cache, "").1.contains(&"y.gen".to_owned()));
    }

    #[test]
    fn entries_listed_before_git_answers_are_decided_when_the_walk_gets_them() {
        let dir = tree(&[
            ("WORKSPACE", ""),
            (".gitignore", "env/\n*.gen\n"),
            ("env/a.go", ""),
            ("env/b.go", ""),
            ("x.gen", ""),
            ("y.gen", ""),
        ]);
        let (answer, held) = std::sync::mpsc::channel::<()>();
        let asking = std::thread::spawn(move || {
            held.recv().unwrap();
            crate::tracked::Answer::of_files(&["env/a.go", "x.gen"])
        });
        let cache = gitignore_cache(dir.path())
            .with_tracked(Tracked::asking(dir.path(), asking))
            .with_threads(2);
        cache.prefetch(&[String::new()]);
        {
            let entries = cache.entries.lock().unwrap();
            let root = &entries[""].0;
            assert_eq!(root.regular_files, [".gitignore", "WORKSPACE"]);
            assert_eq!(
                root.undecided,
                [
                    ("env".to_owned(), true),
                    ("x.gen".to_owned(), false),
                    ("y.gen".to_owned(), false)
                ]
            );
            assert!(!entries.contains_key("env"));
        }
        answer.send(()).unwrap();
        let (root, _) = cache.get("", &mut Vec::new()).unwrap();
        assert_eq!(root.subdirs, ["env"]);
        assert_eq!(root.regular_files, [".gitignore", "WORKSPACE", "x.gen"]);
        assert!(Arc::ptr_eq(
            &root,
            &cache.get("", &mut Vec::new()).unwrap().0
        ));
        assert_eq!(listed(&cache, "env"), (vec![], vec!["a.go".to_owned()]));
    }

    #[test]
    fn a_change_of_what_git_tracks_names_the_entries_it_lists_or_drops() {
        let dir = tempfile::tempdir().unwrap();
        tracked_tree(dir.path());
        std::fs::write(dir.path().join("z.go"), "").unwrap();
        let cache = gitignore_cache(dir.path());
        listed(&cache, "env");
        assert!(!cache.tracked_index_changed());
        assert!(cache.refresh_tracked().is_empty());
        git(dir.path(), &["add", "-f", "env/sub/c.go", "y.gen", "z.go"]);
        git(dir.path(), &["rm", "-q", "--cached", "x.gen"]);
        assert!(cache.tracked_index_changed());
        let changed = cache.refresh_tracked();
        assert_eq!(
            changed,
            ["env/sub", "x.gen", "y.gen"],
            "env/sub/c.go's directory is not listed, and z.go is not ignored"
        );
        assert!(!cache.tracked_index_changed());
        cache.invalidate(&changed);
        let (subdirs, files) = listed(&cache, "");
        assert!(files.contains(&"y.gen".to_owned()) && !files.contains(&"x.gen".to_owned()));
        assert_eq!(subdirs, ["distx", "env"]);
        assert_eq!(listed(&cache, "env").0, ["sub"]);
        assert_eq!(listed(&cache, "env/sub").1, ["c.go"]);
        assert!(cache.refresh_tracked().is_empty());
    }

    /// A repository whose submodule `sub`, its git directory absorbed into
    /// the repository's, tracks `gen/x.go` its `.gitignore` leaves out, and
    /// whose own submodule `nested`, its `.git` a directory, tracks
    /// `gen/i.go` likewise; `unin` is a submodule not initialised.
    fn submodule_tree(dir: &Path) {
        let write = |p: &str| {
            let p = dir.join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            let text = if p.ends_with(".gitignore") {
                "gen/\n"
            } else {
                ""
            };
            std::fs::write(p, text).unwrap();
        };
        for p in [
            "WORKSPACE",
            "sub/.gitignore",
            "sub/gen/x.go",
            "sub/gen/u.go",
        ] {
            write(p);
        }
        git(dir, &["init", "-q"]);
        let sub = dir.join("sub");
        git(&sub, &["init", "-q"]);
        git(&sub, &["add", "."]);
        git(&sub, &["add", "-f", "gen/x.go"]);
        git(&sub, &["commit", "-qm", "sub"]);
        git(dir, &["submodule", "add", "-q", "./sub", "sub"]);
        git(dir, &["submodule", "absorbgitdirs"]);
        for p in ["sub/nested/.gitignore", "sub/nested/gen/i.go"] {
            write(p);
        }
        let nested = sub.join("nested");
        git(&nested, &["init", "-q"]);
        git(&nested, &["add", "."]);
        git(&nested, &["add", "-f", "gen/i.go"]);
        git(&nested, &["commit", "-qm", "nested"]);
        git(&sub, &["submodule", "add", "-q", "./nested", "nested"]);
        git(&sub, &["commit", "-qm", "nested"]);
        std::fs::create_dir(dir.join("unin")).unwrap();
        let gitmodules = dir.join(".gitmodules");
        let mut text = std::fs::read_to_string(&gitmodules).unwrap();
        text.push_str("[submodule \"unin\"]\n\tpath = unin\n\turl = ./unin\n");
        std::fs::write(&gitmodules, text).unwrap();
        let gitlink = "160000,0123456789abcdef0123456789abcdef01234567,unin";
        git(dir, &["update-index", "--add", "--cacheinfo", gitlink]);
        git(dir, &["add", ".gitmodules"]);
    }

    #[test]
    fn a_submodule_keeps_the_ignored_files_it_tracks() {
        let dir = tempfile::tempdir().unwrap();
        submodule_tree(dir.path());
        let cache = gitignore_cache(dir.path());
        assert_eq!(listed(&cache, "sub").0, ["gen", "nested"]);
        assert_eq!(listed(&cache, "sub/gen").1, ["x.go"]);
        assert_eq!(listed(&cache, "sub/nested/gen").1, ["i.go"]);
        assert!(listed(&cache, "").0.contains(&"unin".to_owned()));
        assert!(!cache.tracked_index_changed());

        let sub = dir.path().join("sub");
        git(&sub, &["add", "-f", "gen/u.go"]);
        assert!(
            cache.tracked_index_changed(),
            "the submodule's index changed"
        );
        let changed = cache.refresh_tracked();
        assert_eq!(changed, ["sub/gen/u.go"]);
        cache.invalidate(&changed);
        assert_eq!(listed(&cache, "sub/gen").1, ["u.go", "x.go"]);

        std::fs::write(
            dir.path().join("unin/.git"),
            "gitdir: ../.git/modules/unin\n",
        )
        .unwrap();
        assert!(cache.tracked_index_changed(), "unin is initialised");
    }

    #[test]
    fn paths() {
        assert_eq!(join("", "a"), "a");
        assert_eq!(join("a", "./b"), "a/b");
        assert_eq!(join("a", ".."), "");
        assert_eq!(clean("a//b/./c/.."), "a/b");
        assert_eq!(parent("a/b"), "a");
        assert_eq!(parent("a"), "");
    }
}

/// When `path` last changed status (`ctime`), not following a symbolic
/// link; None when it does not exist.
fn changed_at(path: &Path) -> Option<std::time::SystemTime> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path).ok()?;
    let secs = u64::try_from(m.ctime()).ok()?;
    let nanos = u32::try_from(m.ctime_nsec()).ok()?;
    Some(std::time::UNIX_EPOCH + std::time::Duration::new(secs, nanos))
}
