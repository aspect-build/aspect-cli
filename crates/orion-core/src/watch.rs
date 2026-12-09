//! Watch mode: a session that runs the pipeline again after each batch of
//! file changes, doing again only what the changes reach.
//!
//! A [`Watch`] keeps what a run sets up (the languages, the extraction
//! cache, the directory listings, BUILD files parsed) and each directory's
//! results of each stage. A cycle ([`Watch::cycle`]) gets the paths that
//! changed since the previous one and:
//!
//! - drops the listings of the directories the paths are in, are, or are
//!   below, and of those whose walk configuration the changes change (see
//!   [`crate::walk::DirCache::invalidate`]), and the extraction cache's
//!   stat entries for the paths;
//! - runs the driver as a run does, each stage reusing a directory's result
//!   of the previous cycle when what it was computed from is the same (see
//!   the `memo` module of [`crate::run`]): a directory is configured again
//!   when its BUILD file or its parent's configuration changed, generated
//!   again when its files, configuration, sources or contributions changed,
//!   indexed again when it was generated again, and resolved again when it
//!   was, or when an index lookup of its resolution finds other rules now; a
//!   callback that read a path that changed runs again too;
//! - writes only the files whose content changes, as a run does.
//!
//! So each cycle leaves the BUILD files as a fresh run on the same tree
//! would, and prints what it would print.
//!
//! The files a cycle writes change the tree too, so the next cycle reads
//! them again. A batch whose paths are all files cycles wrote, each still as
//! it was written, is the session's own: its cycle only reads them again,
//! which leaves the tree as it is unless a language is not idempotent, and
//! a batch of files read again already runs nothing. With FSEvents (macOS),
//! for [`LATE_REPORTS`] after the session's first cycle, a reported path
//! that cycle listed and read as it is now counts as no change too, unless
//! a later cycle read it again (`snapshot` says how that is told); setting
//! the session up again ends that. FSEvents can report a write made
//! before it started watching: one that reaches it after its stream starts.
//! inotify (Linux) reports only what happens after its watch is added, so
//! there every reported path counts. A batch that loses track of what
//! changed (`rescan`), or that changes what a run
//! sets up from (`MODULE.bazel`, `REPO.bazel`, `.bazelignore`, the WORKSPACE
//! files, the repository configuration file, the directories to update, a
//! root BUILD file's `format_profile` or `glob_ownership` directive),
//! sets the session up again, keeping only the languages and the extraction
//! cache. A batch that changes a `MODULE.aspect`, which declares languages,
//! or an extension file the languages were loaded from, or a directory above
//! one, loads the languages again too.
//!
//! Watchers leave `.git` out, so a cycle and a rescan also ask whether the
//! git index changed, as a `git add -f` or `git rm --cached` of a file
//! `.gitignore` files match does: when it did, git is asked again which
//! files it tracks ([`crate::walk::DirCache::refresh_tracked`]), and the
//! ignored paths its answer adds or drops change too. A change of the index
//! alone shows at the next cycle or rescan.
//!
//! A watcher can lose an event without saying so (macOS FSEvents does under
//! heavy I/O). [`Watch::rescan`] catches up without one: it asks the
//! directory listings which paths may have changed status since the last
//! time the session had looked at the whole tree
//! ([`crate::walk::DirCache::changed_since`], which reads no file and allows
//! for timestamps that lag the clock or keep whole seconds) and runs a
//! cycle with them, or nothing when there are none.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use orion_axl::LanguageSpec;

use crate::config::Options;
use crate::run::{self, Base, Changed, Memo, Output, Tables};
use crate::snapshot::Snapshot;

/// What one cycle did.
#[derive(Debug, Clone, Default)]
pub struct Cycle {
    /// What the run printed and how it ended, as a fresh run on the same
    /// tree would.
    pub output: Output,
    /// False when the changes were all files earlier cycles wrote, which
    /// the session had read again, or paths the first cycle read as they
    /// are, so the cycle ran nothing.
    pub ran: bool,
    /// Whether the changes were all files earlier cycles wrote, each still
    /// as written, or paths the first cycle read as they are.
    pub own: bool,
    /// How many directories the run updates.
    pub updated: usize,
    /// The updated directories generated again rather than carried over,
    /// relative to the repository root (`""` for the root).
    pub regenerated: Vec<String>,
    /// The files written, relative to the repository root.
    pub written: Vec<String>,
    pub elapsed: Duration,
}

