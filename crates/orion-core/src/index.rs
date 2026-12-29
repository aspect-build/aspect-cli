//! The rule index: Gazelle's `resolve.RuleIndex`, its storage and lookup.
//!
//! The index is one for the whole run, keyed by import: an import's language
//! (`generate.Symbol`'s first argument, Gazelle's `ImportSpec.Lang`) is a
//! namespace of imports, not the language that indexed the rule, so any
//! language may provide imports of any import language. A lookup reads the
//! records of every language but those a Gazelle language keeps to itself,
//! or those of the one language it names ([`Scope`]).
//!
//! Rules enter the index as [`Record`]s: a generated rule with what it
//! `provides`, or a rule its language's `imports` callback describes. Once
//! every directory is indexed, [`RuleIndex::finish`] closes each rule's
//! embeds over rules of its own language and maps each import to the rules
//! that provide it; an embedded rule is reachable only through the rule that
//! embeds it.
//!
//! What `ctx.targets.provide` declares enters as records too, outside the
//! rules: a provider named by label ([`Origin::Provided`]) or a deferred
//! provider, an import to resolve ([`Origin::Deferred`]). Each is indexed by
//! its own imports and takes no part in embedding. A provider named by label
//! never replaces a rule of its label as a second rule of a label is
//! dropped, and provides an import once with a rule of its label, as the
//! rule: an import of one rule takes the rules that provide it before any
//! other provider ([`crate::lookup`]).
//!
//! A generated rule's record also carries the imports its language declared
//! it provides through files it lacks once merged ([`Lacking`],
//! [`crate::provides`]). They are not among the imports the rule is indexed
//! by; [`RuleIndex::lacking`] finds them, so a language can tell an importer
//! which rule lacks the file.
//!
//! Resolution policy is not here: the default chain is AXL, `resolution` of
//! `@aspect//generate/resolve.axl`, and reaches the index through `ctx.find`, which
//! resolves the deferred providers it meets ([`crate::lookup`]).

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use orion_axl::host::LackingAttr;
use orion_axl::values::{Import, ImportSpec};

use crate::config::{Resolution, ResolveConfig};
use crate::failure::{self, Note};
use crate::label::Label;
use crate::lookup;

/// What put a record in the index.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Origin {
    /// A rule.
    Rule,
    /// `ctx.targets.provide` naming a file or target: the record's label.
    Provided,
    /// `ctx.targets.provide` naming an import: a deferred provider, which
    /// provides whatever the import resolves to in the record's package.
    Deferred(Arc<Deferred>),
}

/// A deferred provider: the import, and the `resolve` directives in effect
/// in the directory that declared it, as its language matches them.
#[derive(Debug, PartialEq, Eq)]
pub struct Deferred {
    pub import: Import,
    pub resolve: Arc<ResolveConfig>,
    /// How the declaring language resolves.
    pub resolution: Resolution,
}

/// Hashes the import only; equal providers have equal imports.
impl Hash for Deferred {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let i = &self.import;
        (&i.lang, &i.imp, i.optional, i.multiple, i.ancestor, &i.src).hash(state);
    }
}

/// A rule in the index, or a provider `ctx.targets.provide` declared.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Record {
    /// The rule's label; a deferred provider's is its package's, with no
    /// name.
    pub label: Label,
    pub kind: String,
    /// The imports other rules may name it by.
    pub imported_as: Vec<ImportSpec>,
    /// The labels of the rules it embeds.
    pub embeds: Vec<Label>,
    /// The language that indexed it.
    pub lang: String,
    pub origin: Origin,
    /// The imports its language declared it provides through files it lacks
    /// (a generated rule's only).
    pub lacking: Vec<Lacking>,
}

/// An import a generated rule's language declared it provides through a
/// file (`generate.Symbol(..., file = ...)`) that the rule, as merged, lacks.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Lacking {
    pub import: ImportSpec,
    /// The file, relative to the rule's package.
    pub file: String,
    /// The attributes of the generated rule that list the file, each with
    /// why the merge left its value as it is and the value.
    pub attrs: Vec<LackingAttr>,
}

