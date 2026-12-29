//! The index lookups `ctx.find` makes: the providers of an import, each
//! deferred provider replaced by what it resolves to.
//!
//! A deferred provider is what `ctx.targets.provide` declares with a
//! `generate.Import`: it provides whatever that import resolves to, resolved
//! in the scope of the directory that declared it, so the same for every
//! importer. The core resolves it with its own fixed chain, not the
//! declaring language's `resolve`: for each of the import's candidates (the
//! import itself, after, for an `ancestor` import, the import below the
//! declaring package and each package above it, as the AXL chain tries
//! them), a `resolve` directive in effect in the declaring directory, as
//! the declaring language matches them, then the providers in the index
//! that a lookup of the declaring language reads ([`Scope::For`]), deferred
//! ones resolved again. A lookup that meets
//! a deferred provider resolves it and keeps the result in the index
//! ([`Cache`]) for every later lookup.
//!
//! What a lookup gives ([`find`]), as aspect-gazelle's resolver gives it:
//!
//! - of several rules (`multiple`): every provider in index order, each
//!   deferred one replaced by the rules it resolves to, each label once;
//! - of one rule: the rules that provide the import, when there are any;
//!   otherwise the first of the other providers, named by label or
//!   deferred, that gives any rule, ranked nearest first: those declared in
//!   the importer's package or above it, deepest first, then the rest, each
//!   rank in index order. A provider named by label gives its label, a
//!   deferred one every rule it resolves to. One that resolves only to the
//!   importer gives it, so the import resolves to nothing; one that
//!   resolves to nothing is passed over;
//! - the import of each deferred provider nothing provides, as a message,
//!   unless that import is optional; for a lookup of one rule only when no
//!   provider gives a rule;
//! - an error when deferred providers form an import cycle, naming it
//!   (failure code `import-cycle`), or when a deferred provider's import of
//!   one rule resolves to several, naming them (`ambiguous-import`),
//!   whatever the importer does with several rules.
//!
//! A deferred provider's resolution depends on the index alone, so threads
//! that race to resolve one compute the same result, and whichever is kept
//! is the one every lookup sees. What depends on the lookup, the import it
//! was looking up when it met the provider, is never kept: each lookup
//! names it in the messages it gives. A thread resolves what a deferred
//! provider leads to on its own stack, never waiting on another thread, so
//! no two threads wait on each other and the thread that follows a cycle
//! finds it on its own stack. An error is never kept: each lookup that
//! meets a cycle reports it from where it entered it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use orion_axl::report::{AMBIGUOUS_IMPORT, CodedFailure, IMPORT_CYCLE};
use orion_axl::values::{Import, ImportSpec, lang_name};

use crate::index::{Deferred, FindResult, Provider, Record, RuleIndex, Scope};
use crate::label::Label;

/// What a lookup found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Answer {
    /// The rules, in order.
    pub found: Vec<FindResult>,
    /// A message for each deferred provider's import that nothing provides.
    pub unresolved: Vec<String>,
    /// The imports resolving the deferred providers it met looked up, the
    /// lookup's own left out: a change to their providers may change the
    /// answer.
    pub specs: Vec<ImportSpec>,
}

/// The rules of the index a lookup in `scope` reads that provide `imp` of
/// import language `lang`, as a lookup of several rules (`multiple`) or of one
/// made for the rule `from` gives them; see the module docs. The error is
/// an import cycle through deferred providers ([`IMPORT_CYCLE`]), or a
/// deferred provider's import of one rule that several provide
/// ([`AMBIGUOUS_IMPORT`]).
pub fn find(
    index: &RuleIndex,
    lang: &str,
    imp: &str,
    scope: Scope<'_>,
    from: &Label,
    multiple: bool,
) -> Result<Answer, CodedFailure> {
    let spec = ImportSpec {
        lang: lang_name(lang),
        imp: imp.to_owned(),
    };
    let mut answer = expand(index, &spec, scope, from, multiple, &mut Vec::new())
        .map_err(|e| CodedFailure {
            message: format!("{from}: {}", e.message),
            ..e
        })?
        .answer;
    for m in &mut answer.unresolved {
        *m = format!("{from}: {m}");
    }
    Ok(answer)
}

/// The deferred providers resolved, by [`Key`].
#[derive(Debug, Default)]
pub(crate) struct Cache(Mutex<HashMap<Key, Arc<Resolved>>>);

/// What identifies a deferred provider's resolution: the package that
/// declared it, its language, whose `resolve` directives apply, and its
/// import, but for `src`, which only names a file in messages.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    pkg: Label,
    lang: String,
    imp: (String, String, bool, bool, bool),
}

