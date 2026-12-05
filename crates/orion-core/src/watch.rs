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
//! a batch of files read again already runs nothing. A reported path that
//! has not changed status since shortly before the session's first cycle
//! started, which read it, counts as no change: a watcher can report a
//! write made before it started watching. A batch
//! that loses track of what changed (`rescan`), or that changes what a run
//! sets up from (`MODULE.bazel`, `REPO.bazel`, `.bazelignore`, the WORKSPACE
//! files, the repository configuration file, the directories to update, a
//! root BUILD file's `format_profile` or `glob_ownership` directive),
//! sets the session up again, keeping only the languages and the extraction
//! cache. A batch that changes a `MODULE.aspect`, which declares languages,
//! or an extension file the languages were loaded from, or a directory above
//! one, loads the languages again too.
//!
//! A watcher can lose an event without saying so (macOS FSEvents does under
//! heavy I/O). [`Watch::rescan`] catches up without one: it asks the
//! directory listings which paths changed status since the last time the
//! session had looked at the whole tree ([`crate::walk::DirCache::changed_since`],
//! which reads no file) and runs a cycle with them, or nothing when there are
//! none.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use orion_axl::LanguageSpec;

use crate::config::Options;
use crate::run::{self, Base, Changed, Memo, Output, Tables};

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
    /// The start of the first cycle that set the session up, which loaded
    /// the languages and read the tree afresh.
    first: Option<SystemTime>,
}

/// How far before a look at the tree a status change still counts as after
/// it, for file systems whose timestamps lag the clock: Linux stamps with a
/// clock that advances once a scheduler tick, at most 10 ms. [`Watch::rescan`]
/// looks back this far, and a cycle takes a path as the first cycle read it
/// only when its status changed further back.
pub const RESCAN_MARGIN: Duration = Duration::from_millis(100);

impl Watch {
    /// A session running the languages `load` loads with `options`.
    /// Nothing loads or runs until the first [`Watch::cycle`].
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
            first: None,
        }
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
        let changed: Vec<String> = changed.iter().filter_map(|p| self.rel(p)).collect();
        let theirs: Vec<String> = changed
            .into_iter()
            .filter(|c| !self.is_own(c) && !self.read_by_first(c))
            .collect();
        let own = self.base.is_some() && theirs.is_empty() && !rescan;
        if own && self.wrote.is_empty() {
            return Cycle {
                own,
                elapsed: start.elapsed(),
                ..Cycle::default()
            };
        }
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
        let base = match &self.base {
            Some(base) => {
                changed_dirs = base.dir_cache().invalidate(&all);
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
                    self.first.get_or_insert(started);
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
    /// whole tree (see the module docs), and returns it; None, having run
    /// nothing, when no path changed or no cycle has set the session up yet.
    /// A cycle that only reads again files earlier cycles wrote runs nothing
    /// (`ran` false). Paths a cycle since then already had come back here,
    /// which redoes their directories to the same result.
    pub fn rescan(&mut self) -> Option<Cycle> {
        let base = self.base.clone()?;
        let since = self.verified?;
        let started = SystemTime::now();
        let changed = base
            .dir_cache()
            .changed_since(since.checked_sub(RESCAN_MARGIN).unwrap_or(since));
        self.verified = Some(started);
        if changed.is_empty() {
            return None;
        }
        let paths: Vec<PathBuf> = changed.into_iter().map(PathBuf::from).collect();
        Some(self.cycle(&paths, false))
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

    /// Whether the session's first cycle read `rel`, relative to the root,
    /// as it is now: `rel`, or when it is gone the nearest directory above
    /// it that is not, last changed status more than [`RESCAN_MARGIN`]
    /// before that cycle started. A watcher can report a change made before
    /// it started watching (FSEvents delivers each change that reaches it
    /// after its stream starts, and a write made just before can reach it
    /// later), which that cycle already read.
    fn read_by_first(&self, rel: &str) -> bool {
        let (Some(root), Some(first)) = (self.root(), self.first) else {
            return false;
        };
        let Some(before) = first.checked_sub(RESCAN_MARGIN) else {
            return false;
        };
        let mut path = root.join(rel);
        loop {
            if let Some(t) = crate::walk::changed_at(&path) {
                return t < before;
            }
            if path == root || !path.pop() {
                return false;
            }
        }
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