/// A provider of an import in the index.
#[derive(Debug, Clone)]
pub enum Provider<'a> {
    /// A rule.
    Rule(FindResult),
    /// A target or file `ctx.targets.provide` named.
    Named(FindResult),
    /// A deferred provider, its record.
    Deferred(&'a Record, &'a Arc<Deferred>),
}

/// A rule an import resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FindResult {
    pub label: Label,
    /// The rules it embeds, transitively.
    pub embeds: Vec<Label>,
}

impl FindResult {
    /// Whether the result is the rule `from`, or embeds it.
    pub fn is_self_import(&self, from: &Label) -> bool {
        from.same(&self.label) || self.embeds.iter().any(|e| from.same(e))
    }
}

/// An import a record provides, as [`RuleIndex::finish`] lists it: the
/// providing record, and the import itself as position `pos` of record
/// `src`'s `imported_as`, the provider's own or that of a rule it embeds.
#[derive(Debug, Clone, Copy)]
struct Provides {
    record: u32,
    src: u32,
    pos: u32,
}

/// Whose records a lookup reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope<'a> {
    /// Those language `.0` indexed, as a lookup naming it as the provider
    /// reads them, as Gazelle's `FindRulesByImport` does.
    Of(&'a str),
    /// Those a lookup of language `.0` naming no provider reads: its own and
    /// those of every language that does not keep its records to itself
    /// ([`RuleIndex::set_private`]).
    For(&'a str),
}

/// The index of a run.
///
/// Its tables refer to imports by their place in the records rather than
/// copying them: a repository's rules provide hundreds of thousands of
/// imports, and the records hold them already.
#[derive(Debug, Default)]
pub struct RuleIndex {
    records: Vec<Record>,
    by_label: BTreeMap<Label, usize>,
    /// The rules each rule embeds, transitively; a rule embedding none has
    /// no entry.
    embeds: BTreeMap<Label, Vec<Label>>,
    /// The imports each rule takes from the rules it embeds, after its own,
    /// as (record, position in its `imported_as`); a rule taking none has no
    /// entry.
    inherited: BTreeMap<usize, Vec<(u32, u32)>>,
    embedded: BTreeSet<Label>,
    /// Each import's providers, in index order, sorted by import.
    by_import: Vec<Provides>,
    /// For each import, the rules lacking it: the record's and the
    /// [`Lacking`]'s positions.
    by_lacking: BTreeMap<ImportSpec, Vec<(usize, usize)>>,
    /// The deferred providers resolved so far.
    pub(crate) resolved: lookup::Cache,
    /// The languages that keep their records to themselves: those that
    /// resolve as Gazelle languages ([`crate::config::Resolution::Gazelle`]).
    private: BTreeSet<String>,
}

impl RuleIndex {
    /// Adds a record. Records must all be added before [`RuleIndex::finish`].
    pub fn add(&mut self, record: Record) {
        self.records.push(record);
    }

    /// Keeps the records of languages `langs` to lookups of their own, or
    /// naming them ([`Scope`]). Set before [`RuleIndex::finish`].
    pub fn set_private(&mut self, langs: impl IntoIterator<Item = String>) {
        self.private = langs.into_iter().collect();
    }

    /// Whether a lookup in `scope` reads the records of language `lang`.
    pub fn reads(&self, scope: Scope<'_>, lang: &str) -> bool {
        match scope {
            Scope::Of(l) => l == lang,
            Scope::For(l) => l == lang || !self.private.contains(lang),
        }
    }

    /// The records added, in order.
    pub fn records(&self) -> &[Record] {
        &self.records
    }

    /// Builds the lookup tables. A second rule with a label already indexed
    /// is dropped with a message in `log`, its lacking imports with it. A
    /// provider named by label provides an import once with a rule or
    /// another provider of its label, whichever languages indexed them, as
    /// the rule when there is one.
    pub fn finish(&mut self, log: &mut Vec<Note>) {
        let mut kept = Vec::with_capacity(self.records.len());
        for r in std::mem::take(&mut self.records) {
            if r.origin != Origin::Rule {
                kept.push(r);
                continue;
            }
            if self.by_label.contains_key(&r.label) {
                log.push(Note {
                    subject: Some(r.label.pkg.clone()),
                    ..Note::coded(
                        failure::DUPLICATE_LABEL,
                        format!("multiple rules found with label {}", r.label),
                    )
                });
                kept.push(r);
                continue;
            }
            self.by_label.insert(r.label.clone(), kept.len());
            kept.push(r);
        }
        self.records = kept;
        let mut done = BTreeSet::new();
        for i in 0..self.records.len() {
            if self.records[i].origin == Origin::Rule {
                self.collect_embeds(i, &mut done);
            }
        }
        let mut provides = Vec::new();
        for (i, r) in self.records.iter().enumerate() {
            let imports: Vec<(u32, u32)> = match r.origin {
                Origin::Rule if self.embedded.contains(&r.label) => continue,
                Origin::Rule => self.imports_of(self.by_label[&r.label]).collect(),
                _ => own_imports(i, r).collect(),
            };
            let mut seen = BTreeSet::new();
            for (src, pos) in imports {
                if seen.insert(self.spec(src, pos)) {
                    provides.push(Provides {
                        record: index_u32(i),
                        src,
                        pos,
                    });
                }
            }
            if r.origin == Origin::Rule && self.by_label.get(&r.label) == Some(&i) {
                for (j, l) in r.lacking.iter().enumerate() {
                    self.by_lacking
                        .entry(l.import.clone())
                        .or_default()
                        .push((i, j));
                }
            }
        }
        // A record's imports are unique, so ordering by record within an
        // import keeps index order.
        provides.sort_unstable_by(|a, b| {
            self.spec(a.src, a.pos)
                .cmp(self.spec(b.src, b.pos))
                .then(a.record.cmp(&b.record))
        });
        if self.records.iter().any(|r| r.origin == Origin::Provided) {
            provides = self.drop_named_twice(provides);
        }
        self.by_import = provides;
    }

    /// `provides`, sorted by import, without the second of two providers of
    /// one import with one label, read by the same lookups, when either is
    /// named by label: a rule takes the earlier one's place, a named
    /// provider is dropped.
    fn drop_named_twice(&self, provides: Vec<Provides>) -> Vec<Provides> {
        let named = |o: &Origin| *o == Origin::Provided;
        let mut out: Vec<Provides> = Vec::with_capacity(provides.len());
        let mut start = 0;
        let mut import = None;
        for p in provides {
            let r = &self.records[p.record as usize];
            let spec = self.spec(p.src, p.pos);
            if import != Some(spec) {
                start = out.len();
                import = Some(spec);
            }
            let twice = out[start..].iter().position(|o| {
                let other = &self.records[o.record as usize];
                other.label == r.label
                    && (other.lang == r.lang
                        || !self.private.contains(&other.lang) && !self.private.contains(&r.lang))
                    && (named(&r.origin) || named(&other.origin))
            });
            match twice {
                None => out.push(p),
                Some(k) if r.origin == Origin::Rule => out[start + k] = p,
                Some(_) => {}
            }
        }
        out
    }

    /// The import at position `pos` of record `src`'s `imported_as`.
    fn spec(&self, src: u32, pos: u32) -> &ImportSpec {
        &self.records[src as usize].imported_as[pos as usize]
    }

    /// Rule `i`'s imports: its own, then those it takes from the rules it
    /// embeds.
    fn imports_of(&self, i: usize) -> impl Iterator<Item = (u32, u32)> + '_ {
        own_imports(i, &self.records[i])
            .chain(self.inherited.get(&i).into_iter().flatten().copied())
    }

    fn collect_embeds(&mut self, i: usize, done: &mut BTreeSet<Label>) {
        let label = self.records[i].label.clone();
        if !done.insert(label.clone()) {
            return;
        }
        let embeds = self.records[i].embeds.clone();
        if !embeds.is_empty() {
            self.embeds.insert(label.clone(), embeds.clone());
        }
        for e in embeds {
            let Some(&j) = self.by_label.get(&e) else {
                continue;
            };
            self.collect_embeds(j, done);
            if self.records[j].lang == self.records[i].lang {
                self.embedded.insert(e.clone());
                let more = self.embeds.get(&e).cloned().unwrap_or_default();
                self.embeds.entry(label.clone()).or_default().extend(more);
            }
            let more: Vec<(u32, u32)> = self.imports_of(j).collect();
            self.inherited.entry(i).or_default().extend(more);
        }
    }

    /// The providers of `imp`, in index order.
    fn provided(&self, imp: &ImportSpec) -> &[Provides] {
        let spec = |p: &Provides| self.spec(p.src, p.pos);
        let from = self.by_import.partition_point(|p| spec(p) < imp);
        let rest = &self.by_import[from..];
        &rest[..rest.partition_point(|p| spec(p) == imp)]
    }

    /// The providers of `imp` a lookup in `scope` reads, in index order.
    pub fn providers<'a>(
        &'a self,
        imp: &ImportSpec,
        scope: Scope<'a>,
    ) -> impl Iterator<Item = Provider<'a>> + 'a {
        self.provided(imp)
            .iter()
            .map(|p| &self.records[p.record as usize])
            .filter(move |r| self.reads(scope, &r.lang))
            .map(|r| {
                let found = || FindResult {
                    label: r.label.clone(),
                    embeds: self.embeds.get(&r.label).cloned().unwrap_or_default(),
                };
                match &r.origin {
                    Origin::Rule => Provider::Rule(found()),
                    Origin::Provided => Provider::Named(found()),
                    Origin::Deferred(d) => Provider::Deferred(r, d),
                }
            })
    }

    /// The rules lacking `imp` a lookup in `scope` reads, in index order,
    /// each with what it lacks.
    pub fn lacking<'a>(
        &'a self,
        imp: &ImportSpec,
        scope: Scope<'a>,
    ) -> impl Iterator<Item = (FindResult, &'a Lacking)> + 'a {
        self.by_lacking
            .get(imp)
            .into_iter()
            .flatten()
            .map(|&(i, j)| (&self.records[i], j))
            .filter(move |(r, _)| self.reads(scope, &r.lang))
            .map(|(r, j)| {
                let found = FindResult {
                    label: r.label.clone(),
                    embeds: self.embeds.get(&r.label).cloned().unwrap_or_default(),
                };
                (found, &r.lacking[j])
            })
    }

    /// The rules and providers named by label that provide `imp` a lookup
    /// in `scope` reads, deferred providers left out.
    pub fn find(&self, imp: &ImportSpec, scope: Scope<'_>) -> Vec<FindResult> {
        self.providers(imp, scope)
            .filter_map(|p| match p {
                Provider::Rule(f) | Provider::Named(f) => Some(f),
                Provider::Deferred(..) => None,
            })
            .collect()
    }
}

