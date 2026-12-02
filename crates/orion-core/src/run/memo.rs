//! What a cycle of a watch session ([`crate::watch`]) carries over from the
//! previous cycle: each directory's results of each stage, with what they
//! were computed from, so a stage reuses a result whose inputs are the same
//! instead of computing it again.
//!
//! A stage's result for a directory depends on what the stage is given and
//! on what its callbacks ask the host. The first is compared directly:
//!
//! - a directory's listings (the [`DirInfo`]s of its visit) by identity, as
//!   the directory cache lists a directory again only when a path in it
//!   changed;
//! - configurations, sources and contributions by value;
//! - the results of an earlier stage by the identity of the entry that holds
//!   them, so a stage reuses its result only when the stage before reused
//!   its own.
//!
//! The second is recorded while the callbacks run ([`Recorder`]): the paths
//! they read, which count as changed when a path that changed since the
//! previous cycle is the path, a directory above it or, for a directory read,
//! an entry of it ([`Changed`]); and the index lookups of resolution, which
//! are asked again of the new index and must find the same rules.
//!
//! A reused result is the result the stage would compute, so a cycle gives
//! what a fresh run gives on the same tree.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use orion_axl::{Contribution, Found};

use crate::config::{Config, LangConfig};
use crate::index::{Record, RuleIndex};
use crate::label::Label;
use crate::walk::{self, DirInfo};

use super::{Event, Generated, LangSources, Pending, Visited, find_in};

/// A path a callback read through its host, relative to the repository
/// root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Read {
    /// A file: its content, or whether the walk lists it.
    File(String),
    /// A directory's entries.
    Dir(String),
}

/// An index lookup of a callback and the rules it found.
#[derive(Debug, Clone)]
pub(super) struct Lookup {
    pub lang: String,
    pub imp: String,
    pub provider: String,
    pub from: Label,
    pub found: Vec<Found>,
}

/// What the callbacks of one directory's stage read through their hosts.
#[derive(Debug, Default)]
pub(super) struct Recorder {
    reads: Mutex<Vec<Read>>,
    lookups: Mutex<Vec<Lookup>>,
}

/// A recorder, in a cycle of a watch session; a run alone records nothing.
pub(super) type Rec = Option<Arc<Recorder>>;

/// Records that a callback read `read()`.
pub(super) fn note(rec: &Rec, read: impl FnOnce() -> Read) {
    if let Some(r) = rec {
        r.reads.lock().unwrap().push(read());
    }
}

/// Records an index lookup.
pub(super) fn note_lookup(rec: &Rec, lookup: impl FnOnce() -> Lookup) {
    if let Some(r) = rec {
        r.lookups.lock().unwrap().push(lookup());
    }
}

/// A path relative to the repository root, cleaned, `""` for the root.
pub(super) fn rel_path(path: &str) -> String {
    walk::join("", path)
}

/// What a stage's callbacks read, once they ran.
#[derive(Debug, Default)]
pub(super) struct Reads {
    paths: Vec<Read>,
    lookups: Vec<Lookup>,
}

impl Reads {
    /// What `rec` recorded.
    pub(super) fn of(rec: &Rec) -> Reads {
        match rec {
            None => Reads::default(),
            Some(r) => Reads {
                paths: std::mem::take(&mut r.reads.lock().unwrap()),
                lookups: std::mem::take(&mut r.lookups.lock().unwrap()),
            },
        }
    }

    /// Whether the reads would be answered as before: no path read changed
    /// and each lookup finds the same rules in `index`.
    fn same(&self, changed: &Changed, index: Option<&RuleIndex>) -> bool {
        if self.paths.iter().any(|r| changed.touches(r)) {
            return false;
        }
        match index {
            None => self.lookups.is_empty(),
            Some(ix) => self
                .lookups
                .iter()
                .all(|l| find_in(ix, &l.lang, &l.imp, &l.provider, &l.from) == l.found),
        }
    }
}

/// The paths that changed since the previous cycle, relative to the
/// repository root: those the watcher reported, the files the previous cycle
/// wrote, and the directories whose walk configuration changed.
#[derive(Debug, Default)]
pub(crate) struct Changed {
    paths: Vec<String>,
}

