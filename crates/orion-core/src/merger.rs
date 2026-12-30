//! Merging generated rules into a BUILD file and fixing its loads: Gazelle's
//! `merger` package.
//!
//! [`merge_file`] runs twice per directory. Before resolution it merges each
//! generated rule's mergeable attributes into the existing rule it matches,
//! or inserts it; empty rules whose generated counterpart is gone are
//! deleted. After resolution it merges the resolve attributes. A generated
//! rule matches an existing one of its kind (or of a kind `alias_kind`
//! declares a wrapper of) with its name, else with equal `match_attrs`, else,
//! for `match_any` kinds, the one existing rule of the kind.
//!
//! [`LoadFixer`] then adds the loads the file's rules need and removes the
//! ones nothing uses, for the `.bzl` files the languages know.

use std::collections::{BTreeMap, BTreeSet};

use orion_axl::values::SelectMerge;

use crate::failure::{self, Coded, Note};
use crate::merge::{Globs, MergeOptions, map_expr_strings, merge_rules};
use crate::rule::{File, KindInfo, Load, Rule};
use starlark_cst::Expr;

/// Which attributes a merge merges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// The kinds' mergeable attributes, before rules are indexed.
    PreResolve,
    /// The kinds' resolve attributes, after resolution.
    PostResolve,
}

/// A generated rule and where it went.
#[derive(Debug, Clone)]
pub enum GenRule {
    /// A rule the file does not hold: merged into the existing rule it
    /// matched, or not merged.
    Generated(Rule),
    /// A rule that matched none, inserted into the file as its rule of this
    /// id. The file's rule is the generated rule from then on, as in
    /// Gazelle, where the file holds the generated rule itself: resolution
    /// sets its attributes, and the merge after it matches by it, or leaves
    /// it out once the file no longer holds it.
    Inserted(u64),
}

impl GenRule {
    /// The rule: the file's for an inserted one, None if the file no longer
    /// holds it.
    pub fn rule<'a>(&'a self, file: &'a File) -> Option<&'a Rule> {
        match self {
            GenRule::Generated(rule) => Some(rule),
            GenRule::Inserted(id) => file.rule(*id),
        }
    }
}

/// The arguments of [`merge_file`].
pub struct MergeArgs<'a> {
    pub phase: Phase,
    /// Rules whose generator found nothing to generate: matching existing
    /// rules are merged with them and deleted when empty.
    pub empty: &'a [Rule],
    pub generated: &'a mut [GenRule],
    /// The kind info of a rule.
    pub kind_info: &'a dyn Fn(&Rule) -> KindInfo,
    /// Wrapper kinds and the kinds they wrap, from `alias_kind`.
    pub aliased: &'a BTreeMap<String, String>,
    pub opts: MergeOptions,
    /// How values holding a glob merge.
    pub globs: Globs<'a>,
}