/// Record `i`'s own imports, as (record, position).
fn own_imports(i: usize, r: &Record) -> impl Iterator<Item = (u32, u32)> + use<> {
    let i = index_u32(i);
    (0..index_u32(r.imported_as.len())).map(move |pos| (i, pos))
}

fn index_u32(i: usize) -> u32 {
    u32::try_from(i).expect("an index holds fewer than 2^32 records and imports")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(lang: &str, imp: &str) -> ImportSpec {
        ImportSpec {
            lang: lang.into(),
            imp: imp.into(),
        }
    }

    fn record(pkg: &str, name: &str, imps: &[&str], embeds: &[&str]) -> Record {
        Record {
            label: Label::new("", pkg, name),
            kind: "k".into(),
            imported_as: imps.iter().map(|i| spec("x", i)).collect(),
            embeds: embeds.iter().map(|e| Label::parse(e).unwrap()).collect(),
            lang: "x".into(),
            origin: Origin::Rule,
            lacking: Vec::new(),
        }
    }

    #[test]
    fn embedded_rules_resolve_through_their_embedder() {
        let mut ix = RuleIndex::default();
        ix.add(record("a", "lib", &["a"], &["//a:inner"]));
        ix.add(record("a", "inner", &["inner"], &[]));
        ix.add(record("b", "b", &["b"], &[]));
        let mut log = Vec::new();
        ix.finish(&mut log);
        assert!(log.is_empty());
        let found = ix.find(&spec("x", "inner"), Scope::Of("x"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].label.to_string(), "//a:lib");
        assert_eq!(
            ix.find(&spec("x", "b"), Scope::Of("x"))[0]
                .label
                .to_string(),
            "//b"
        );
        let inside = Label::new("", "a", "inner");
        assert!(ix.find(&spec("x", "a"), Scope::Of("x"))[0].is_self_import(&inside));
        assert!(ix.find(&spec("x", "b"), Scope::Of("y")).is_empty());
    }

    #[test]
    fn a_provider_named_by_label_keeps_its_imports_and_a_rule_of_its_label_its_own() {
        let mut ix = RuleIndex::default();
        let named = |name: &str, imps: &[&str]| Record {
            origin: Origin::Provided,
            ..record("a", name, imps, &[])
        };
        ix.add(named("lib", &["fallback", "a/lib"]));
        ix.add(named("lib", &["more"]));
        ix.add(record("a", "lib", &["a/lib"], &["//a:inner"]));
        ix.add(record("a", "inner", &["inner"], &[]));
        let mut log = Vec::new();
        ix.finish(&mut log);
        assert!(log.is_empty(), "{log:?}");
        let one = |imp: &str| -> Vec<String> {
            ix.find(&spec("x", imp), Scope::Of("x"))
                .iter()
                .map(|f| f.label.to_string())
                .collect()
        };
        assert_eq!(one("a/lib"), ["//a:lib"], "found once");
        assert!(
            matches!(
                ix.providers(&spec("x", "a/lib"), Scope::Of("x"))
                    .collect::<Vec<_>>()[..],
                [Provider::Rule(_)]
            ),
            "as the rule"
        );
        assert_eq!(one("fallback"), ["//a:lib"]);
        assert_eq!(one("more"), ["//a:lib"]);
        assert_eq!(one("inner"), ["//a:lib"], "the rule's embeds still close");
        let inside = Label::new("", "a", "inner");
        assert!(ix.find(&spec("x", "fallback"), Scope::Of("x"))[0].is_self_import(&inside));
    }
    #[test]
    fn a_provider_named_by_label_and_another_languages_rule_of_its_label_provide_once() {
        for (private, named_first) in [(false, false), (false, true), (true, false), (true, true)] {
            let mut ix = RuleIndex::default();
            if private {
                ix.set_private(["ra".to_owned()]);
            }
            let rule = Record {
                lang: "ra".into(),
                ..record("a", "lib", &["t"], &[])
            };
            let named = Record {
                lang: "rb".into(),
                origin: Origin::Provided,
                ..record("a", "lib", &["t", "u"], &[])
            };
            if named_first {
                ix.add(named);
                ix.add(rule);
            } else {
                ix.add(rule);
                ix.add(named);
            }
            let mut log = Vec::new();
            ix.finish(&mut log);
            assert!(log.is_empty(), "{log:?}");
            let kinds = |imp: &str, scope: Scope<'_>| -> Vec<String> {
                ix.providers(&spec("x", imp), scope)
                    .map(|p| match p {
                        Provider::Rule(f) => format!("rule {}", f.label),
                        Provider::Named(f) => format!("named {}", f.label),
                        Provider::Deferred(..) => "deferred".into(),
                    })
                    .collect()
            };
            let case = format!("private: {private}, named_first: {named_first}");
            assert_eq!(kinds("t", Scope::Of("ra")), ["rule //a:lib"], "{case}");
            assert_eq!(kinds("u", Scope::For("rb")), ["named //a:lib"], "{case}");
            if private {
                assert_eq!(
                    kinds("t", Scope::For("rb")),
                    ["named //a:lib"],
                    "{case}: ra's rule is ra's own"
                );
                assert_eq!(kinds("t", Scope::Of("rb")), ["named //a:lib"], "{case}");
            } else {
                assert_eq!(kinds("t", Scope::For("rc")), ["rule //a:lib"], "{case}");
                assert!(kinds("t", Scope::Of("rb")).is_empty(), "{case}");
            }
        }
    }

    #[test]
    fn a_lookup_reads_every_language_but_those_another_keeps_private_unless_it_names_one() {
        let mut ix = RuleIndex::default();
        ix.set_private(["rc".to_owned()]);
        for (pkg, lang) in [("a", "ra"), ("b", "rb"), ("c", "rc")] {
            ix.add(Record {
                lang: lang.into(),
                ..record(pkg, pkg, &["t"], &[])
            });
        }
        ix.finish(&mut Vec::new());
        let labels = |scope: Scope<'_>| -> Vec<String> {
            ix.find(&spec("x", "t"), scope)
                .iter()
                .map(|f| f.label.to_string())
                .collect()
        };
        assert_eq!(labels(Scope::For("ra")), ["//a", "//b"]);
        assert_eq!(labels(Scope::For("rc")), ["//a", "//b", "//c"]);
        assert_eq!(labels(Scope::For("rd")), ["//a", "//b"]);
        assert_eq!(labels(Scope::Of("rb")), ["//b"]);
        assert_eq!(labels(Scope::Of("rc")), ["//c"]);
        assert!(labels(Scope::Of("x")).is_empty());
    }

    #[test]
    fn a_rule_lacking_an_import_is_found_apart_from_its_providers() {
        let mut ix = RuleIndex::default();
        let file = starlark_cst::parse("BUILD", "srcs = []\n").unwrap();
        let starlark_cst::Expr::Assign(value) = &file.stmts[0] else {
            panic!()
        };
        let srcs = LackingAttr {
            attr: "srcs".into(),
            kept_by: Some(orion_axl::ownership::KeptBy::Attr),
            value: orion_axl::view::ExprValue::new(value.rhs.clone()),
        };
        let lacking = |pkg: &str, imp: &str| Record {
            lacking: vec![Lacking {
                import: spec("x", imp),
                file: "f.json".into(),
                attrs: vec![srcs.clone()],
            }],
            ..record(pkg, pkg, &["held"], &[])
        };
        ix.add(lacking("a", "a/f.json"));
        ix.add(lacking("a", "dup"));
        ix.add(record("b", "b", &["a/f.json"], &[]));
        let mut log = Vec::new();
        ix.finish(&mut log);
        assert_eq!(
            log,
            [Note {
                subject: Some("a".to_owned()),
                ..Note::coded(
                    failure::DUPLICATE_LABEL,
                    "multiple rules found with label //a".to_owned()
                )
            }]
        );
        let found: Vec<String> = ix
            .lacking(&spec("x", "a/f.json"), Scope::Of("x"))
            .map(|(f, l)| format!("{} {} {}", f.label, l.file, l.attrs[0].attr))
            .collect();
        assert_eq!(found, ["//a f.json srcs"]);
        assert_eq!(
            ix.find(&spec("x", "a/f.json"), Scope::Of("x"))[0]
                .label
                .to_string(),
            "//b"
        );
        assert_eq!(
            ix.lacking(&spec("x", "a/f.json"), Scope::Of("y")).count(),
            0
        );
        assert_eq!(
            ix.lacking(&spec("x", "dup"), Scope::Of("x")).count(),
            0,
            "a dropped rule's"
        );
    }
}