/// The languages a session runs, in run order, and the extension files they
/// were loaded from, by absolute path.
#[derive(Debug, Clone, Default)]
pub struct Loaded {
    pub specs: Vec<LanguageSpec>,
    pub files: Vec<PathBuf>,
}

/// Loads the languages of a session, or returns the output of a run that
/// cannot load them.
pub type Load = Box<dyn FnMut() -> Result<Loaded, Output> + Send>;

/// A watch session over one repository; see the module docs.
pub struct Watch {
    load: Load,
    loaded: Option<Loaded>,
    options: Options,
    base: Option<Arc<Base>>,
    /// The repository root, once a cycle has set the session up.
    root: Option<PathBuf>,
    tables: Tables,
    /// The files cycles wrote, with what was written, until they change
    /// otherwise.
    own: BTreeMap<String, Vec<u8>>,
    /// The files the last cycle wrote, which the next cycle reads again.
    wrote: Vec<String>,
    /// When the session last looked at the whole tree: the start of the run
    /// that set it up, or of the last [`Watch::rescan`].
    verified: Option<SystemTime>,
    /// When the session started reading the repository, its languages
    /// included.
    since: SystemTime,
    /// Whether a reported path the first cycle read as it is counts as no
    /// change: with FSEvents only (see the module docs).
    filter: bool,
    /// Whether a cycle has set the session up, and so recorded `first`.
    recorded: bool,
    /// What the first cycle that set the session up listed, when `filter`,
    /// and when that cycle ended: until a cycle or a rescan starts
    /// [`LATE_REPORTS`] after, or until the session is set up again.
    first: Option<(Arc<Snapshot>, Instant)>,
}

/// How far before a look at the tree a status change still counts as after
/// it, for file systems whose timestamps lag the clock: Linux stamps with a
/// clock that advances once a scheduler tick, at most 10 ms.
pub const RESCAN_MARGIN: Duration = Duration::from_millis(100);

/// How far before a look at the tree a status change stamped in whole
/// seconds still counts as after it: such file systems (HFS+, ext3, ext4
/// with small inodes, many network shares) round the time down, FAT's
/// modification times to two seconds.
pub const COARSE_MARGIN: Duration = Duration::from_secs(2);

/// How long after the first cycle a watcher's report may still be of a
/// write made before it started watching, which a busy machine can hold up
/// for seconds. The session keeps what that cycle listed, a status per
/// path, until the first [`Watch::cycle`] or [`Watch::rescan`] that starts
/// this long after it ended, which frees it, and takes every report from
/// then on as a change.
pub const LATE_REPORTS: Duration = Duration::from_secs(60);

impl Watch {
    /// A session running the languages `load` loads with `options`.
    /// Nothing loads or runs until the first [`Watch::cycle`]; a `load` that
    /// returns languages it loaded earlier needs [`Watch::started_at`].
    pub fn new(load: Load, options: Options) -> Watch {
        Watch {
            load,
            loaded: None,
            options,
            base: None,
            root: None,
            tables: Tables::default(),
            own: BTreeMap::new(),
            wrote: Vec::new(),
            verified: None,
            since: SystemTime::now(),
            filter: cfg!(target_os = "macos"),
            recorded: false,
            first: None,
        }
    }

    /// This session, started reading the repository at `at`: when `load`
    /// first returns languages loaded before the session was made, `at` is
    /// no later than that load started.
    pub fn started_at(mut self, at: SystemTime) -> Watch {
        self.since = self.since.min(at);
        self
    }