impl Key {
    fn of(r: &Record, d: &Deferred) -> Key {
        let i = &d.import;
        Key {
            pkg: r.label.clone(),
            lang: r.lang.clone(),
            imp: (
                i.lang.clone(),
                i.imp.clone(),
                i.optional,
                i.multiple,
                i.ancestor,
            ),
        }
    }
}

/// What a deferred provider resolves to: the rules, the messages of the
/// deferred providers its import met whose imports nothing provides,
/// whether nothing provides its own import (unless optional), and the
/// imports looked up. A lookup adds the message of its own import
/// ([`Resolved::messages`]).
#[derive(Debug, Default)]
struct Resolved {
    found: Vec<FindResult>,
    unresolved: Vec<String>,
    unprovided: bool,
    specs: Vec<ImportSpec>,
}

impl Resolved {
    /// The messages a lookup of `met` that met the deferred provider `d` of
    /// record `r` gives: those of the providers its import met, then its
    /// own when nothing provides its import.
    fn messages(&self, r: &Record, d: &Deferred, met: &ImportSpec) -> Vec<String> {
        let mut out = self.unresolved.clone();
        if self.unprovided {
            out.push(format!(
                "{} is provided by import {:?} of language {}, which nothing provides",
                step(met, r),
                d.import.imp,
                d.import.lang
            ));
        }
        out
    }
}

/// How messages name a deferred provider of record `r` met looking up `met`.
fn step(met: &ImportSpec, r: &Record) -> String {
    format!(
        "import {:?} of language {} in //{}",
        met.imp, met.lang, r.label.pkg
    )
}

/// The deferred providers being resolved on this thread, outermost first,
/// each with how a cycle names it.
type Chain = Vec<(Key, String)>;

/// An [`Answer`], and whether its lookup met a deferred provider.
struct Expanded {
    answer: Answer,
    deferred: bool,
}

/// The providers of `spec` a lookup in `scope` reads, each deferred one replaced by what it resolves to,
/// for a lookup of several rules or of one made for `from`. The error is a
/// cycle or an ambiguous deferred import.
fn expand(
    index: &RuleIndex,
    spec: &ImportSpec,
    scope: Scope<'_>,
    from: &Label,
    multiple: bool,
    chain: &mut Chain,
) -> Result<Expanded, CodedFailure> {
    let providers: Vec<Provider<'_>> = index.providers(spec, scope).collect();
    let deferred = providers
        .iter()
        .any(|p| matches!(p, Provider::Deferred(..)));
    let mut answer = Answer::default();
    if multiple {
        for p in &providers {
            match p {
                Provider::Rule(f) | Provider::Named(f) => answer.found.push(f.clone()),
                Provider::Deferred(r, d) => {
                    let resolved = resolve(index, r, d, spec, chain)?;
                    answer.found.extend(resolved.found.iter().cloned());
                    answer.unresolved.extend(resolved.messages(r, d, spec));
                    answer.specs.extend(resolved.specs.iter().cloned());
                }
            }
        }
        // The index keeps a provider named by label beside another
        // language's rule of its label when some lookup reads one but not
        // the other, so a lookup that reads both finds the label twice.
        if deferred || providers.iter().any(|p| matches!(p, Provider::Named(..))) {
            answer.found = unique(answer.found);
        }
        return Ok(Expanded { answer, deferred });
    }
    answer.found = providers
        .iter()
        .filter_map(|p| match p {
            Provider::Rule(f) => Some(f.clone()),
            _ => None,
        })
        .collect();
    if !answer.found.is_empty() {
        return Ok(Expanded { answer, deferred });
    }
    let mut ranked: Vec<&Provider<'_>> = providers.iter().collect();
    ranked.sort_by_key(|p| {
        let declared = match p {
            Provider::Rule(f) | Provider::Named(f) => &f.label,
            Provider::Deferred(r, _) => &r.label,
        };
        std::cmp::Reverse(nearness(declared, from))
    });
    let mut passed_over = Vec::new();
    for p in ranked {
        match p {
            Provider::Rule(f) | Provider::Named(f) => {
                answer.found = vec![f.clone()];
                break;
            }
            Provider::Deferred(r, d) => {
                let resolved = resolve(index, r, d, spec, chain)?;
                answer.specs.extend(resolved.specs.iter().cloned());
                if resolved.found.is_empty() {
                    passed_over.extend(resolved.messages(r, d, spec));
                    continue;
                }
                answer.found = unique(resolved.found.clone());
                break;
            }
        }
    }
    if answer.found.is_empty() {
        answer.unresolved = passed_over;
    }
    Ok(Expanded { answer, deferred })
}