/// Merges generated rules into `file`, as Gazelle's `MergeFile`. Messages go
/// to `log`. Returns the errors of the rules whose attributes could not all
/// be merged ([`merge_rules`]), one per rule, as Gazelle returns them after
/// the whole file.
///
/// The rule an empty rule merges into goes when it is left empty by the
/// empty rule's kind info, or, when both are of an `alias_kind` wrapper's
/// kind, by that of the kind the wrapper wraps
/// ([`crate::rule::Private::wrapped_kind`]): Gazelle's merge decides by the
/// kind the rule it empties wraps, when it wraps one.
///
/// An empty rule leaves the private data of the rule it merges into as it
/// was: Gazelle's merge gives that rule the empty rule's private attributes,
/// which are none, so a rule the merge keeps carries no trace of the
/// language that emptied it, and one a generated rule then matches takes
/// the generated rule's.
pub fn merge_file(file: &mut File, args: MergeArgs<'_>, log: &mut Vec<Note>) -> Vec<Coded> {
    let mut errs = Vec::new();
    let filename = file.path.to_string_lossy().into_owned();
    let merge_attrs = |info: &KindInfo| match args.phase {
        Phase::PreResolve => info.mergeable.clone(),
        Phase::PostResolve => info.resolve.clone(),
    };

    for empty in args.empty {
        let info = (args.kind_info)(empty);
        if let Ok(Some(i)) = find_match(&file.rules, empty, &info, false, args.aliased) {
            if file.rules[i].should_keep() {
                continue;
            }
            let private = std::mem::take(&mut file.rules[i].private);
            errs.extend(unmergeable(merge_rules(
                empty,
                &mut file.rules[i],
                &merge_attrs(&info),
                SelectMerge::Platforms,
                &filename,
                args.opts,
                args.globs,
                log,
            )));
            file.rules[i].private = private;
            let wrapped = empty
                .private
                .wrapped_kind
                .as_deref()
                .filter(|_| file.rules[i].kind() == empty.kind());
            if file.rules[i].is_empty(wrapped.unwrap_or(&info)) {
                file.rules[i].delete();
            }
        }
    }
    file.sync();

    let mut matches: Vec<Result<Option<u64>, String>> = Vec::with_capacity(args.generated.len());
    let mut substitutions: BTreeMap<String, String> = BTreeMap::new();
    for g in args.generated.iter() {
        let Some(rule) = g.rule(file) else {
            matches.push(Ok(None));
            continue;
        };
        let info = (args.kind_info)(rule);
        let m = find_match(&file.rules, rule, &info, true, args.aliased);
        if let Ok(Some(i)) = &m {
            let old = &file.rules[*i];
            if old.name() != rule.name() {
                substitutions.insert(rule.name(), old.name());
            }
        }
        matches.push(m.map(|m| m.map(|i| file.rules[i].id())));
    }

    if !substitutions.is_empty() {
        for g in args.generated.iter_mut() {
            if let GenRule::Generated(rule) = g {
                let info = (args.kind_info)(rule);
                substitute_rule(rule, &substitutions, &info);
            }
        }
    }

    for (g, m) in args.generated.iter_mut().zip(matches) {
        match m {
            Err(_) => {}
            Ok(None) => {
                *g = match std::mem::replace(g, GenRule::Inserted(0)) {
                    GenRule::Generated(rule) => GenRule::Inserted(match rule.private.insert_at {
                        Some(index) => file.insert_rule_at(rule, index),
                        None => file.insert_rule(rule),
                    }),
                    inserted => inserted,
                };
            }
            Ok(Some(id)) => {
                let copy;
                let src = match g {
                    GenRule::Generated(rule) => &*rule,
                    GenRule::Inserted(i) => match file.rule(*i) {
                        Some(rule) => {
                            copy = rule.clone();
                            &copy
                        }
                        None => continue,
                    },
                };
                let info = (args.kind_info)(src);
                let attrs = merge_attrs(&info);
                let selects = match args.phase {
                    Phase::PreResolve => SelectMerge::Platforms,
                    Phase::PostResolve => info.select_merge,
                };
                let dst = file.rule_mut(id).expect("a matched rule is in the file");
                errs.extend(unmergeable(merge_rules(
                    src, dst, &attrs, selects, &filename, args.opts, args.globs, log,
                )));
            }
        }
    }
    errs
}

/// The error of a rule whose attributes could not all be merged: their
/// errors on lines of one message, as Gazelle joins a rule's, with a code
/// for each.
fn unmergeable(errs: Vec<String>) -> Option<Coded> {
    (!errs.is_empty()).then(|| Coded {
        codes: vec![failure::UNMERGEABLE_EXPRESSION.to_owned(); errs.len()],
        text: errs.join("\n"),
        subject: None,
    })
}

/// Renames local labels in the substitutable attributes of `r` whose rules
/// matched existing rules of another name.
fn substitute_rule(r: &mut Rule, subs: &BTreeMap<String, String>, info: &KindInfo) {
    for attr in &info.substitute {
        let Some(expr) = r.attr(attr) else { continue };
        let mapped = map_expr_strings(
            expr,
            &|s| match subs.get(s.strip_prefix(':').unwrap_or(s)) {
                Some(rename) => format!(":{rename}"),
                None => s.to_owned(),
            },
        );
        match mapped {
            Some(e) => r.set_attr(attr, e),
            None => r.del_attr(attr),
        }
    }
}