impl Changed {
    pub(crate) fn new(paths: impl IntoIterator<Item = String>) -> Changed {
        let mut paths: Vec<String> = paths.into_iter().map(|p| rel_path(&p)).collect();
        paths.sort();
        paths.dedup();
        Changed { paths }
    }

    /// Whether `read` may be answered differently now: a changed path is
    /// the path read or a directory above it, or, for a directory read, an
    /// entry of the directory.
    fn touches(&self, read: &Read) -> bool {
        let under = |p: &str, c: &str| {
            c.is_empty() || p == c || p.strip_prefix(c).is_some_and(|r| r.starts_with('/'))
        };
        match read {
            Read::File(p) => self.paths.iter().any(|c| under(p, c)),
            Read::Dir(p) => self
                .paths
                .iter()
                .any(|c| under(p, c) || (!c.is_empty() && walk::parent(c) == p)),
        }
    }
}

/// A directory's language configurations.
pub(super) struct ConfigureEntry {
    info: Arc<DirInfo>,
    parent: Vec<Arc<LangConfig>>,
    reads: Reads,
    pub out: (Vec<Arc<LangConfig>>, Vec<Event>, Vec<String>),
}

/// A directory's sources and their extractions.
pub(super) struct ExtractEntry {
    infos: Vec<Arc<DirInfo>>,
    enabled: Vec<bool>,
    pub srcs: Arc<Vec<LangSources>>,
    pub events: Vec<Event>,
}

/// What generating an updated directory produced.
pub(super) struct GenerateEntry {
    infos: Vec<Arc<DirInfo>>,
    config: Config,
    update: bool,
    srcs: Arc<Vec<LangSources>>,
    contributions: Vec<Arc<Vec<Contribution>>>,
    reads: Reads,
    pub events: Vec<Event>,
    pub walk_errors: Vec<String>,
    pub generated: Option<Generated>,
    pub index_dirs: Vec<String>,
    pub provided: Vec<Record>,
    pub pending: Vec<Pending>,
}

/// An updated directory's BUILD file merged before resolution.
pub(super) struct MergeEntry {
    generated: Arc<GenerateEntry>,
    pub visited: Visited,
    pub events: Vec<Event>,
}

/// A directory's index records.
pub(super) struct IndexEntry {
    infos: Vec<Arc<DirInfo>>,
    config: Config,
    update: bool,
    generated: Option<Arc<GenerateEntry>>,
    merged: Option<Arc<MergeEntry>>,
    reads: Reads,
    pub records: Vec<Record>,
    pub events: Vec<Event>,
}

/// An updated directory resolved.
pub(super) struct ResolveEntry {
    merged: Arc<MergeEntry>,
    reads: Reads,
    pub visited: Visited,
    pub events: Vec<Event>,
}

/// What emitting an updated directory's file printed, when it wrote
/// nothing.
pub(super) struct EmitEntry {
    resolved: Arc<ResolveEntry>,
    pub emitted: Result<super::Emission, String>,
}

/// Each directory's entries of one cycle, by directory.
#[derive(Default)]
pub(crate) struct Tables {
    configure: HashMap<String, Arc<ConfigureEntry>>,
    extract: HashMap<String, Arc<ExtractEntry>>,
    generate: HashMap<String, Arc<GenerateEntry>>,
    merge: HashMap<String, Arc<MergeEntry>>,
    index: HashMap<String, Arc<IndexEntry>>,
    resolve: HashMap<String, Arc<ResolveEntry>>,
    emit: HashMap<String, Arc<EmitEntry>>,
}

/// The entries of the previous cycle, those of this one as its stages run,
/// and what changed in between.
pub(crate) struct Memo {
    prev: Tables,
    next: Mutex<Tables>,
    changed: Changed,
}

/// Whether two lists of listings are the same listings.
fn same_infos(a: &[Arc<DirInfo>], b: &[Arc<DirInfo>]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| Arc::ptr_eq(x, y))
}

fn same_entry<T>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => Arc::ptr_eq(x, y),
        _ => false,
    }
}

impl Memo {
    pub(crate) fn new(prev: Tables, changed: Changed) -> Memo {
        Memo {
            prev,
            next: Mutex::default(),
            changed,
        }
    }

    /// This cycle's entries, for the next.
    pub(crate) fn take(&self) -> Tables {
        std::mem::take(&mut self.next.lock().unwrap())
    }