    /// The repository root, once a cycle has set the session up.
    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Runs one cycle after the paths in `changed` changed, each relative to
    /// the repository root or absolute; `rescan` says the watcher lost track
    /// of what changed. The first cycle is a full run whatever changed.
    pub fn cycle(&mut self, changed: &[PathBuf], rescan: bool) -> Cycle {
        let start = Instant::now();
        let started = SystemTime::now();
        self.expire_first();
        let changed: Vec<String> = changed.iter().filter_map(|p| self.rel(p)).collect();
        let mut theirs: Vec<String> = changed
            .into_iter()
            .filter(|c| !self.is_own(c) && !self.read_by_first(c))
            .collect();
        if let Some(base) = &self.base {
            theirs.extend(base.dir_cache().refresh_tracked());
        }
        let own = self.base.is_some() && theirs.is_empty() && !rescan;
        if own && self.wrote.is_empty() {
            return Cycle {
                own,
                elapsed: start.elapsed(),
                ..Cycle::default()
            };
        }
        let reported = theirs.len();
        let mut all = theirs;
        all.append(&mut self.wrote);
        if all.iter().any(|c| self.changes_languages(c)) {
            self.loaded = None;
        }
        if let Some(base) = &self.base
            && (rescan || self.loaded.is_none() || all.iter().any(|c| base.changes_setup(c)))
        {
            self.base = None;
            self.tables = Tables::default();
            self.first = None;
        }
        if self.loaded.is_none() {
            match (self.load)() {
                Ok(loaded) => self.loaded = Some(loaded),
                Err(output) => {
                    return Cycle {
                        output,
                        ran: true,
                        elapsed: start.elapsed(),
                        ..Cycle::default()
                    };
                }
            }
        }

        let mut changed_dirs = Vec::new();
        let mut recording = None;
        let base = match &self.base {
            Some(base) => {
                changed_dirs = base.dir_cache().invalidate(&all);
                if let Some((first, _)) = &self.first {
                    for (i, c) in all.iter().enumerate() {
                        first.forget(c, i < reported);
                    }
                    for d in &changed_dirs {
                        first.forget(d, false);
                    }
                }
                for c in &all {
                    base.extract_cache().forget_stat(&base.root().join(c));
                }
                base.clone()
            }
            None => match run::setup(
                &self.loaded.as_ref().expect("loaded above").specs,
                &self.options,
            ) {
                Ok(base) => {
                    self.root = Some(base.root().to_path_buf());
                    self.base = Some(base.clone());
                    self.verified = Some(started);
                    if self.filter && !self.recorded {
                        let snapshot = Arc::new(Snapshot::new(self.since));
                        base.dir_cache().record_into(&snapshot);
                        recording = Some(snapshot);
                    }
                    base
                }
                Err(output) => {
                    return Cycle {
                        output,
                        ran: true,
                        elapsed: start.elapsed(),
                        ..Cycle::default()
                    };
                }
            },
        };
        let changed = Changed::new(all.into_iter().chain(changed_dirs));
        let out = run::cycle(&base, Memo::new(std::mem::take(&mut self.tables), changed));
        self.tables = out.tables;
        if let Some(snapshot) = recording {
            snapshot.close(|rel| base.changes_setup(rel) || self.changes_languages(rel));
            self.first = Some((snapshot, Instant::now()));
            self.recorded = true;
        }
        let mut written = Vec::with_capacity(out.written.len());
        for (rel, content) in out.written {
            self.own.insert(rel.clone(), content);
            self.wrote.push(rel.clone());
            written.push(rel);
        }
        Cycle {
            output: out.output,
            ran: true,
            own,
            updated: out.updated,
            regenerated: out.regenerated,
            written,
            elapsed: start.elapsed(),
        }
    }

    /// Catches up with changes the watcher did not report: runs a cycle with
    /// the paths that changed status since the session last looked at the
    /// whole tree (see the module docs), or when the git index changed, and
    /// returns it; None, having run nothing, when neither did or no cycle has
    /// set the session up yet.
    /// A cycle that only reads again files earlier cycles wrote runs nothing
    /// (`ran` false). Paths a cycle since then already had come back here,
    /// which redoes their directories to the same result.
    pub fn rescan(&mut self) -> Option<Cycle> {
        self.expire_first();
        let base = self.base.clone()?;
        let since = self.verified?;
        let started = SystemTime::now();
        let changed = base.dir_cache().changed_since(since);
        self.verified = Some(started);
        if changed.is_empty() && !base.dir_cache().tracked_index_changed() {
            return None;
        }
        let paths: Vec<PathBuf> = changed.into_iter().map(PathBuf::from).collect();
        Some(self.cycle(&paths, false))
    }