/// The index in `rules` of the rule `x` merges into, as Gazelle's `Match`:
/// `Ok(None)` when there is none, an error when the match is ambiguous or a
/// rule of another kind has the name (errors only when `want_error`).
pub fn find_match(
    rules: &[Rule],
    x: &Rule,
    info: &KindInfo,
    want_error: bool,
    aliased: &BTreeMap<String, String>,
) -> Result<Option<usize>, String> {
    let xname = x.name();
    let xkind = x.kind();
    let is_kind =
        |y: &Rule| y.kind() == xkind || aliased.get(y.kind()).map(String::as_str) == Some(xkind);
    let name_matches: Vec<usize> = (0..rules.len())
        .filter(|&i| rules[i].name() == xname)
        .collect();
    let kind_matches: Vec<usize> = (0..rules.len()).filter(|&i| is_kind(&rules[i])).collect();
    let fail = |msg: String| if want_error { Err(msg) } else { Ok(None) };

    if name_matches.len() == 1 {
        let y = &rules[name_matches[0]];
        if is_kind(y) {
            return Ok(Some(name_matches[0]));
        }
        if !xname.is_empty() {
            return fail(format!(
                "could not merge {xkind}({xname}): a rule of the same name has kind {}",
                y.kind()
            ));
        }
    }
    if name_matches.len() > 1 && !xname.is_empty() {
        return fail(format!(
            "could not merge {xkind}({xname}): multiple rules have the same name"
        ));
    }
    for key in &info.match_attrs {
        let attr_matches: Vec<usize> = kind_matches
            .iter()
            .copied()
            .filter(|&i| attr_match(x, &rules[i], key))
            .collect();
        match attr_matches.len() {
            0 => {}
            1 => return Ok(Some(attr_matches[0])),
            _ => {
                return fail(format!(
                    "could not merge {xkind}({xname}): multiple rules have the same attribute {key}"
                ));
            }
        }
    }
    if info.match_any {
        match kind_matches.len() {
            0 => {}
            1 => return Ok(Some(kind_matches[0])),
            _ => {
                return fail(format!(
                    "could not merge {xkind}({xname}): multiple rules have the same kind but different names"
                ));
            }
        }
    }
    Ok(None)
}

fn attr_match(x: &Rule, y: &Rule, key: &str) -> bool {
    if let Some(xv) = x.attr_string(key)
        && !xv.is_empty()
        && Some(&xv) == y.attr_string(key).as_ref()
    {
        return true;
    }
    let (Some(mut xs), Some(mut ys)) = (x.attr_strings(key), y.attr_strings(key)) else {
        return false;
    };
    if xs.len() != ys.len() {
        return false;
    }
    xs.sort();
    ys.sort();
    xs == ys
}

/// A `.bzl` file a language loads symbols from, as Gazelle's `LoadInfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadInfo {
    pub name: String,
    pub symbols: Vec<String>,
    /// Kinds of rules a new load of the file must come after.
    pub after: Vec<String>,
}

/// Fixes the loads of known `.bzl` files: Gazelle's `LoadFixer`.
#[derive(Debug, Clone)]
pub struct LoadFixer {
    known: Vec<LoadInfo>,
    files: BTreeSet<String>,
    symbols: BTreeMap<String, String>,
}

impl LoadFixer {
    pub fn new(known: &[LoadInfo]) -> LoadFixer {
        let mut symbols = BTreeMap::new();
        for l in known {
            for s in &l.symbols {
                symbols.insert(s.clone(), l.name.clone());
            }
        }
        LoadFixer {
            files: known.iter().map(|l| l.name.clone()).collect(),
            known: known.to_vec(),
            symbols,
        }
    }

