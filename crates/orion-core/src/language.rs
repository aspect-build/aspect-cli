//! The languages of a run, as the core uses them: each extension's
//! [`LanguageSpec`] with its kinds as [`KindInfo`]s and its extractions
//! compiled, the kind tables merging and indexing look rules up in, and the
//! `.bzl` loads the kinds need.
//!
//! A kind is loaded from its `loaded_from` file, with the module name in the
//! label mapped to the apparent name `MODULE.bazel` gives it (or, without one,
//! to the kind's `workspace_repo`, else the WORKSPACE name Gazelle knows for
//! `gazelle`, `protobuf` and `rules_go`). The symbol loaded is the kind's name up to its first `.`, so
//! a kind such as `selects.config_setting_group` loads `selects`. When two
//! kinds share a symbol, the first language's load wins.
//!
//! A kind several languages declare merges as one kind of the run: their
//! declarations are combined ([`KindSpec::combine`]), and every rule of the
//! kind merges by the combination, whichever language emitted it, while
//! each language loads the kind from its own `loaded_from`. Declarations
//! that conflict fail the run.
//!
//! A language whose name is no directive of a language of the run, of the
//! core or of the walk has a switch: the core reads
//! `# aspect:<name> enabled|disabled` for it ([`Languages::switch_lines`],
//! [`crate::config::language_switch`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use orion_axl::LanguageSpec;
use orion_axl::values::KindSpec;
use orion_extract::{Compiled, Registry};

use crate::config::{Config, MappedKind, Resolution};
use crate::directive::{Directive, Prefix};
use crate::label::Label;
use crate::merger::LoadInfo;
use crate::rule::{File, KindInfo, generic_kind};

/// A language of the run.
#[derive(Debug, Clone)]
pub struct Language {
    /// The language as declared, but for `spec.kinds`, which holds the run's
    /// declaration of each of its kinds: combined with other languages'
    /// declarations of the kind, with the language's own load.
    pub spec: LanguageSpec,
    /// Its kinds, in declaration order, as the run declares them.
    pub kinds: Vec<Arc<KindInfo>>,
    /// Its extractions by key, compiled, in declaration order.
    pub extract: Vec<(String, Arc<Compiled>)>,
}

/// The languages of a run and the tables built from their kinds.
#[derive(Debug, Clone, Default)]
pub struct Languages {
    pub langs: Vec<Language>,
    /// Kind info by kind name for rules no language generated: the generic
    /// kinds, unless a language declares them, and the languages' kinds,
    /// each combined and loaded as its last declaration says.
    pub kinds: BTreeMap<String, Arc<KindInfo>>,
    /// The language that owns a kind, the last to declare it, as Gazelle's
    /// resolver maps a kind to one language: it indexes the existing rules
    /// of the kind no language generated wherever it runs
    /// ([`Languages::indexer`]).
    pub builtins: BTreeMap<String, usize>,
    /// The languages' names, in run order.
    pub names: Arc<Vec<String>>,
    /// For each language, whether the core reads its on/off directive
    /// ([`crate::config::LANGUAGE_SWITCH_VALUES`]): unless a language of the
    /// run declares a directive of its name, which is then that language's,
    /// or the core or the walk reads one.
    pub switches: Vec<bool>,
    /// How each language resolves, by name.
    pub resolution: Arc<BTreeMap<String, Resolution>>,
}

/// Gazelle's own load, which its generic kinds use.
fn generic_loads() -> Vec<LoadInfo> {
    vec![LoadInfo {
        name: "@bazel_gazelle//:def.bzl".to_owned(),
        symbols: vec!["gazelle".to_owned()],
        after: Vec::new(),
    }]
}

/// WORKSPACE names of modules Gazelle knows, used when `MODULE.bazel` gives
/// no apparent name.
const LEGACY_REPO_NAMES: &[(&str, &str)] = &[
    ("gazelle", "bazel_gazelle"),
    ("protobuf", "com_google_protobuf"),
    ("rules_go", "io_bazel_rules_go"),
];