    pub(super) fn configured(
        &self,
        rel: &str,
        info: &Arc<DirInfo>,
        parent: &[Arc<LangConfig>],
    ) -> Option<Arc<ConfigureEntry>> {
        let e = self.prev.configure.get(rel)?;
        (Arc::ptr_eq(&e.info, info) && e.parent == parent && e.reads.same(&self.changed, None))
            .then(|| e.clone())
    }

    pub(super) fn configure_entry(
        &self,
        info: &Arc<DirInfo>,
        parent: &[Arc<LangConfig>],
        rec: &Rec,
        out: (Vec<Arc<LangConfig>>, Vec<Event>, Vec<String>),
    ) -> Arc<ConfigureEntry> {
        Arc::new(ConfigureEntry {
            info: info.clone(),
            parent: parent.to_vec(),
            reads: Reads::of(rec),
            out,
        })
    }

    pub(super) fn keep_configure(&self, rel: &str, e: Arc<ConfigureEntry>) {
        self.next
            .lock()
            .unwrap()
            .configure
            .insert(rel.to_owned(), e);
    }

    pub(super) fn extracted(
        &self,
        rel: &str,
        infos: &[Arc<DirInfo>],
        enabled: &[bool],
    ) -> Option<Arc<ExtractEntry>> {
        let e = self.prev.extract.get(rel)?;
        (same_infos(&e.infos, infos) && e.enabled == enabled).then(|| e.clone())
    }

    pub(super) fn keep_extract(
        &self,
        rel: &str,
        infos: &[Arc<DirInfo>],
        enabled: Vec<bool>,
        srcs: Arc<Vec<LangSources>>,
        events: Vec<Event>,
    ) -> Arc<ExtractEntry> {
        let e = Arc::new(ExtractEntry {
            infos: infos.to_vec(),
            enabled,
            srcs,
            events,
        });
        self.keep_extract_entry(rel, e.clone());
        e
    }

    pub(super) fn keep_extract_entry(&self, rel: &str, e: Arc<ExtractEntry>) {
        self.next.lock().unwrap().extract.insert(rel.to_owned(), e);
    }