/// `found` with each label after its first left out.
fn unique(found: Vec<FindResult>) -> Vec<FindResult> {
    let mut out: Vec<FindResult> = Vec::with_capacity(found.len());
    for f in found {
        if !out.iter().any(|o| o.label.same(&f.label)) {
            out.push(f);
        }
    }
    out
}

/// How near a provider of the package of `declared` (a deferred
/// provider's declaring package, or the label a provider names) is to the
/// importer `from`: the length of its package when it is the importer's or
/// one above it in the same repository, else -1.
fn nearness(declared: &Label, from: &Label) -> i64 {
    let (anc, pkg) = (declared.pkg.as_str(), from.pkg.as_str());
    let above = anc.is_empty()
        || anc == pkg
        || pkg
            .strip_prefix(anc)
            .is_some_and(|rest| rest.starts_with('/'));
    if declared.repo == from.repo && above {
        anc.len() as i64
    } else {
        -1
    }
}

/// What the deferred provider `d` of record `r`, met looking up `met`,
/// resolves to: kept in the index's cache, or resolved on `chain`. The
/// error is a cycle, or its import of one rule resolving to several; only
/// the error names `met`, as what is kept is the same for every lookup.
fn resolve(
    index: &RuleIndex,
    r: &Record,
    d: &Deferred,
    met: &ImportSpec,
    chain: &mut Chain,
) -> Result<Arc<Resolved>, CodedFailure> {
    let key = Key::of(r, d);
    if let Some(done) = index.resolved.0.lock().unwrap().get(&key) {
        return Ok(done.clone());
    }
    let step = step(met, r);
    if let Some(i) = chain.iter().position(|(k, _)| *k == key) {
        let steps: Vec<&str> = chain[i..]
            .iter()
            .map(|(_, s)| s.as_str())
            .chain([step.as_str()])
            .collect();
        return Err(CodedFailure {
            message: format!(
                "deferred providers form an import cycle: {}",
                steps.join(" -> ")
            ),
            codes: vec![IMPORT_CYCLE.to_owned()],
        });
    }
    chain.push((key.clone(), step));
    let chained = chain_resolve(index, &d.import, &r.label, &r.lang, d, chain);
    let (_, step) = chain.pop().expect("pushed above");
    let (mut resolved, found) = chained?;
    if !d.import.multiple && resolved.found.len() > 1 {
        let labels: Vec<String> = resolved.found.iter().map(|f| f.label.to_string()).collect();
        return Err(CodedFailure {
            message: format!(
                "{step} is provided by import {:?} of language {}, which several rules provide: {}",
                d.import.imp,
                d.import.lang,
                labels.join(", ")
            ),
            codes: vec![AMBIGUOUS_IMPORT.to_owned()],
        });
    }
    if d.import.optional {
        resolved.unresolved.clear();
    } else {
        resolved.unprovided = !found;
    }
    let resolved = Arc::new(resolved);
    Ok(index
        .resolved
        .0
        .lock()
        .unwrap()
        .entry(key)
        .or_insert(resolved)
        .clone())
}

/// The core's fixed chain: what import `imp` resolves to from the package
/// of `from`, for language `lang` with the `resolve` directives of `d`, the
/// deferred provider declaring it, and whether a step knew it: a directive,
/// providers a lookup of `lang` reads, or deferred providers that resolve to
/// nothing. An `ancestor` candidate whose providers are all `from` itself,
/// or deferred ones that resolve to nothing, gives way to the next. The
/// error is a cycle or an ambiguous deferred import met on the way.
fn chain_resolve(
    index: &RuleIndex,
    imp: &Import,
    from: &Label,
    lang: &str,
    d: &Deferred,
    chain: &mut Chain,
) -> Result<(Resolved, bool), CodedFailure> {
    let mut out = Resolved::default();
    for spec in candidates(imp, &from.pkg) {
        if let Some(l) = d.resolve.find(&spec.lang, &spec.imp, lang, d.resolution) {
            if !from.same(&l) {
                out.found.push(FindResult {
                    label: l,
                    embeds: Vec::new(),
                });
            }
            out.specs.push(spec);
            return Ok((out, true));
        }
        let e = expand(index, &spec, Scope::For(lang), from, imp.multiple, chain)?;
        out.specs.push(spec);
        out.specs.extend(e.answer.specs);
        out.unresolved.extend(e.answer.unresolved);
        if e.answer.found.is_empty() && !e.deferred {
            continue;
        }
        out.found = unique(
            e.answer
                .found
                .into_iter()
                .filter(|f| !f.is_self_import(from))
                .collect(),
        );
        if !out.found.is_empty() || !imp.ancestor {
            return Ok((out, true));
        }
    }
    Ok((out, false))
}