    /// Adds the loads `f`'s rules need and drops the known symbols nothing
    /// uses, keeping symbols the file loads from files the fixer does not
    /// know.
    ///
    /// A symbol is needed, and gets a load, where Gazelle's `fixLoads` reads
    /// it: a call's callee or positional argument, the object of a `.`, or
    /// the right-hand side of an assignment other than a top-level one to a
    /// name, such as a keyword argument. A loaded symbol the file reads
    /// anywhere else, such as a dict value, stays where it is loaded, as
    /// dropping it would leave the file failing to load, unless the fixer
    /// gives it to a load, which then binds it. The file is walked for those
    /// reads only when a load holds a known symbol no load is given.
    pub fn fix(&self, f: &mut File) {
        f.sync();
        let mut other_loaded = BTreeSet::new();
        for l in &f.loads {
            if !self.files.contains(l.name()) {
                other_loaded.extend(l.symbols());
            }
        }

        let mut used: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut assigned = BTreeSet::new();
        f.for_each_stmt(|stmt| {
            let mut stack = Vec::new();
            starlark_cst::walk(stmt, &mut stack, &mut |x, stk| {
                let mut idents: Vec<&str> = Vec::new();
                match x {
                    Expr::Call(c) => {
                        let f = match &c.x {
                            Expr::Dot(d) => d.x.as_ident(),
                            other => other.as_ident(),
                        };
                        let Some(f) = f else { return true };
                        idents.push(f);
                        idents.extend(c.list.iter().filter_map(Expr::as_ident));
                    }
                    Expr::Dot(d) => match d.x.as_ident() {
                        Some(id) => idents.push(id),
                        None => return true,
                    },
                    Expr::Assign(a) => {
                        if let Some(id) = a.lhs.as_ident()
                            && stk.is_empty()
                        {
                            assigned.insert(id.to_owned());
                        } else if let Some(id) = a.rhs.as_ident() {
                            if !assigned.contains(id) {
                                idents.push(id);
                            }
                        } else if let Expr::List(l) = &a.rhs {
                            for e in &l.list {
                                if let Some(id) = e.as_ident()
                                    && !assigned.contains(id)
                                {
                                    idents.push(id);
                                }
                            }
                        } else {
                            return true;
                        }
                    }
                    _ => return true,
                }
                for id in idents {
                    let Some(file) = self.symbols.get(id) else {
                        continue;
                    };
                    if other_loaded.contains(id) {
                        continue;
                    }
                    used.entry(file.clone()).or_default().insert(id.to_owned());
                }
                true
            });
        });

        let given: BTreeSet<&String> = used.values().flatten().collect();
        let mut kept = BTreeSet::new();
        for l in f.loads.iter().filter(|l| self.files.contains(l.name())) {
            kept.extend(
                l.symbols()
                    .into_iter()
                    .filter(|s| self.symbols.contains_key(s) && !given.contains(s)),
            );
        }
        if !kept.is_empty() {
            let mut read = BTreeSet::new();
            f.for_each_stmt(|stmt| {
                read_names(stmt, &mut |id| {
                    read.insert(id.to_owned());
                })
            });
            kept.retain(|s| read.contains(s));
        }
        let empty = BTreeSet::new();
        for known in &self.known {
            let file = &known.name;
            let wanted = used.get(file).unwrap_or(&empty);
            let mut first = true;
            for l in f.loads.iter_mut().filter(|l| l.name() == file) {
                if first {
                    fix_load(l, wanted, &kept, &self.symbols);
                    first = false;
                } else {
                    fix_load(l, &empty, &kept, &self.symbols);
                }
                if l.is_empty() {
                    l.delete();
                }
            }
            if first && !wanted.is_empty() {
                let mut load = Load::new(file);
                fix_load(&mut load, wanted, &kept, &self.symbols);
                let index = new_load_index(f, &known.after);
                f.insert_load(load, index);
            }
        }
    }
}

/// Gives `load` the `symbols` it should bind and removes its other known
/// symbols but those `kept`.
fn fix_load(
    load: &mut Load,
    symbols: &BTreeSet<String>,
    kept: &BTreeSet<String>,
    known: &BTreeMap<String, String>,
) {
    for s in symbols {
        load.add(s);
    }
    for s in load.symbols() {
        if known.contains_key(&s) && !symbols.contains(&s) && !kept.contains(&s) {
            load.remove(&s);
        }
    }
}

/// Calls `f` with each name `x` reads as a variable: every identifier but
/// those it binds, an assignment's or a `for`'s targets, a keyword argument's
/// name and a parameter's name. Scopes are not tracked, so a comprehension
/// variable or parameter that shadows a global reads as the global too.
fn read_names<'a>(x: &'a Expr, f: &mut dyn FnMut(&'a str)) {
    match x {
        Expr::Ident(i) => f(&i.name),
        Expr::Assign(a) => {
            read_target(&a.lhs, f);
            read_names(&a.rhs, f);
        }
        Expr::For(s) => {
            read_target(&s.vars, f);
            read_names(&s.x, f);
            s.body.iter().for_each(|b| read_names(b, f));
        }
        Expr::ForClause(c) => {
            read_target(&c.vars, f);
            read_names(&c.x, f);
        }
        Expr::Def(d) => {
            d.params.iter().for_each(|p| read_param(p, f));
            d.body.iter().for_each(|b| read_names(b, f));
        }
        Expr::Lambda(l) => {
            l.params.iter().for_each(|p| read_param(p, f));
            l.body.iter().for_each(|b| read_names(b, f));
        }
        _ => starlark_cst::for_each_child(x, &mut |c| read_names(c, f)),
    }
}