pub(crate) fn kind_info(spec: &KindSpec) -> anyhow::Result<KindInfo> {
    let loaded_from = match &spec.loaded_from {
        Some(l) => Some(Label::parse(l).map_err(|e| anyhow::anyhow!("kind `{}`: {e}", spec.name))?),
        None => None,
    };
    Ok(KindInfo {
        name: spec.name.clone(),
        loaded_from,
        match_any: spec.match_any,
        match_attrs: spec.match_attrs.clone(),
        non_empty: spec.non_empty.clone(),
        substitute: spec.substitute.clone(),
        mergeable: spec.mergeable.clone(),
        resolve: spec.resolve.clone(),
        select_merge: spec.select_merge,
        qualified_map_kind: spec.qualified_map_kind,
    })
}

/// How language `spec` resolves.
pub fn resolution_of(spec: &LanguageSpec) -> Resolution {
    if spec.gazelle_resolution {
        Resolution::Gazelle
    } else {
        Resolution::Extension
    }
}

impl Languages {
    /// The tables for `specs`, in run order, with their extractions compiled
    /// for a run with `ctx`. Fails when two languages declare one kind in
    /// ways that conflict ([`KindSpec::combine`]), naming both.
    pub fn new(specs: &[LanguageSpec], ctx: &orion_extract::Context) -> anyhow::Result<Languages> {
        let mut out = Languages::default();
        for g in ["alias", "filegroup"] {
            out.kinds
                .insert(g.to_owned(), Arc::new(generic_kind(g).unwrap()));
        }
        // Each kind's declarations combined in run order, with the first
        // language to declare it, whose `select_merge` every later one shares.
        let mut combined: BTreeMap<&str, (KindSpec, usize)> = BTreeMap::new();
        for (i, spec) in specs.iter().enumerate() {
            for k in &spec.kinds {
                out.builtins.insert(k.name.clone(), i);
                let Some((sum, first)) = combined.get_mut(k.name.as_str()) else {
                    combined.insert(&k.name, (k.clone(), i));
                    continue;
                };
                *sum = sum.combine(k).map_err(|e| {
                    anyhow::anyhow!(
                        "kind `{}` is declared by languages `{}` and `{}` with {e}; declare it alike in both, or in one of them only",
                        k.name,
                        specs[*first].name,
                        spec.name
                    )
                })?;
            }
        }
        for (name, (k, _)) in &combined {
            out.kinds
                .insert((*name).to_owned(), Arc::new(kind_info(k)?));
        }
        for spec in specs {
            let mut spec = spec.clone();
            for k in &mut spec.kinds {
                let sum = &combined[k.name.as_str()].0;
                let load = if k.loaded_from.is_some() { &*k } else { sum };
                *k = KindSpec {
                    loaded_from: load.loaded_from.clone(),
                    workspace_repo: load.workspace_repo.clone(),
                    ..sum.clone()
                };
            }
            let kinds = spec
                .kinds
                .iter()
                .map(|k| kind_info(k).map(Arc::new))
                .collect::<anyhow::Result<_>>()?;
            let extract = spec
                .extract
                .iter()
                .map(|(key, e)| {
                    let compiled = Registry::builtin()
                        .compile_in(&e.spec, ctx)
                        .map_err(|err| {
                            anyhow::anyhow!("language `{}`: extract `{key}`: {err}", spec.name)
                        })?;
                    Ok((key.clone(), Arc::new(compiled)))
                })
                .collect::<anyhow::Result<_>>()?;
            out.langs.push(Language {
                spec,
                kinds,
                extract,
            });
        }
        out.names = Arc::new(specs.iter().map(|s| s.name.clone()).collect());
        let declared = |name: &str| {
            specs
                .iter()
                .any(|o| o.directives.iter().any(|(d, _)| d == name))
        };
        out.switches = specs
            .iter()
            .map(|s| !declared(&s.name) && !core_directive(&s.name))
            .collect();
        out.resolution = Arc::new(
            specs
                .iter()
                .map(|s| (s.name.clone(), resolution_of(s)))
                .collect(),
        );
        Ok(out)
    }