/// The imports the chain tries for `imp` from package `pkg`: itself, or for
/// an `ancestor` import, `imp.imp` below `pkg` and each package above it,
/// nearest first, then `imp.imp` alone.
fn candidates(imp: &Import, pkg: &str) -> Vec<ImportSpec> {
    let spec = |i: String| ImportSpec {
        lang: lang_name(&imp.lang),
        imp: i,
    };
    let mut out = Vec::new();
    if imp.ancestor {
        let mut rel = pkg;
        while !rel.is_empty() {
            out.push(spec(format!("{rel}/{}", imp.imp)));
            rel = rel.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }
    out.push(spec(imp.imp.clone()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Resolution, ResolveConfig};
    use crate::index::Origin;

    fn spec(lang: &str, imp: &str) -> ImportSpec {
        ImportSpec {
            lang: lang.into(),
            imp: imp.into(),
        }
    }

    fn imp(lang: &str, imp: &str) -> Import {
        Import {
            lang: lang.into(),
            imp: imp.into(),
            optional: false,
            multiple: false,
            ancestor: false,
            src: None,
        }
    }

    fn label(s: &str) -> Label {
        Label::parse(s).unwrap()
    }

    fn record(label: Label, provides: &[(&str, &str)], lang: &str, origin: Origin) -> Record {
        Record {
            label,
            kind: String::new(),
            imported_as: provides.iter().map(|(l, i)| spec(l, i)).collect(),
            embeds: Vec::new(),
            lang: lang.into(),
            origin,
            lacking: Vec::new(),
        }
    }

    /// A rule of language `x`.
    fn rule(l: &str, provides: &[(&str, &str)]) -> Record {
        record(label(l), provides, "x", Origin::Rule)
    }

    /// A provider of language `x` named by label.
    fn named(l: &str, provides: &[(&str, &str)]) -> Record {
        record(label(l), provides, "x", Origin::Provided)
    }

    /// A deferred provider of language `x` declared in `pkg`.
    fn deferred(pkg: &str, i: Import, provides: &[(&str, &str)]) -> Record {
        deferred_with(pkg, i, provides, "x", ResolveConfig::default())
    }

    fn deferred_with(
        pkg: &str,
        i: Import,
        provides: &[(&str, &str)],
        lang: &str,
        resolve: ResolveConfig,
    ) -> Record {
        let d = Deferred {
            import: i,
            resolve: Arc::new(resolve),
            resolution: Resolution::default(),
        };
        record(
            Label::new("", pkg, ""),
            provides,
            lang,
            Origin::Deferred(Arc::new(d)),
        )
    }

    fn index(records: Vec<Record>) -> RuleIndex {
        let mut ix = RuleIndex::default();
        for r in records {
            ix.add(r);
        }
        let mut log = Vec::new();
        ix.finish(&mut log);
        assert!(log.is_empty(), "{log:?}");
        ix
    }

    fn find_from(ix: &RuleIndex, lang: &str, i: &str, from: &str, multiple: bool) -> Answer {
        find(ix, lang, i, Scope::Of("x"), &label(from), multiple).unwrap()
    }

    fn labels(a: &Answer) -> Vec<String> {
        a.found.iter().map(|f| f.label.to_string()).collect()
    }

    #[test]
    fn a_lookup_of_several_takes_every_provider_each_deferred_one_resolved_once() {
        let ix = index(vec![
            deferred("a", imp("x", "a/lib"), &[("agg", "all")]),
            rule("//c:lib", &[("agg", "all")]),
            deferred("b", imp("x", "b/lib"), &[("agg", "all")]),
            deferred("c", imp("x", "a/lib"), &[("agg", "all")]),
            rule("//a:lib", &[("x", "a/lib")]),
            rule("//b:lib", &[("x", "b/lib")]),
        ]);
        let a = find_from(&ix, "agg", "all", "//:consumer", true);
        assert_eq!(labels(&a), ["//a:lib", "//c:lib", "//b:lib"]);
        assert!(a.unresolved.is_empty());
        assert_eq!(
            a.specs,
            [spec("x", "a/lib"), spec("x", "b/lib"), spec("x", "a/lib")]
        );
    }

    #[test]
    fn a_single_lookup_ranks_deferred_providers_nearest_first_and_falls_through() {
        let ix = index(vec![
            deferred("", imp("x", "root"), &[("s", "s")]),
            deferred("z", imp("x", "z"), &[("s", "s")]),
            deferred("p", imp("x", "p"), &[("s", "s")]),
            deferred("p/q", imp("x", "missing"), &[("s", "s")]),
            rule("//root:lib", &[("x", "root")]),
            rule("//p:lib", &[("x", "p")]),
            rule("//z:lib", &[("x", "z")]),
        ]);
        let one = |from: &str| find_from(&ix, "s", "s", from, false);
        assert_eq!(labels(&one("//p:me")), ["//p:lib"]);
        let fell = one("//p/q/r:me");
        assert_eq!(labels(&fell), ["//p:lib"], "p/q's resolves to nothing");
        assert!(fell.unresolved.is_empty(), "{:?}", fell.unresolved);
        assert_eq!(labels(&one("//elsewhere:me")), ["//root:lib"]);
        assert_eq!(labels(&one("//z:me")), ["//z:lib"], "deeper than the root");
    }

    #[test]
    fn a_single_lookup_with_no_deferred_provider_resolving_reports_each() {
        let ix = index(vec![
            deferred("", imp("x", "one"), &[("s", "s")]),
            deferred("", imp("x", "two"), &[("s", "s")]),
            deferred(
                "",
                Import {
                    optional: true,
                    ..imp("x", "three")
                },
                &[("s", "s")],
            ),
        ]);
        let a = find_from(&ix, "s", "s", "//:me", false);
        assert!(a.found.is_empty());
        assert_eq!(
            a.unresolved,
            [
                "//:me: import \"s\" of language s in // is provided by import \"one\" of language x, which nothing provides",
                "//:me: import \"s\" of language s in // is provided by import \"two\" of language x, which nothing provides",
            ]
        );
    }

    #[test]
    fn rules_win_a_single_lookup() {
        let ix = index(vec![
            deferred(
                "",
                Import {
                    multiple: true,
                    ..imp("s", "s")
                },
                &[("s", "s")],
            ),
            rule("//r:lib", &[("s", "s")]),
        ]);
        assert_eq!(
            labels(&find_from(&ix, "s", "s", "//:me", false)),
            ["//r:lib"]
        );
        let err = find(&ix, "s", "s", Scope::Of("x"), &label("//:me"), true).unwrap_err();
        assert_eq!(
            err.codes,
            [IMPORT_CYCLE],
            "a lookup of several resolves it: {err}"
        );
    }

    #[test]
    fn a_single_lookup_ranks_named_and_deferred_providers_together() {
        let ix = index(vec![
            named("//far:thing", &[("s", "s")]),
            deferred("n", imp("x", "t"), &[("s", "s")]),
            named("//n/c/d:near", &[("s", "s")]),
            rule("//a:lib", &[("x", "t")]),
        ]);
        let one = |from: &str| labels(&find_from(&ix, "s", "s", from, false));
        assert_eq!(one("//n/c:use"), ["//a:lib"], "n encloses n/c");
        assert_eq!(one("//n/c/d:use"), ["//n/c/d:near"], "deeper than n");
        assert_eq!(one("//far/x:use"), ["//far:thing"]);
        assert_eq!(one("//elsewhere:use"), ["//far:thing"], "index order");
        assert_eq!(
            labels(&find_from(&ix, "s", "s", "//n/c:use", true)),
            ["//far:thing", "//a:lib", "//n/c/d:near"]
        );
    }

    #[test]
    fn a_rule_wins_over_a_provider_named_by_its_label() {
        let ix = index(vec![
            named("//a:lib", &[("x", "t")]),
            rule("//b:lib", &[("x", "t")]),
            rule("//a:lib", &[("x", "t")]),
            named("//:near", &[("x", "t")]),
        ]);
        assert_eq!(
            labels(&find_from(&ix, "x", "t", "//:me", false)),
            ["//a:lib", "//b:lib"],
            "both rules, for the importer's `ambiguous` to decide"
        );
    }

    #[test]
    fn a_deferred_import_of_one_rule_that_several_provide_fails_every_lookup() {
        let ix = index(vec![
            deferred("", imp("x", "t"), &[("y", "s")]),
            deferred(
                "",
                Import {
                    multiple: true,
                    ..imp("x", "t")
                },
                &[("y", "all")],
            ),
            rule("//a:lib", &[("x", "t")]),
            rule("//b:lib", &[("x", "t")]),
        ]);
        let want = "//:use: import \"s\" of language y in // is provided by import \"t\" of language x, which several rules provide: //a:lib, //b:lib";
        for multiple in [false, true] {
            let err = find(&ix, "y", "s", Scope::Of("x"), &label("//:use"), multiple).unwrap_err();
            assert_eq!(err.message, want, "multiple = {multiple}");
            assert_eq!(err.codes, [AMBIGUOUS_IMPORT]);
        }
        assert_eq!(
            labels(&find_from(&ix, "y", "all", "//:use", false)),
            ["//a:lib", "//b:lib"],
            "an import of several takes them all"
        );
    }

    #[test]
    fn a_message_names_the_import_each_lookup_looked_up() {
        let records = || {
            vec![
                deferred("", imp("x", "missing"), &[("y", "first"), ("y", "second")]),
                deferred("", imp("y", "second"), &[("z", "outer")]),
            ]
        };
        let message = |i: &str| {
            format!(
                "//:me: import \"{i}\" of language y in // is provided by import \"missing\" of language x, which nothing provides"
            )
        };
        for order in [["first", "second"], ["second", "first"]] {
            let ix = index(records());
            for i in order {
                let a = find_from(&ix, "y", i, "//:me", false);
                assert_eq!(a.unresolved, [message(i)], "{order:?}");
            }
            let outer = find_from(&ix, "z", "outer", "//:me", false);
            assert_eq!(outer.unresolved, [message("second")], "{order:?}");
        }
    }

    #[test]
    fn a_deferred_provider_resolving_only_to_the_importer_gives_it() {
        let ix = index(vec![
            deferred("", imp("x", "root/lib"), &[("agg", "self")]),
            deferred("b", imp("x", "b/lib"), &[("agg", "self")]),
            rule("//:root_lib", &[("x", "root/lib")]),
            rule("//b:lib", &[("x", "b/lib")]),
        ]);
        let me = label("//:root_lib");
        let a = find_from(&ix, "agg", "self", "//:root_lib", false);
        assert_eq!(labels(&a), ["//:root_lib"]);
        assert!(
            a.found[0].is_self_import(&me),
            "the import resolves to nothing"
        );
        let several = find_from(&ix, "agg", "self", "//:root_lib", true);
        assert_eq!(labels(&several), ["//:root_lib", "//b:lib"]);
    }

    #[test]
    fn a_deferred_import_resolves_in_its_directory_with_its_resolve_directives() {
        let resolve = ResolveConfig {
            overrides: vec![(
                ("x".into(), "x".into(), "c/override".into()),
                label("//c:custom"),
            )],
            regexp_overrides: Vec::new(),
        };
        let ix = index(vec![
            deferred_with(
                "c",
                imp("x", "c/override"),
                &[("s", "scoped")],
                "x",
                resolve,
            ),
            rule("//c:other", &[("x", "c/override")]),
        ]);
        let a = find_from(&ix, "s", "scoped", "//:consumer", false);
        assert_eq!(labels(&a), ["//c:custom"]);
        assert_eq!(a.specs, [spec("x", "c/override")]);
        assert_eq!(
            labels(&find_from(&ix, "x", "c/override", "//:consumer", false)),
            ["//c:other"],
            "the directive applies only in //c"
        );
    }

    #[test]
    fn an_ancestor_deferred_import_walks_up_from_its_directory() {
        let ix = index(vec![
            deferred(
                "a/b",
                Import {
                    ancestor: true,
                    ..imp("x", "cfg")
                },
                &[("s", "cfg")],
            ),
            rule("//a:cfg", &[("x", "a/cfg")]),
            rule("//:cfg", &[("x", "cfg")]),
        ]);
        let a = find_from(&ix, "s", "cfg", "//elsewhere:me", false);
        assert_eq!(labels(&a), ["//a:cfg"]);
        assert_eq!(a.specs, [spec("x", "a/b/cfg"), spec("x", "a/cfg")]);
    }

    #[test]
    fn import_cycles_are_errors_naming_the_chain_from_where_the_lookup_entered() {
        let ix = index(vec![
            deferred("", imp("p", "pong"), &[("p", "ping")]),
            deferred("", imp("p", "ping"), &[("p", "pong")]),
            deferred("a", imp("q", "b"), &[("q", "a")]),
            deferred("b", imp("q", "c"), &[("q", "b")]),
            deferred("c", imp("q", "a"), &[("q", "c")]),
            deferred("s", imp("r", "s"), &[("r", "s")]),
        ]);
        let err = |lang: &str, i: &str| {
            let e = find(&ix, lang, i, Scope::Of("x"), &label("//:me"), false).unwrap_err();
            assert_eq!(e.codes, [IMPORT_CYCLE]);
            e.message
        };
        let step =
            |i: &str, l: &str, pkg: &str| format!("import \"{i}\" of language {l} in //{pkg}");
        assert_eq!(
            err("p", "ping"),
            format!(
                "//:me: deferred providers form an import cycle: {} -> {} -> {}",
                step("ping", "p", ""),
                step("pong", "p", ""),
                step("ping", "p", "")
            )
        );
        assert_eq!(
            err("p", "pong"),
            format!(
                "//:me: deferred providers form an import cycle: {} -> {} -> {}",
                step("pong", "p", ""),
                step("ping", "p", ""),
                step("pong", "p", "")
            )
        );
        assert_eq!(
            err("q", "b"),
            format!(
                "//:me: deferred providers form an import cycle: {} -> {} -> {} -> {}",
                step("b", "q", "b"),
                step("c", "q", "c"),
                step("a", "q", "a"),
                step("b", "q", "b")
            )
        );
        assert!(err("r", "s").ends_with(&format!(
            "{} -> {}",
            step("s", "r", "s"),
            step("s", "r", "s")
        )));
        assert!(ix.resolved.0.lock().unwrap().is_empty(), "no cycle is kept");
    }

    #[test]
    fn a_provider_that_re_exports_another_of_its_import_is_a_chain_not_a_cycle() {
        let ix = index(vec![
            deferred("a", imp("x", "b/lib"), &[("d", "dup")]),
            deferred("a", imp("d", "dup"), &[("d", "dup")]),
            rule("//b:lib", &[("x", "b/lib")]),
        ]);
        let a = find_from(&ix, "d", "dup", "//:consumer", true);
        assert_eq!(labels(&a), ["//b:lib"]);
    }

    #[test]
    fn a_deferred_provider_resolves_through_every_language() {
        let ix = index(vec![
            deferred_with(
                "",
                imp("p", "ping"),
                &[("p", "pong")],
                "one",
                ResolveConfig::default(),
            ),
            deferred_with(
                "",
                imp("p", "pong"),
                &[("p", "ping")],
                "two",
                ResolveConfig::default(),
            ),
            record(label("//one:ping"), &[("p", "ping")], "one", Origin::Rule),
        ]);
        let me = label("//:me");
        let any = find(&ix, "p", "pong", Scope::For("three"), &me, false).unwrap();
        assert_eq!(labels(&any), ["//one:ping"]);
        let two = find(&ix, "p", "ping", Scope::Of("two"), &me, false).unwrap();
        assert_eq!(
            labels(&two),
            ["//one:ping"],
            "two's provider of ping resolves pong through one's provider"
        );
        assert!(
            find(&ix, "p", "pong", Scope::Of("two"), &me, false)
                .unwrap()
                .found
                .is_empty(),
            "two provides no pong"
        );
    }

    /// A language that keeps its records to itself still reads another
    /// language's provider named by label beside its own rule of that label,
    /// which the index keeps for the other language's lookups: the label is
    /// found once.
    #[test]
    fn a_rule_and_another_languages_provider_of_its_label_are_found_once() {
        for named_first in [false, true] {
            let mut ix = RuleIndex::default();
            ix.set_private(["ra".to_owned()]);
            let rule = record(label("//a:lib"), &[("x", "t")], "ra", Origin::Rule);
            let named = record(label("//a:lib"), &[("x", "t")], "rb", Origin::Provided);
            let (first, second) = if named_first {
                (named, rule)
            } else {
                (rule, named)
            };
            ix.add(first);
            ix.add(second);
            ix.finish(&mut Vec::new());
            let me = label("//:me");
            for multiple in [false, true] {
                for scope in [Scope::For("ra"), Scope::For("rb"), Scope::Of("ra")] {
                    let a = find(&ix, "x", "t", scope, &me, multiple).unwrap();
                    assert_eq!(
                        labels(&a),
                        ["//a:lib"],
                        "named_first: {named_first}, multiple: {multiple}, {scope:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_deferred_provider_resolves_through_the_records_its_language_reads() {
        let mut ix = RuleIndex::default();
        ix.set_private(["two".to_owned()]);
        for r in [
            deferred_with(
                "",
                imp("p", "ping"),
                &[("p", "pong")],
                "one",
                ResolveConfig::default(),
            ),
            record(label("//two:ping"), &[("p", "ping")], "two", Origin::Rule),
        ] {
            ix.add(r);
        }
        ix.finish(&mut Vec::new());
        let me = label("//:me");
        let a = find(&ix, "p", "pong", Scope::For("three"), &me, false).unwrap();
        assert!(
            a.found.is_empty(),
            "two keeps its ping to itself: {:?}",
            a.found
        );
        assert_eq!(a.unresolved.len(), 1, "{:?}", a.unresolved);
        let own = find(&ix, "p", "ping", Scope::For("two"), &me, false).unwrap();
        assert_eq!(labels(&own), ["//two:ping"]);
    }

    #[test]
    fn an_import_cycle_may_span_languages() {
        let ix = index(vec![
            deferred_with(
                "a",
                imp("p", "b"),
                &[("p", "a")],
                "one",
                ResolveConfig::default(),
            ),
            deferred_with(
                "b",
                imp("p", "a"),
                &[("p", "b")],
                "two",
                ResolveConfig::default(),
            ),
        ]);
        let e = find(&ix, "p", "a", Scope::For("three"), &label("//:me"), false).unwrap_err();
        assert_eq!(e.codes, [IMPORT_CYCLE]);
        assert_eq!(
            e.message,
            "//:me: deferred providers form an import cycle: import \"a\" of language p in //a -> import \"b\" of language p in //b -> import \"a\" of language p in //a"
        );
    }

    #[test]
    fn an_optional_deferred_import_is_never_reported_nor_what_it_leads_to() {
        let optional = |i: Import| Import {
            optional: true,
            ..i
        };
        let ix = index(vec![
            deferred("", optional(imp("x", "missing")), &[("s", "quiet")]),
            deferred("", optional(imp("y", "inner")), &[("s", "nested")]),
            deferred("", imp("x", "missing"), &[("y", "inner")]),
            deferred("", imp("y", "inner"), &[("s", "loud")]),
        ]);
        let ask = |i: &str| find_from(&ix, "s", i, "//:me", true);
        assert!(ask("quiet").unresolved.is_empty());
        assert!(ask("nested").unresolved.is_empty());
        assert_eq!(
            ask("loud").unresolved.len(),
            1,
            "{:?}",
            ask("loud").unresolved
        );
        assert!(ask("loud").found.is_empty());
    }

    /// Deferred providers several levels deep, some unresolved, one of them
    /// providing two imports, and some leading into a cycle.
    fn tangled() -> Vec<Record> {
        let mut records = Vec::new();
        for i in 0..40 {
            let pkg = format!("p{}", i % 7);
            let (lang, target) = match i % 5 {
                0 => ("x", format!("leaf{}", i % 3)),
                1 => ("d", format!("d{}", (i + 1) % 40)),
                2 => ("d", format!("d{}", (i + 13) % 40)),
                3 if i % 2 == 1 => ("x", "missing".to_owned()),
                3 => ("d", "cyc0".to_owned()),
                _ => ("d", format!("d{}", i / 2)),
            };
            let provides = format!("d{i}");
            records.push(deferred(&pkg, imp(lang, &target), &[("d", &provides)]));
            let several = Import {
                multiple: true,
                ..imp(lang, &target)
            };
            records.push(deferred(&pkg, several, &[("all", "all")]));
        }
        records.push(deferred(
            "p6",
            imp("x", "missing"),
            &[("d", "d41"), ("d", "d42")],
        ));
        records.push(deferred("cyc", imp("d", "cyc1"), &[("d", "cyc0")]));
        records.push(deferred("cyc", imp("d", "cyc0"), &[("d", "cyc1")]));
        for i in 0..3 {
            records.push(rule(&format!("//leaf:l{i}"), &[("x", &format!("leaf{i}"))]));
        }
        records
    }

    fn ask_all(ix: &RuleIndex, order: &[usize]) -> Vec<(usize, Result<Answer, CodedFailure>)> {
        order
            .iter()
            .map(|&i| {
                let from = label(&format!("//p{}/q:me", i % 7));
                let a = if i == 40 {
                    find(ix, "all", "all", Scope::Of("x"), &from, true)
                } else {
                    find(ix, "d", &format!("d{i}"), Scope::Of("x"), &from, i % 2 == 0)
                };
                (i, a)
            })
            .collect()
    }

    #[test]
    fn lookups_answer_the_same_on_every_thread_in_any_order() {
        let order: Vec<usize> = (0..=42).collect();
        let mut want = ask_all(&index(tangled()), &order);
        want.sort_by_key(|(i, _)| *i);
        assert!(
            want.iter().any(|(_, a)| a.is_err()),
            "some lookups meet a cycle"
        );
        assert!(
            want.iter()
                .any(|(_, a)| a.as_ref().is_ok_and(|a| !a.found.is_empty()))
        );
        for round in 0..8 {
            let ix = index(tangled());
            let got: Vec<Vec<(usize, Result<Answer, CodedFailure>)>> = std::thread::scope(|s| {
                let threads: Vec<_> = (0..8)
                    .map(|t| {
                        let ix = &ix;
                        let mut order = order.clone();
                        let n = order.len();
                        order.rotate_left((t * 5 + round) % n);
                        if t % 2 == 1 {
                            order.reverse();
                        }
                        s.spawn(move || ask_all(ix, &order))
                    })
                    .collect();
                threads.into_iter().map(|t| t.join().unwrap()).collect()
            });
            for mut answers in got {
                answers.sort_by_key(|(i, _)| *i);
                assert_eq!(answers, want, "round {round}");
            }
        }
    }
}