    /// Frees what the first cycle listed once [`LATE_REPORTS`] have passed
    /// since it ended.
    fn expire_first(&mut self) {
        if self
            .first
            .as_ref()
            .is_some_and(|(_, ended)| ended.elapsed() > LATE_REPORTS)
        {
            self.first = None;
        }
    }

    /// Whether a change of `rel`, relative to the root, changes the
    /// languages: `rel` is a `MODULE.aspect`, which declares them, an
    /// extension file they were loaded from, or a directory above one.
    fn changes_languages(&self, rel: &str) -> bool {
        if rel == "MODULE.aspect" || rel.ends_with("/MODULE.aspect") {
            return true;
        }
        let (Some(root), Some(loaded)) = (self.root(), &self.loaded) else {
            return false;
        };
        let path = root.join(rel);
        loaded.files.iter().any(|f| f.starts_with(&path))
    }

    /// Whether the session's first cycle listed `rel`, relative to the
    /// root, and read it as it is now ([`Snapshot::unchanged`]); always
    /// false without FSEvents (see the module docs).
    fn read_by_first(&self, rel: &str) -> bool {
        let (Some(root), Some((first, _))) = (self.root(), &self.first) else {
            return false;
        };
        let own = |p: &str| {
            self.own
                .get(p)
                .is_some_and(|content| std::fs::read(root.join(p)).is_ok_and(|now| now == *content))
        };
        first.unchanged(root, rel, own)
    }

    /// `p` relative to the repository root, or None when it is outside it.
    fn rel(&self, p: &Path) -> Option<String> {
        let rel = match self.root() {
            Some(root) if p.is_absolute() => p.strip_prefix(root).ok()?,
            _ if p.is_absolute() => return None,
            _ => p,
        };
        Some(crate::walk::join(
            "",
            &rel.to_string_lossy().replace('\\', "/"),
        ))
    }

    /// Whether `rel` is a file a cycle wrote, still as it was written; a
    /// file that changed since is forgotten.
    fn is_own(&mut self, rel: &str) -> bool {
        let (Some(content), Some(root)) = (self.own.get(rel), self.root()) else {
            return false;
        };
        let same = std::fs::read(root.join(rel)).is_ok_and(|now| now == *content);
        if !same {
            self.own.remove(rel);
        }
        same
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only FSEvents reports writes made before it started watching, so
    /// only there does a session take reports of paths its first cycle
    /// read as no change, and only there does it record what that cycle
    /// listed.
    #[test]
    fn only_a_session_on_fsevents_drops_reports() {
        let w = Watch::new(Box::new(|| Ok(Loaded::default())), Options::default());
        assert_eq!(w.filter, cfg!(target_os = "macos"));
    }

    /// A rescan frees what the first cycle listed once [`LATE_REPORTS`]
    /// have passed, though it runs nothing; before then it keeps it.
    #[test]
    fn a_rescan_frees_the_first_cycles_listing_after_late_reports() {
        let mut w = Watch::new(Box::new(|| Ok(Loaded::default())), Options::default());
        let snapshot = Arc::new(Snapshot::new(SystemTime::now()));
        w.first = Some((snapshot.clone(), Instant::now()));
        assert!(w.rescan().is_none());
        assert!(w.first.is_some(), "kept before LATE_REPORTS");
        let ended = Instant::now()
            .checked_sub(LATE_REPORTS + Duration::from_secs(1))
            .expect("the clock is past LATE_REPORTS");
        w.first = Some((snapshot, ended));
        assert!(w.rescan().is_none());
        assert!(w.first.is_none(), "freed after LATE_REPORTS");
    }
}