    /// The on/off directive lines of language `lang` among `directives`, in
    /// file order, under a prefix [`Languages::known_directives`] accepts for
    /// it; none for a language whose switch the core does not read.
    pub fn switch_lines<'d>(&self, lang: usize, directives: &'d [Directive]) -> Vec<&'d Directive> {
        if !self.switches[lang] {
            return Vec::new();
        }
        let spec = &self.langs[lang].spec;
        directives
            .iter()
            .filter(|d| {
                d.key == spec.name && (d.prefix == Prefix::Aspect || !spec.gazelle_resolution)
            })
            .collect()
    }

    /// The language that indexes an existing rule of `kind` no language
    /// generated, in a directory where `runs(index, name)` says whether a
    /// language runs: the kind's owner ([`Languages::builtins`]) when it
    /// runs there, as Gazelle's resolver maps a kind to one language. Where
    /// it does not, and it was declared without `gazelle_resolution`, the
    /// last other such language declaring the kind that runs there, as
    /// aspect-gazelle's orion host, which all extensions shared, indexed the
    /// rule through any extension enabled in its package. None when no
    /// language declares the kind, or none of those runs there.
    pub fn indexer(&self, kind: &str, runs: impl Fn(usize, &str) -> bool) -> Option<usize> {
        let owner = *self.builtins.get(kind)?;
        let extension = |i: usize| !self.langs[i].spec.gazelle_resolution;
        self.langs
            .iter()
            .enumerate()
            .rev()
            .filter(|(i, _)| *i == owner || extension(owner) && extension(*i))
            .find(|(i, l)| runs(*i, &l.spec.name) && l.kinds.iter().any(|k| k.name == kind))
            .map(|(i, _)| i)
    }

    /// The kind info of `kind` when a language of the run declares it, all
    /// its declarations combined: None for a kind none declares, a generic
    /// `filegroup` or `alias` included.
    pub fn declared(&self, kind: &str) -> Option<Arc<KindInfo>> {
        if !self.builtins.contains_key(kind) {
            return None;
        }
        self.kinds.get(kind).cloned()
    }

    /// The kind info language `lang` declares for `kind`.
    pub fn kind_of(&self, lang: usize, kind: &str) -> Option<Arc<KindInfo>> {
        self.langs[lang]
            .kinds
            .iter()
            .find(|k| k.name == kind)
            .cloned()
    }

    /// The loads the run's kinds need, as Gazelle's `AddKindToLoadList`
    /// builds them, after Gazelle's own.
    pub fn loads(&self, c: &Config) -> Vec<LoadInfo> {
        let mut loads = generic_loads();
        for lang in &self.langs {
            for (kind, spec) in lang.kinds.iter().zip(&lang.spec.kinds) {
                let Some(from) = &kind.loaded_from else {
                    continue;
                };
                if kind.name.is_empty() {
                    continue;
                }
                let symbol = kind.name.split('.').next().unwrap_or_default().to_owned();
                if loads.iter().any(|l| l.symbols.contains(&symbol)) {
                    continue;
                }
                let mut from = from.clone();
                let apparent = c.apparent_name(&from.repo);
                if !apparent.is_empty() {
                    from.repo = apparent;
                } else if let Some(repo) = &spec.workspace_repo {
                    from.repo = repo.clone();
                } else if let Some((_, legacy)) =
                    LEGACY_REPO_NAMES.iter().find(|(m, _)| *m == from.repo)
                {
                    from.repo = (*legacy).to_owned();
                }
                let name = from.to_string();
                match loads.iter_mut().find(|l| l.name == name) {
                    Some(l) => {
                        if !l.symbols.contains(&symbol) {
                            l.symbols.push(symbol);
                        }
                    }
                    None => loads.push(LoadInfo {
                        name,
                        symbols: vec![symbol],
                        after: Vec::new(),
                    }),
                }
            }
        }
        loads
    }

    /// Every directive a reader knows, and whether `# gazelle:` may spell
    /// it: the core's and the walk's, which Gazelle defines but for
    /// [`crate::config::ORION_CORE_DIRECTIVES`], the languages', and the
    /// on/off directive of each language with a switch, which aspect-gazelle
    /// defined for its extensions, so `# gazelle:` may spell it but for a
    /// language declared with `gazelle_resolution`, whose Gazelle
    /// counterpart defines no such directive. A directive several languages
    /// declare may use `# gazelle:` when one of them allows it.
    pub fn known_directives(&self) -> BTreeMap<String, bool> {
        let mut known: BTreeMap<String, bool> = crate::config::CORE_DIRECTIVES
            .iter()
            .chain(crate::walk::WALK_DIRECTIVES)
            .map(|s| (s.to_string(), true))
            .chain(
                crate::config::ORION_CORE_DIRECTIVES
                    .iter()
                    .map(|s| (s.to_string(), false)),
            )
            .collect();
        for l in &self.langs {
            for (name, spec) in &l.spec.directives {
                *known.entry(name.clone()).or_default() |= spec.gazelle_prefix;
            }
        }
        for (l, switch) in self.langs.iter().zip(&self.switches) {
            if *switch {
                known.insert(l.spec.name.clone(), !l.spec.gazelle_resolution);
            }
        }
        known
    }

    /// Whether language `lang` reads directive `d`: it declares it, under
    /// `# aspect:`, or under `# gazelle:` when it allows that.
    pub fn reads(&self, lang: usize, d: &Directive) -> bool {
        self.langs[lang].spec.directives.iter().any(|(name, spec)| {
            *name == d.key && (d.prefix == Prefix::Aspect || spec.gazelle_prefix)
        })
    }
}

