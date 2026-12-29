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
//! - configurations, sources, contributions and the directories below in
//!   which a language generated a rule by value;
//! - the results of an earlier stage by the identity of the entry that holds
//!   them, so a stage reuses its result only when the stage before reused
//!   its own.
//!
//! The second is recorded while the callbacks run ([`Recorder`]): the paths
//! they read, which count as changed when a path that changed since the
//! previous cycle is the path, a directory above it or, for a directory read,
//! an entry of it ([`Changed`]); and the index lookups of resolution, which
//! must find the same rules in the new index. An index of the same records
//! as the previous cycle's is that index, and answers every lookup as it
//! did; otherwise only lookups of the imports the changed records provide
//! are asked again, or all of them when a changed record takes part in
//! embedding or shares its label ([`Dirty`]). A lookup that met deferred
//! providers is asked again too when the imports their resolution looked
//! up are among those, and one that failed, on an import cycle, whenever
//! the index changed; asked again, it must give the same answer through
//! the same imports.
//!
//! A reused result is the result the stage would compute, so a cycle gives
//! what a fresh run gives on the same tree.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use orion_axl::report::CodedFailure;
use orion_axl::values::{ImportSpec, lang_name};
use orion_axl::{Contribution, FindAnswer, GeneratedDirs};

use crate::config::{Config, LangConfig};
use crate::failure::Coded;
use crate::index::{Origin, Record, RuleIndex};
use crate::label::Label;
use crate::walk::{self, DirInfo};

use super::{Below, Event, Generated, LangSources, Pending, Visited, find_in};

/// A path a callback read through its host, relative to the repository
/// root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Read {
    /// A file: its content, or whether the walk lists it.
    File(String),
    /// A directory's entries.
    Dir(String),
}

