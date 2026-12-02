//! The rule index and import resolution: Gazelle's `resolve.RuleIndex` and
//! the default resolution chain for `orion.Import` placeholders.
//!
//! Rules enter the index as [`Record`]s: a generated rule with what it
//! `provides`, or a rule its language's `imports` callback describes. Once
//! every directory is indexed, [`RuleIndex::finish`] closes each rule's
//! embeds over rules of its own language and maps each import to the rules
//! that provide it; an embedded rule is reachable only through the rule that
//! embeds it.
//!
//! The default chain resolves a placeholder with the directory's `resolve`
//! and `resolve_regexp` overrides first, then the index, dropping
//! self-imports. Offline index files, `find` and `fallback` callbacks and the
//! language's `skip` predicate are part of the plan's chain but not of this
//! one yet: an import none of the steps resolves is left out.

use std::collections::{BTreeMap, BTreeSet};

use orion_axl::values::ImportSpec;

use crate::config::ResolveConfig;
use crate::label::Label;

/// A rule in the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub label: Label,
    pub kind: String,
    /// The imports other rules may name it by.
    pub imported_as: Vec<ImportSpec>,
    /// The labels of the rules it embeds.
    pub embeds: Vec<Label>,
    /// The language that indexed it.
    pub lang: String,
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

/// The index of a run.
#[derive(Debug, Default)]
pub struct RuleIndex {
    records: Vec<Record>,
    by_label: BTreeMap<Label, usize>,
    embeds: BTreeMap<Label, Vec<Label>>,
    imports: BTreeMap<Label, Vec<ImportSpec>>,
    embedded: BTreeSet<Label>,
    by_import: BTreeMap<ImportSpec, Vec<usize>>,
}

impl RuleIndex {
    /// Adds a record. Records must all be added before [`RuleIndex::finish`].
    pub fn add(&mut self, record: Record) {
        self.records.push(record);
    }

    /// Builds the lookup tables. A second record with a label already indexed
    /// is dropped with a message in `log`.
    pub fn finish(&mut self, log: &mut Vec<String>) {
        let mut kept = Vec::with_capacity(self.records.len());
        for r in std::mem::take(&mut self.records) {
            if self.by_label.contains_key(&r.label) {
                log.push(format!("multiple rules found with label {}", r.label));
                kept.push(r);
                continue;
            }
            self.by_label.insert(r.label.clone(), kept.len());
            self.imports.insert(r.label.clone(), r.imported_as.clone());
            kept.push(r);
        }
        self.records = kept;
        let mut done = BTreeSet::new();
        for i in 0..self.records.len() {
            self.collect_embeds(i, &mut done);
        }
        for (i, r) in self.records.iter().enumerate() {
            if self.embedded.contains(&r.label) {
                continue;
            }
            let mut seen = BTreeSet::new();
            for imp in self.imports.get(&r.label).into_iter().flatten() {
                if seen.insert(imp.clone()) {
                    self.by_import.entry(imp.clone()).or_default().push(i);
                }
            }
        }
    }

    fn collect_embeds(&mut self, i: usize, done: &mut BTreeSet<Label>) {
        let label = self.records[i].label.clone();
        if !done.insert(label.clone()) {
            return;
        }
        let embeds = self.records[i].embeds.clone();
        self.embeds.insert(label.clone(), embeds.clone());
        for e in embeds {
            let Some(&j) = self.by_label.get(&e) else { continue };
            self.collect_embeds(j, done);
            if self.records[j].lang == self.records[i].lang {
                self.embedded.insert(e.clone());
                let more = self.embeds.get(&e).cloned().unwrap_or_default();
                self.embeds.entry(label.clone()).or_default().extend(more);
            }
            let more = self.imports.get(&e).cloned().unwrap_or_default();
            self.imports.entry(label.clone()).or_default().extend(more);
        }
    }

    /// The rules of language `lang` that provide `imp`.
    pub fn find(&self, imp: &ImportSpec, lang: &str) -> Vec<FindResult> {
        self.by_import
            .get(imp)
            .into_iter()
            .flatten()
            .map(|&i| &self.records[i])
            .filter(|r| r.lang == lang)
            .map(|r| FindResult {
                label: r.label.clone(),
                embeds: self.embeds.get(&r.label).cloned().unwrap_or_default(),
            })
            .collect()
    }
}

/// The labels import `imp` of language `imp_lang` resolves to from rule
/// `from` of language `lang`, written relative to `from`'s package: an
/// override, else the index's rules other than `from` itself. All of them
/// when `multiple`, else the first.
pub fn resolve_import(
    index: &RuleIndex,
    overrides: &ResolveConfig,
    imp_lang: &str,
    imp: &str,
    lang: &str,
    from: &Label,
    multiple: bool,
) -> Vec<String> {
    let rel = |l: &Label| l.rel(&from.repo, &from.pkg).to_string();
    if let Some(l) = overrides.find(imp_lang, imp, lang) {
        return if from.same(&l) { Vec::new() } else { vec![rel(&l)] };
    }
    let spec = ImportSpec {
        lang: imp_lang.to_owned(),
        imp: imp.to_owned(),
    };
    let found: Vec<FindResult> = index
        .find(&spec, lang)
        .into_iter()
        .filter(|r| !r.is_self_import(from))
        .collect();
    let n = if multiple { found.len() } else { found.len().min(1) };
    found[..n].iter().map(|r| rel(&r.label)).collect()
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
        let found = ix.find(&spec("x", "inner"), "x");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].label.to_string(), "//a:lib");
        let from = Label::new("", "c", "c");
        let none = ResolveConfig::default();
        assert_eq!(resolve_import(&ix, &none, "x", "b", "x", &from, false), vec!["//b"]);
        let inside = Label::new("", "a", "inner");
        assert!(resolve_import(&ix, &none, "x", "a", "x", &inside, false).is_empty());
        assert!(ix.find(&spec("x", "b"), "y").is_empty());
    }
}