/// Whether the core or the walk reads directive `key`.
fn core_directive(key: &str) -> bool {
    crate::config::CORE_DIRECTIVES
        .iter()
        .chain(crate::config::ORION_CORE_DIRECTIVES)
        .chain(crate::walk::WALK_DIRECTIVES)
        .any(|d| *d == key)
}

/// An error for each directive of `f` no reader knows, and for each Orion
/// directive written with `# gazelle:`, which accepts only the directives
/// reference generators define.
pub fn directive_errors(f: &File, known: &BTreeMap<String, bool>) -> Vec<String> {
    f.directives
        .iter()
        .filter_map(|d| match known.get(&d.key) {
            None => Some(format!(
                "{}: unknown directive: {}{}",
                f.path.display(),
                d.prefix.as_str(),
                d.key
            )),
            Some(false) if d.prefix == Prefix::Gazelle => Some(format!(
                "{}: gazelle:{key} is a directive of `aspect generate`, which Gazelle does not define; write it as # aspect:{key}",
                f.path.display(),
                key = d.key
            )),
            Some(_) => None,
        })
        .collect()
}

/// `loads` with the `.bzl` files of `map_kind` replacements added.
pub fn apply_kind_mappings(mapped: &[MappedKind], loads: &[LoadInfo]) -> Vec<LoadInfo> {
    let mut out = loads.to_vec();
    for m in mapped {
        match out.iter_mut().find(|l| l.name == m.kind_load) {
            Some(l) => l.symbols.push(m.kind_name.clone()),
            None => out.push(LoadInfo {
                name: m.kind_load.clone(),
                symbols: vec![m.kind_name.clone()],
                after: Vec::new(),
            }),
        }
    }
    out
}

/// The replacement `map_kind` gives `kind`, followed transitively; an error
/// on a loop.
pub fn lookup_map_kind(
    kind_map: &BTreeMap<String, MappedKind>,
    kind: &str,
) -> Result<Option<MappedKind>, String> {
    Ok(map_kind_steps(kind_map, kind)?.pop())
}

/// Each replacement of the `map_kind` chain from `kind`, in order, ending
/// with the one [`lookup_map_kind`] gives; an error on a loop.
pub fn map_kind_steps(
    kind_map: &BTreeMap<String, MappedKind>,
    kind: &str,
) -> Result<Vec<MappedKind>, String> {
    let mut steps = Vec::new();
    let mut seen = BTreeSet::new();
    let mut path = vec![kind.to_owned()];
    let mut kind = kind.to_owned();
    while let Some(repl) = kind_map.get(&kind) {
        path.push(repl.kind_name.clone());
        if !seen.insert(repl.kind_name.clone()) {
            return Err(format!(
                "found loop of map_kind replacements: {}",
                path.join(" -> ")
            ));
        }
        steps.push(repl.clone());
        if kind == repl.kind_name {
            break;
        }
        kind = repl.kind_name.clone();
    }
    Ok(steps)
}