/// [`read_names`] for an assignment target: the names it binds are not
/// read, while an index or a `.` in it reads its operands.
fn read_target<'a>(x: &'a Expr, f: &mut dyn FnMut(&'a str)) {
    match x {
        Expr::Ident(_) => {}
        Expr::Tuple(t) => t.list.iter().for_each(|e| read_target(e, f)),
        Expr::List(l) => l.list.iter().for_each(|e| read_target(e, f)),
        Expr::Paren(p) => read_target(&p.x, f),
        _ => read_names(x, f),
    }
}

/// [`read_names`] for a parameter: only a default value is read.
fn read_param<'a>(x: &'a Expr, f: &mut dyn FnMut(&'a str)) {
    if let Expr::Assign(a) = x {
        read_names(&a.rhs, f);
    }
}

fn new_load_index(f: &File, after: &[String]) -> usize {
    let mut index = 0;
    for r in &f.rules {
        if after.iter().any(|a| a == r.kind()) && r.index() >= index {
            index = r.index() + 1;
        }
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn file(src: &str) -> File {
        File::from_data(Path::new("BUILD.bazel"), "", src.as_bytes().to_vec()).unwrap()
    }

    fn kind(name: &str) -> KindInfo {
        KindInfo {
            name: name.into(),
            non_empty: Some(vec!["srcs".into()]),
            mergeable: vec!["srcs".into()],
            resolve: vec!["deps".into()],
            ..KindInfo::default()
        }
    }

    fn generated(kind: &str, name: &str, srcs: &[&str]) -> GenRule {
        let mut r = Rule::new(kind, name);
        r.set_attr("srcs", Expr::string_list(srcs.iter().copied()));
        GenRule::Generated(r)
    }

    #[test]
    fn merges_by_name_inserts_the_rest_and_deletes_empties() {
        let mut f = file("x(name = \"a\", srcs = [\"old\"])\nx(name = \"gone\", srcs = [\"g\"])\n");
        let mut gens = vec![generated("x", "a", &["new"]), generated("x", "b", &["b"])];
        let empty = vec![Rule::new("x", "gone")];
        let mut log = Vec::new();
        merge_file(
            &mut f,
            MergeArgs {
                phase: Phase::PreResolve,
                empty: &empty,
                generated: &mut gens,
                kind_info: &|r: &Rule| kind(r.kind()),
                aliased: &BTreeMap::new(),
                opts: MergeOptions::default(),
                globs: crate::merge::Globs::default(),
            },
            &mut log,
        );
        assert!(matches!(gens[0], GenRule::Generated(_)));
        assert!(matches!(gens[1], GenRule::Inserted(_)));
        assert_eq!(
            String::from_utf8(f.format()).unwrap(),
            "x(\n    name = \"a\",\n    srcs = [\"new\"],\n)\n\nx(\n    name = \"b\",\n    srcs = [\"b\"],\n)\n"
        );
    }

    /// An inserted rule is the file's: what resolution sets on it stays
    /// through the merge after resolution, which matches by it.
    #[test]
    fn an_inserted_rule_is_the_files() {
        let mut f = file("");
        let mut gens = vec![generated("x", "b", &["b"])];
        let merge = |f: &mut File, gens: &mut [GenRule], phase| {
            merge_file(
                f,
                MergeArgs {
                    phase,
                    empty: &[],
                    generated: gens,
                    kind_info: &|r: &Rule| kind(r.kind()),
                    aliased: &BTreeMap::new(),
                    opts: MergeOptions::default(),
                    globs: crate::merge::Globs::default(),
                },
                &mut Vec::new(),
            )
        };
        merge(&mut f, &mut gens, Phase::PreResolve);
        let GenRule::Inserted(id) = gens[0] else {
            panic!("{:?}", gens[0]);
        };
        let r = f.rule_mut(id).unwrap();
        r.set_attr("deps", Expr::string_list([":c"]));
        merge(&mut f, &mut gens, Phase::PostResolve);
        assert!(matches!(gens[0], GenRule::Inserted(i) if i == id));
        assert_eq!(
            String::from_utf8(f.format()).unwrap(),
            "x(\n    name = \"b\",\n    srcs = [\"b\"],\n    deps = [\":c\"],\n)\n"
        );
    }

    #[test]
    fn matching_by_attribute_and_errors() {
        let f = file("x(name = \"old\", importpath = \"p\")\ny(name = \"a\")\n");
        let mut info = kind("x");
        info.match_attrs = vec!["importpath".into()];
        let mut r = Rule::new("x", "new");
        r.set_attr("importpath", Expr::string("p"));
        let none = BTreeMap::new();
        assert_eq!(find_match(&f.rules, &r, &info, true, &none), Ok(Some(0)));
        let clash = Rule::new("x", "a");
        assert_eq!(
            find_match(&f.rules, &clash, &info, true, &none).unwrap_err(),
            "could not merge x(a): a rule of the same name has kind y"
        );
        let aliased = BTreeMap::from([("y".to_owned(), "x".to_owned())]);
        assert_eq!(
            find_match(&f.rules, &clash, &info, true, &aliased),
            Ok(Some(1))
        );
    }

    #[test]
    fn load_fixer_adds_used_and_drops_unused() {
        let known = [
            LoadInfo {
                name: "@rules_x//:defs.bzl".into(),
                symbols: vec!["x_library".into(), "x_test".into()],
                after: vec![],
            },
            LoadInfo {
                name: "@bazel_skylib//lib:selects.bzl".into(),
                symbols: vec!["selects".into()],
                after: vec![],
            },
        ];
        let mut f = file(
            "load(\"@rules_x//:defs.bzl\", \"x_test\")\n\nx_library(name = \"a\")\n\nselects.config_setting_group(name = \"b\")\n",
        );
        LoadFixer::new(&known).fix(&mut f);
        assert_eq!(
            String::from_utf8(f.format()).unwrap(),
            "load(\"@bazel_skylib//lib:selects.bzl\", \"selects\")\nload(\"@rules_x//:defs.bzl\", \"x_library\")\n\nx_library(name = \"a\")\n\nselects.config_setting_group(name = \"b\")\n"
        );
    }

    fn fix_known_x(src: &str) -> String {
        let known = [LoadInfo {
            name: "//:x.bzl".into(),
            symbols: vec!["x_a".into(), "x_b".into(), "x_c".into()],
            after: vec![],
        }];
        let mut f = file(src);
        LoadFixer::new(&known).fix(&mut f);
        String::from_utf8(f.format()).unwrap()
    }

    #[test]
    fn load_fixer_keeps_a_symbol_the_file_reads_outside_a_call() {
        assert_eq!(
            fix_known_x(
                "load(\"//:x.bzl\", \"x_a\", \"x_b\", \"x_c\")\n\nRULES = {\"a\": x_a, \"b\": [x_b]}\n"
            ),
            "load(\"//:x.bzl\", \"x_a\", \"x_b\")\n\nRULES = {\n    \"a\": x_a,\n    \"b\": [x_b],\n}\n"
        );
    }

    #[test]
    fn load_fixer_reads_no_bound_name() {
        assert_eq!(
            fix_known_x(
                "load(\"//:x.bzl\", \"x_a\", \"x_b\", \"x_c\")\n\ny(name = \"y\", x_a = 1)\n\nz = [1 for x_b in []]\n\nw = lambda x_c: 1\n"
            ),
            "y(\n    name = \"y\",\n    x_a = 1,\n)\n\nz = [1 for x_b in []]\n\nw = lambda x_c: 1\n"
        );
    }

    #[test]
    fn load_fixer_keeps_a_read_symbol_of_a_later_load_once() {
        assert_eq!(
            fix_known_x(
                "load(\"//:x.bzl\", \"x_a\")\nload(\"//:x.bzl\", \"x_a\", \"x_b\")\n\nx_a(name = \"a\")\n\nR = {\"b\": x_b}\n"
            ),
            "load(\"//:x.bzl\", \"x_a\", \"x_b\")\n\nx_a(name = \"a\")\n\nR = {\"b\": x_b}\n"
        );
    }

    #[test]
    fn load_fixer_moves_a_called_symbol_to_the_file_it_is_known_from() {
        let known = [
            LoadInfo {
                name: "//:x.bzl".into(),
                symbols: vec!["x_a".into()],
                after: vec![],
            },
            LoadInfo {
                name: "//:y.bzl".into(),
                symbols: vec!["x_a".into()],
                after: vec![],
            },
        ];
        let mut f = file("load(\"//:x.bzl\", \"x_a\")\n\nx_a(name = \"a\")\n");
        LoadFixer::new(&known).fix(&mut f);
        assert_eq!(
            String::from_utf8(f.format()).unwrap(),
            "load(\"//:y.bzl\", \"x_a\")\n\nx_a(name = \"a\")\n"
        );
    }

    #[test]
    fn load_fixer_adds_no_load_for_a_symbol_read_outside_a_call() {
        assert_eq!(
            fix_known_x("RULES = {\"a\": x_a}\n"),
            "RULES = {\"a\": x_a}\n"
        );
    }
}