/// An index lookup of a callback, what it answered, and the imports the
/// deferred providers it met looked up.
#[derive(Debug, Clone)]
pub(super) struct Lookup {
    pub lang: String,
    pub imp: String,
    pub provider: Option<String>,
    pub from_lang: String,
    pub from: Label,
    pub multiple: bool,
    pub lacking: bool,
    pub answer: Result<(FindAnswer, Vec<ImportSpec>), CodedFailure>,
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
    /// and each lookup finds the same rules in `index`, asked again unless
    /// `dirty` says its import's answer is the same.
    fn same(&self, changed: &Changed, index: Option<(&RuleIndex, &Dirty)>) -> bool {
        if self.paths.iter().any(|r| changed.touches(r)) {
            return false;
        }
        let Some((ix, dirty)) = index else {
            return self.lookups.is_empty();
        };
        self.lookups.iter().all(|l| {
            let clean = match (dirty, &l.answer) {
                (Dirty::All, _) => false,
                (Dirty::Specs(specs), Err(_)) => specs.is_empty(),
                (Dirty::Specs(specs), Ok((_, nested))) => {
                    !specs.contains(&ImportSpec {
                        lang: lang_name(&l.lang),
                        imp: l.imp.clone(),
                    }) && !nested.iter().any(|s| specs.contains(s))
                }
            };
            clean
                || find_in(
                    ix,
                    &l.lang,
                    &l.imp,
                    super::find_scope(l.provider.as_deref(), &l.from_lang),
                    &l.from,
                    l.multiple,
                    l.lacking,
                ) == l.answer
        })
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
    pub out: (Vec<Arc<LangConfig>>, Vec<Event>, Vec<Coded>),
}

/// A directory's sources.
pub(super) struct ExtractEntry {
    infos: Vec<Arc<DirInfo>>,
    enabled: Vec<bool>,
    pub srcs: Arc<Vec<LangSources>>,
}

/// What generating an updated directory produced.
pub(super) struct GenerateEntry {
    infos: Vec<Arc<DirInfo>>,
    config: Config,
    update: bool,
    srcs: Arc<Vec<LangSources>>,
    contributions: Vec<Arc<Vec<Contribution>>>,
    generated_dirs: Arc<GeneratedDirs>,
    reads: Reads,
    pub events: Vec<Event>,
    pub walk_errors: Vec<Coded>,
    pub generated: Option<Generated>,
    pub index_dirs: Vec<String>,
    pub provided: Vec<Record>,
    pub pending: Vec<Pending>,
    /// The directories in which a language generated a rule, this one and
    /// those below, as generation passes them up.
    pub generated_dirs_out: Arc<GeneratedDirs>,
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

/// Which imports the index may answer differently than the previous
/// cycle's.
#[derive(Debug, Default)]
enum Dirty {
    /// Any.
    #[default]
    All,
    /// Only these.
    Specs(HashSet<ImportSpec>),
}

impl Dirty {
    /// The imports an index of `now` may answer differently than one of
    /// `prev`: those the records only one has provide or lack. An index answers an import
    /// with the records providing it, in order, and their embeds, and a rule
    /// of a label already indexed is dropped; so a changed rule that embeds
    /// or is embedded, that shares its label with another rule, or a change
    /// in the order of the records both have, may change any answer. What
    /// `ctx.targets.provide` declares takes no part in either.
    fn between(prev: &[Record], now: &[Record]) -> Dirty {
        let mut count: HashMap<&Record, i64> = HashMap::new();
        for r in prev {
            *count.entry(r).or_default() += 1;
        }
        for r in now {
            *count.entry(r).or_default() -= 1;
        }
        let changed: Vec<&Record> = count
            .iter()
            .filter(|(_, n)| **n != 0)
            .map(|(r, _)| *r)
            .collect();
        let kept_prev = prev.iter().filter(|r| count[r] == 0);
        if !kept_prev.eq(now.iter().filter(|r| count[r] == 0)) {
            return Dirty::All;
        }
        if changed.is_empty() {
            return Dirty::Specs(HashSet::new());
        }
        let rule = |r: &Record| r.origin == Origin::Rule;
        let labels: HashSet<&Label> = changed
            .iter()
            .filter(|r| rule(r))
            .map(|r| &r.label)
            .collect();
        let tangled = changed.iter().any(|r| !r.embeds.is_empty())
            || prev.iter().chain(now).any(|r| {
                r.embeds.iter().any(|e| labels.contains(e))
                    || (count[r] == 0 && rule(r) && labels.contains(&r.label))
            });
        if tangled {
            return Dirty::All;
        }
        Dirty::Specs(
            changed
                .iter()
                .flat_map(|r| {
                    let lacking = r.lacking.iter().map(|l| &l.import);
                    r.imported_as.iter().chain(lacking).cloned()
                })
                .collect(),
        )
    }
}

/// A finished index, with the records it was built from and what finishing
/// it logged.
pub(super) struct Finished {
    records: Vec<Record>,
    pub index: Arc<RuleIndex>,
    pub log: Vec<crate::failure::Note>,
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
    finished: Option<Arc<Finished>>,
}

/// The entries of the previous cycle, those of this one as its stages run,
/// and what changed in between.
pub(crate) struct Memo {
    prev: Tables,
    next: Mutex<Tables>,
    changed: Changed,
    /// Which imports this cycle's index may answer differently than the
    /// previous cycle's, once it is finished.
    dirty: Mutex<Dirty>,
}

/// Whether two language configurations hold the same values and data.
fn same_config(a: &LangConfig, b: &LangConfig) -> bool {
    a.values == b.values
        && (a.data == b.data
            || matches!((a.data.entries(), b.data.entries()), (Ok(x), Ok(y)) if x == y))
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
            dirty: Mutex::default(),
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

    /// The entry of directory `rel` configured anew to `out`. A language's
    /// configuration equal in value to the one the previous cycle gave it is
    /// that configuration: its `ctx.data` layer is compared by identity
    /// downstream, so keeping it keeps the directories below unchanged.
    pub(super) fn configure_entry(
        &self,
        rel: &str,
        info: &Arc<DirInfo>,
        parent: &[Arc<LangConfig>],
        rec: &Rec,
        mut out: (Vec<Arc<LangConfig>>, Vec<Event>, Vec<Coded>),
    ) -> Arc<ConfigureEntry> {
        if let Some(prev) = self.prev.configure.get(rel) {
            for (new, old) in out.0.iter_mut().zip(&prev.out.0) {
                if same_config(new, old) {
                    *new = old.clone();
                }
            }
        }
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
    ) -> Arc<ExtractEntry> {
        let e = Arc::new(ExtractEntry {
            infos: infos.to_vec(),
            enabled,
            srcs,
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
        below: &Below<'_>,
    ) -> Option<Arc<GenerateEntry>> {
        let e = self.prev.generate.get(rel)?;
        let hit = same_infos(&e.infos, infos)
            && e.update == update
            && (Arc::ptr_eq(&e.srcs, srcs) || e.srcs == *srcs)
            && e.contributions == below.contributions
            && (Arc::ptr_eq(&e.generated_dirs, below.generated_dirs)
                || e.generated_dirs == *below.generated_dirs)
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
        below: &Below<'_>,
        rec: &Rec,
        out: &super::GenOut,
    ) -> Arc<GenerateEntry> {
        Arc::new(GenerateEntry {
            infos: infos.to_vec(),
            config: config.clone(),
            update,
            srcs: srcs.clone(),
            contributions: below.contributions.to_vec(),
            generated_dirs: below.generated_dirs.clone(),
            reads: Reads::of(rec),
            events: out.events.clone(),
            walk_errors: out.walk_errors.clone(),
            generated: out.generated.clone(),
            index_dirs: out.index_dirs.clone(),
            provided: out.provided.clone(),
            pending: out.pending.clone(),
            generated_dirs_out: out.generated_dirs.clone(),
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

    /// The index of the records `index` holds, finished, and what finishing
    /// it logged: the previous cycle's when the records are the same.
    pub(super) fn finish(&self, mut index: RuleIndex) -> Arc<Finished> {
        let (finished, dirty) = match &self.prev.finished {
            Some(f) if f.records == index.records() => (f.clone(), Dirty::Specs(HashSet::new())),
            prev => {
                let records = index.records().to_vec();
                let dirty = match prev {
                    Some(f) => Dirty::between(&f.records, &records),
                    None => Dirty::All,
                };
                let mut log = Vec::new();
                index.finish(&mut log);
                let f = Arc::new(Finished {
                    records,
                    index: Arc::new(index),
                    log,
                });
                (f, dirty)
            }
        };
        *self.dirty.lock().unwrap() = dirty;
        self.next.lock().unwrap().finished = Some(finished.clone());
        finished
    }

    pub(super) fn resolved(
        &self,
        rel: &str,
        merged: &Arc<MergeEntry>,
        index: &RuleIndex,
    ) -> Option<Arc<ResolveEntry>> {
        let e = self.prev.resolve.get(rel)?;
        let dirty = self.dirty.lock().unwrap();
        (Arc::ptr_eq(&e.merged, merged) && e.reads.same(&self.changed, Some((index, &dirty))))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name: &str, imp: &str, embeds: &[&str]) -> Record {
        Record {
            label: Label::parse(&format!("//p:{name}")).unwrap(),
            kind: "lib".into(),
            imported_as: vec![ImportSpec {
                lang: "l".into(),
                imp: imp.into(),
            }],
            embeds: embeds
                .iter()
                .map(|e| Label::parse(&format!("//p:{e}")).unwrap())
                .collect(),
            lang: "l".into(),
            origin: Origin::Rule,
            lacking: Vec::new(),
        }
    }

    fn specs(d: Dirty) -> Option<Vec<String>> {
        match d {
            Dirty::All => None,
            Dirty::Specs(s) => {
                let mut v: Vec<String> = s.into_iter().map(|s| s.imp).collect();
                v.sort();
                Some(v)
            }
        }
    }

    #[test]
    fn dirty_imports_are_those_of_changed_records_unless_embeds_labels_or_order_tangle_them() {
        let (a, b, c) = (
            record("a", "x", &[]),
            record("b", "y", &[]),
            record("c", "z", &[]),
        );
        let prev = vec![a.clone(), b.clone()];
        assert_eq!(specs(Dirty::between(&prev, &prev)), Some(vec![]));
        assert_eq!(
            specs(Dirty::between(&prev, &[a.clone(), c.clone()])),
            Some(vec!["y".into(), "z".into()])
        );
        assert_eq!(
            specs(Dirty::between(&prev, &[b.clone(), a.clone()])),
            None,
            "reordered"
        );
        let embedding = record("e", "w", &["a"]);
        assert_eq!(
            specs(Dirty::between(&prev, &[a.clone(), b.clone(), embedding])),
            None,
            "embeds"
        );
        let embedded = vec![b.clone(), record("e", "w", &["b"])];
        assert_eq!(
            specs(Dirty::between(
                &embedded,
                &[record("b", "v", &[]), record("e", "w", &["b"])]
            )),
            None,
            "embedded"
        );
        assert_eq!(
            specs(Dirty::between(
                &embedded,
                &[b.clone(), record("e", "w", &["b"]), c]
            )),
            Some(vec!["z".into()]),
            "an unrelated record added"
        );
        let twin = record("a", "v", &[]);
        assert_eq!(
            specs(Dirty::between(&prev, &[a.clone(), b.clone(), twin])),
            None,
            "a label indexed twice"
        );
        let provided = |imp: &str, origin: Origin, label: Label| Record {
            origin,
            label,
            ..record("a", imp, &[])
        };
        let deferred = |imp: &str| {
            provided(
                imp,
                Origin::Deferred(Arc::new(crate::index::Deferred {
                    import: orion_axl::values::Import {
                        lang: "l".into(),
                        imp: imp.into(),
                        optional: false,
                        multiple: false,
                        ancestor: false,
                        src: None,
                    },
                    resolve: Arc::default(),
                    resolution: crate::config::Resolution::default(),
                })),
                Label::new("", "p", ""),
            )
        };
        let named_a = provided("u", Origin::Provided, a.label.clone());
        let declared = vec![a.clone(), deferred("d1"), deferred("d2")];
        assert_eq!(
            specs(Dirty::between(
                &declared,
                &[a.clone(), deferred("d1"), deferred("d3")]
            )),
            Some(vec!["d2".into(), "d3".into()]),
            "deferred providers of one package share its label"
        );
        assert_eq!(
            specs(Dirty::between(&prev, &[a.clone(), b.clone(), named_a])),
            Some(vec!["u".into()]),
            "a provider named by a rule's label"
        );
        let lacking = Record {
            lacking: vec![crate::index::Lacking {
                import: ImportSpec {
                    lang: "l".into(),
                    imp: "f".into(),
                },
                file: "f.json".into(),
                attrs: Vec::new(),
            }],
            ..b.clone()
        };
        assert_eq!(
            specs(Dirty::between(&prev, &[a, lacking])),
            Some(vec!["f".into(), "y".into()]),
            "an import a rule lacks"
        );
    }
}