/// The replacement `map_kind` gives a rule of kind `kind` that its language
/// emitted with `map_kind_key` `key`: the key's, followed transitively, when
/// a directive maps the key, else the kind's ([`lookup_map_kind`]). A keyed
/// replacement's `from_kind` is `kind`, the kind the meta-resolver reads
/// the rule as. An error on a loop.
pub fn lookup_keyed_map_kind(
    kind_map: &BTreeMap<String, MappedKind>,
    key: Option<&str>,
    kind: &str,
) -> Result<Option<MappedKind>, String> {
    match key.filter(|k| kind_map.contains_key(*k)) {
        Some(key) => Ok(lookup_map_kind(kind_map, key)?.map(|m| MappedKind {
            from_kind: kind.to_owned(),
            ..m
        })),
        None => lookup_map_kind(kind_map, kind),
    }
}

/// `alias_kind`'s map with each wrapped kind replaced by its `map_kind`
/// replacement, so it names the kinds generated rules carry after mapping.
pub fn resolve_alias_map(
    alias_map: &BTreeMap<String, String>,
    kind_map: &BTreeMap<String, MappedKind>,
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut out = BTreeMap::new();
    let mut errs = Vec::new();
    for (alias, wrapped) in alias_map {
        let mut wrapped = wrapped.clone();
        match lookup_map_kind(kind_map, &wrapped) {
            Err(e) => errs.push(e),
            Ok(Some(r)) => wrapped = r.kind_name,
            Ok(None) => {}
        }
        out.insert(alias.clone(), wrapped);
    }
    (out, errs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(from: &str, to: &str) -> MappedKind {
        MappedKind {
            from_kind: from.into(),
            kind_name: to.into(),
            kind_load: "//:x.bzl".into(),
        }
    }

    #[test]
    fn map_kind_follows_chains_and_reports_loops() {
        let m = BTreeMap::from([
            ("a".to_owned(), mk("a", "b")),
            ("b".to_owned(), mk("b", "c")),
        ]);
        assert_eq!(lookup_map_kind(&m, "a").unwrap().unwrap().kind_name, "c");
        assert_eq!(lookup_map_kind(&m, "z").unwrap(), None);
        assert_eq!(
            map_kind_steps(&m, "a").unwrap(),
            [mk("a", "b"), mk("b", "c")]
        );
        assert_eq!(map_kind_steps(&m, "b").unwrap(), [mk("b", "c")]);
        assert_eq!(map_kind_steps(&m, "z").unwrap(), []);
        let looped = BTreeMap::from([
            ("a".to_owned(), mk("a", "b")),
            ("b".to_owned(), mk("b", "a")),
        ]);
        assert_eq!(
            lookup_map_kind(&looped, "a").unwrap_err(),
            "found loop of map_kind replacements: a -> b -> a -> b"
        );
        let aliases = BTreeMap::from([("w".to_owned(), "a".to_owned())]);
        assert_eq!(resolve_alias_map(&aliases, &m).0["w"], "c");
    }

    #[test]
    fn keyed_map_kind_follows_the_key_then_the_kind() {
        let m = BTreeMap::from([
            ("a".to_owned(), mk("a", "b")),
            ("a:unit".to_owned(), mk("a", "u")),
            ("u".to_owned(), mk("u", "v")),
        ]);
        let keyed = lookup_keyed_map_kind(&m, Some("a:unit"), "x")
            .unwrap()
            .unwrap();
        assert_eq!(
            (keyed.from_kind.as_str(), keyed.kind_name.as_str()),
            ("x", "v")
        );
        let unkeyed = lookup_keyed_map_kind(&m, None, "a").unwrap().unwrap();
        assert_eq!(
            (unkeyed.from_kind.as_str(), unkeyed.kind_name.as_str()),
            ("a", "b")
        );
        let unmapped_key = lookup_keyed_map_kind(&m, Some("a:e2e"), "a")
            .unwrap()
            .unwrap();
        assert_eq!(unmapped_key.kind_name, "b");
        assert_eq!(lookup_keyed_map_kind(&m, Some("a:e2e"), "z").unwrap(), None);
        let looped = BTreeMap::from([
            ("a:unit".to_owned(), mk("a", "b")),
            ("b".to_owned(), mk("b", "a:unit")),
        ]);
        assert!(lookup_keyed_map_kind(&looped, Some("a:unit"), "a").is_err());
    }
}