    pub(super) fn generated(
        &self,
        rel: &str,
        infos: &[Arc<DirInfo>],
        config: &Config,
        update: bool,
        srcs: &Arc<Vec<LangSources>>,
        contributions: &[Arc<Vec<Contribution>>],
    ) -> Option<Arc<GenerateEntry>> {
        let e = self.prev.generate.get(rel)?;
        let hit = same_infos(&e.infos, infos)
            && e.update == update
            && (Arc::ptr_eq(&e.srcs, srcs) || e.srcs == *srcs)
            && e.contributions == contributions
            && e.config == *config
            && e.reads.same(&self.changed, None);
        hit.then(|| e.clone())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn generate_entry(
        &self,
        infos: &[Arc<DirInfo>],
        config: &Config,
        update: bool,
        srcs: &Arc<Vec<LangSources>>,
        contributions: &[Arc<Vec<Contribution>>],
        rec: &Rec,
        out: &super::GenOut,
    ) -> Arc<GenerateEntry> {
        Arc::new(GenerateEntry {
            infos: infos.to_vec(),
            config: config.clone(),
            update,
            srcs: srcs.clone(),
            contributions: contributions.to_vec(),
            reads: Reads::of(rec),
            events: out.events.clone(),
            walk_errors: out.walk_errors.clone(),
            generated: out.generated.clone(),
            index_dirs: out.index_dirs.clone(),
            provided: out.provided.clone(),
            pending: out.pending.clone(),
        })
    }

    pub(super) fn keep_generate(&self, rel: &str, e: Arc<GenerateEntry>) {
        self.next.lock().unwrap().generate.insert(rel.to_owned(), e);
    }

    pub(super) fn merged(
        &self,
        rel: &str,
        generated: &Arc<GenerateEntry>,
    ) -> Option<Arc<MergeEntry>> {
        let e = self.prev.merge.get(rel)?;
        Arc::ptr_eq(&e.generated, generated).then(|| e.clone())
    }

    pub(super) fn keep_merge(
        &self,
        rel: &str,
        generated: Arc<GenerateEntry>,
        visited: &Visited,
        events: Vec<Event>,
    ) -> Arc<MergeEntry> {
        let e = Arc::new(MergeEntry {
            generated,
            visited: visited.clone(),
            events,
        });
        self.keep_merge_entry(rel, e.clone());
        e
    }

    pub(super) fn keep_merge_entry(&self, rel: &str, e: Arc<MergeEntry>) {
        self.next.lock().unwrap().merge.insert(rel.to_owned(), e);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn indexed(
        &self,
        rel: &str,
        infos: &[Arc<DirInfo>],
        config: &Config,
        update: bool,
        generated: &Option<Arc<GenerateEntry>>,
        merged: &Option<Arc<MergeEntry>>,
    ) -> Option<Arc<IndexEntry>> {
        let e = self.prev.index.get(rel)?;
        let hit = same_infos(&e.infos, infos)
            && e.update == update
            && same_entry(&e.generated, generated)
            && same_entry(&e.merged, merged)
            && e.config == *config
            && e.reads.same(&self.changed, None);
        hit.then(|| e.clone())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn index_entry(
        &self,
        infos: &[Arc<DirInfo>],
        config: &Config,
        update: bool,
        generated: &Option<Arc<GenerateEntry>>,
        merged: &Option<Arc<MergeEntry>>,
        rec: &Rec,
        records: &[Record],
        events: &[Event],
    ) -> Arc<IndexEntry> {
        Arc::new(IndexEntry {
            infos: infos.to_vec(),
            config: config.clone(),
            update,
            generated: generated.clone(),
            merged: merged.clone(),
            reads: Reads::of(rec),
            records: records.to_vec(),
            events: events.to_vec(),
        })
    }

    pub(super) fn keep_index(&self, rel: &str, e: Arc<IndexEntry>) {
        self.next.lock().unwrap().index.insert(rel.to_owned(), e);
    }

    pub(super) fn resolved(
        &self,
        rel: &str,
        merged: &Arc<MergeEntry>,
        index: &RuleIndex,
    ) -> Option<Arc<ResolveEntry>> {
        let e = self.prev.resolve.get(rel)?;
        (Arc::ptr_eq(&e.merged, merged) && e.reads.same(&self.changed, Some(index)))
            .then(|| e.clone())
    }

    pub(super) fn keep_resolve(
        &self,
        rel: &str,
        merged: Arc<MergeEntry>,
        rec: &Rec,
        visited: &Visited,
        events: &[Event],
    ) -> Arc<ResolveEntry> {
        let e = Arc::new(ResolveEntry {
            merged,
            reads: Reads::of(rec),
            visited: visited.clone(),
            events: events.to_vec(),
        });
        self.keep_resolve_entry(rel, e.clone());
        e
    }

    pub(super) fn keep_resolve_entry(&self, rel: &str, e: Arc<ResolveEntry>) {
        self.next.lock().unwrap().resolve.insert(rel.to_owned(), e);
    }

    pub(super) fn emitted(
        &self,
        rel: &str,
        resolved: &Arc<ResolveEntry>,
    ) -> Option<Arc<EmitEntry>> {
        let e = self.prev.emit.get(rel)?;
        Arc::ptr_eq(&e.resolved, resolved).then(|| e.clone())
    }

    pub(super) fn keep_emit(
        &self,
        rel: &str,
        resolved: Arc<ResolveEntry>,
        emitted: Result<super::Emission, String>,
    ) {
        self.keep_emit_entry(rel, Arc::new(EmitEntry { resolved, emitted }));
    }

    pub(super) fn keep_emit_entry(&self, rel: &str, e: Arc<EmitEntry>) {
        self.next.lock().unwrap().emit.insert(rel.to_owned(), e);
    }
}

/// The stage entries holding an updated directory's results in a cycle of a
/// watch session. While `carried`, the results are the previous cycle's and
/// live only in the entries; the directory's own fields are filled from
/// them when a stage computes anew ([`super::Session::materialize`]).
#[derive(Default)]
pub(super) struct Entries {
    pub generated: Option<Arc<GenerateEntry>>,
    pub merged: Option<Arc<MergeEntry>>,
    pub resolved: Option<Arc<ResolveEntry>>,
    pub carried: bool,
}
