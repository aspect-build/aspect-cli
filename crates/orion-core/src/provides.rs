//! Which of a generated rule's `provides` the rule, as merged, backs.
//!
//! A language declares what a generated rule provides from the files it chose
//! for the rule, but the merge may keep what the existing rule holds instead:
//! an attribute marked `# keep`, a value it cannot merge (a `glob()`, a
//! `select()` not keyed by platform), or an attribute the kind does not
//! merge. Such a rule lacks some of the files the generator chose, and an
//! import of one of them must not resolve to it. So a symbol naming a `file`
//! (`orion.Symbol(lang, imp, file = ...)`) is indexed only while the merged
//! rule may hold that file in an attribute the generated rule lists it in
//! ([`file_attrs`], recorded before the merge). Such an attribute holds the
//! file when:
//!
//! - the merged rule lacks it, or merges it after resolution and owns its
//!   value there (the ownership query's `resolve` state is owned or partial):
//!   the merge after resolution sets the generated value, which lists it;
//! - otherwise, its value as merged may hold the file ([`Held`]): a string or
//!   a list holds the files its strings name in the rule's package (a plain
//!   path, `:name`, `//pkg:name` or `//pkg` of this package, in the main
//!   repository) that are regular files the walk lists there and no rule of
//!   the package is named like, through `+` of lists, parentheses and the
//!   branches of a `select()`; a `glob()` holds the files its patterns match
//!   and its excludes do not. Any other value may hold any file: a string
//!   naming no such file (a rule, which Bazel resolves the name to even when
//!   a file shares it, or a target a macro creates under a name of its own,
//!   such as `:jsons_files`) or a label of another package or repository, a
//!   `+` of strings, a name, another call, or a list entry that is not a
//!   string.
//!
//! A symbol of no file, or of a file the generated rule lists in no
//! attribute, is always indexed. An import whose every symbol names a file
//! the rule lacks is recorded as lacking ([`Backing::lacking`]), with each
//! attribute it is lacking in, why the merge left that attribute's value as
//! it is, and the value, so that a language can tell an importer which rule
//! lacks the file, and what to change, rather than resolve the import
//! elsewhere. A rule marked `# keep` takes no private data from the
//! generated rule, so it has no `provides` and is indexed through its
//! language's `imports` hook, as Gazelle indexes it.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use orion_axl::host::LackingAttr;
use orion_axl::ownership::State;
use orion_axl::values::Symbol;
use orion_axl::view::ExprValue;
use starlark_cst::{CallExpr, Expr};

use crate::glob;
use crate::merge::ownership;
use crate::rule::{KindInfo, Rule};

/// For each file a symbol of `r`'s `provides` names, the attributes of `r`,
/// a generated rule of package `rel`, that name it, every entry read as the
/// file it names; files no attribute names are left out.
pub fn file_attrs(r: &Rule, rel: &str) -> BTreeMap<String, Vec<String>> {
    let files: BTreeSet<&str> = r
        .private
        .provides
        .iter()
        .filter_map(|s| s.file.as_deref())
        .collect();
    if files.is_empty() {
        return BTreeMap::new();
    }
    let held: Vec<(String, Held)> = r
        .attr_names()
        .into_iter()
        .filter_map(|k| {
            let value = r.attr(&k)?;
            Some((k, Held::of(value, rel, &|_| true)))
        })
        .collect();
    let mut out = BTreeMap::new();
    for f in files {
        let attrs: Vec<String> = held
            .iter()
            .filter(|(_, h)| h.names(f))
            .map(|(k, _)| k.clone())
            .collect();
        if !attrs.is_empty() {
            out.insert(f.to_owned(), attrs);
        }
    }
    out
}

/// What a merged rule's `provides` gives the index.
#[derive(Debug, Default)]
pub struct Backing<'a> {
    /// The symbols the rule backs, in order, each import once.
    pub held: Vec<&'a Symbol>,
    /// The imports none of whose symbols the rule backs, in order, each
    /// once: the first symbol of each, and the attributes of the generated
    /// rule that list its file, all of which the merged rule lacks it in,
    /// each with why the merge left its value as it is and the value.
    pub lacking: Vec<(&'a Symbol, Vec<LackingAttr>)>,
}

/// What `r`, a merged rule of package `rel` whose kind `info` describes and
/// whose package has the regular files `files`, by path from the package,
/// less those a rule of the package is named like, backs of its `provides`:
/// a symbol of a file `r` lacks is left out, so another symbol of its import
/// naming a file `r` holds is what keeps the import, and an import with no
/// such symbol is lacking.
pub fn backing<'a>(r: &'a Rule, rel: &str, info: &KindInfo, files: &HashSet<&str>) -> Backing<'a> {
    let p = &r.private;
    let mut attrs: BTreeMap<&str, Option<Held>> = BTreeMap::new();
    let mut seen = HashSet::new();
    let mut out = Backing::default();
    let mut dropped = Vec::new();
    for s in &p.provides {
        let lacks = s.file.as_deref().and_then(|f| {
            p.file_attrs.get(f).filter(|names| {
                !names.iter().any(|k| {
                    attrs
                        .entry(k)
                        .or_insert_with(|| merged_value(r, k, rel, info, files))
                        .as_ref()
                        .is_none_or(|h| h.may_hold(f))
                })
            })
        });
        match lacks {
            Some(names) => dropped.push((s, names.as_slice())),
            None if seen.insert((&s.lang, &s.imp)) => out.held.push(s),
            None => {}
        }
    }
    for (s, names) in dropped {
        if seen.insert((&s.lang, &s.imp)) {
            let attrs = names
                .iter()
                .filter_map(|k| lacking_attr(r, k, info))
                .collect();
            out.lacking.push((s, attrs));
        }
    }
    out
}

/// What attribute `key` of merged rule `r` holds once the merges are done:
/// `None` when it ends up the generated value, which lists every file
/// [`file_attrs`] found in it, else its value as merged, in a package with
/// the regular files `files`.
fn merged_value<'a>(
    r: &'a Rule,
    key: &str,
    rel: &str,
    info: &KindInfo,
    files: &HashSet<&str>,
) -> Option<Held<'a>> {
    let value = r.attr(key)?;
    let resolved = info.resolve.iter().any(|a| a == key)
        && ownership(r, key, info)
            .is_some_and(|o| matches!(o.resolve, State::Owned | State::Partial));
    (!resolved).then(|| Held::of(value, rel, &|f| files.contains(f)))
}

/// Attribute `key` of merged rule `r`, which lacks a file in it: its value,
/// and why the merge that manages it (after resolution for an attribute of
/// the kind's `resolve`, else before) left the value as it is.
fn lacking_attr(r: &Rule, key: &str, info: &KindInfo) -> Option<LackingAttr> {
    let o = ownership(r, key, info)?;
    let state = if info.resolve.iter().any(|a| a == key) {
        o.resolve
    } else {
        o.generate
    };
    Some(LackingAttr {
        attr: key.to_owned(),
        kept_by: state.kept_by(),
        value: ExprValue::new(r.attr(key)?.clone()),
    })
}

/// The files of a package an attribute value may hold, as its syntax tells.
#[derive(Debug, Default)]
struct Held<'a> {
    /// The value may hold any file.
    any: bool,
    /// The files its strings name.
    files: HashSet<&'a str>,
    /// The patterns and excludes of its `glob()`s.
    globs: Vec<(Vec<&'a str>, Vec<&'a str>)>,
}

impl<'a> Held<'a> {
    /// What `e`, a value of an attribute of a rule of package `rel`, holds,
    /// an entry naming a target of the package a file when `is_file` says
    /// the name is one.
    fn of(e: &'a Expr, rel: &str, is_file: &dyn Fn(&str) -> bool) -> Self {
        let mut h = Held::default();
        h.add(e, rel, is_file);
        h
    }

    fn add(&mut self, e: &'a Expr, rel: &str, is_file: &dyn Fn(&str) -> bool) {
        match e {
            Expr::String(_) => match e.as_str().and_then(|s| package_file(rel, s)) {
                Some(f) if is_file(f) => {
                    self.files.insert(f);
                }
                _ => self.any = true,
            },
            Expr::List(l) => l.list.iter().for_each(|x| self.add(x, rel, is_file)),
            Expr::Paren(p) => self.add(&p.x, rel, is_file),
            Expr::Binary(b) if b.op == "+" && !is_string(&b.x) && !is_string(&b.y) => {
                self.add(&b.x, rel, is_file);
                self.add(&b.y, rel, is_file);
            }
            Expr::Call(c) if c.x.as_ident() == Some("select") => {
                for arg in &c.list {
                    match arg {
                        Expr::Dict(d) => {
                            for kv in &d.list {
                                match kv {
                                    Expr::KeyValue(kv) => self.add(&kv.value, rel, is_file),
                                    _ => self.any = true,
                                }
                            }
                        }
                        Expr::Assign(a) if a.lhs.as_ident() == Some("no_match_error") => {}
                        _ => self.any = true,
                    }
                }
            }
            Expr::Call(c) if c.x.as_ident() == Some("glob") => match glob_patterns(c) {
                Some(g) => self.globs.push(g),
                None => self.any = true,
            },
            _ => self.any = true,
        }
    }

    /// Whether the value certainly names `f`: a string of it, or a glob
    /// matching it.
    fn names(&self, f: &str) -> bool {
        self.files.contains(f)
            || self.globs.iter().any(|(include, exclude)| {
                include.iter().any(|p| glob::matches(p, f))
                    && !exclude.iter().any(|p| glob::matches(p, f))
            })
    }

    /// Whether the value may hold `f`.
    fn may_hold(&self, f: &str) -> bool {
        self.any || self.names(f)
    }
}

/// Whether `e`, through parentheses, is a string literal, which makes a `+`
/// of it a string concatenation.
fn is_string(e: &Expr) -> bool {
    match e {
        Expr::String(_) => true,
        Expr::Paren(p) => is_string(&p.x),
        _ => false,
    }
}

/// The patterns and excludes of a `glob()` call whose arguments are all
/// string lists (the first two positional, or `include` and `exclude`),
/// besides `allow_empty` and `exclude_directories`; `None` for another call,
/// or for a pattern holding `[`, `{` or `\`, which doublestar reads as a
/// class, alternatives or an escape where Bazel matches it literally.
fn glob_patterns(c: &CallExpr) -> Option<(Vec<&str>, Vec<&str>)> {
    fn strings(e: &Expr) -> Option<Vec<&str>> {
        let Expr::List(l) = e else { return None };
        l.list
            .iter()
            .map(|x| x.as_str().filter(|p| !p.contains(['[', '{', '\\'])))
            .collect()
    }
    let (mut include, mut exclude) = (None, None);
    for (i, arg) in c.list.iter().enumerate() {
        match arg {
            Expr::Assign(a) => match a.lhs.as_ident()? {
                "include" => include = Some(strings(&a.rhs)?),
                "exclude" => exclude = Some(strings(&a.rhs)?),
                "allow_empty" | "exclude_directories" => {}
                _ => return None,
            },
            _ if i == 0 => include = Some(strings(arg)?),
            _ if i == 1 => exclude = Some(strings(arg)?),
            _ => return None,
        }
    }
    Some((include?, exclude.unwrap_or_default()))
}

/// The name in package `rel` of the target that `s`, an entry of a rule's
/// attribute, names, read by its structure: a path (`@icons/logo.svg`, with
/// no `//`, is one), `:name`, or `//pkg:name` and `//pkg` with `pkg` the
/// package, in the main repository (no repository, or `@//` and `@@//`).
/// `None` for a label of another package or repository.
fn package_file<'s>(rel: &str, s: &'s str) -> Option<&'s str> {
    let rest = match s.strip_prefix('@') {
        None => s,
        Some(r) => match r.find("//") {
            None => return Some(s),
            Some(i) if r[..i].trim_start_matches('@').is_empty() => &r[i..],
            Some(_) => return None,
        },
    };
    if let Some(name) = rest.strip_prefix(':') {
        return Some(name);
    }
    let Some(label) = rest.strip_prefix("//") else {
        return Some(rest);
    };
    let (pkg, name) = match label.split_once(':') {
        Some((pkg, name)) => (pkg, name),
        None => (label, label.rsplit('/').next().unwrap_or(label)),
    };
    (pkg == rel).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::{MergeOptions, merge_rules};
    use crate::rule::File;
    use orion_axl::values::SelectMerge;
    use std::path::Path;

    fn sym(imp: &str, file: Option<&str>) -> Symbol {
        Symbol {
            lang: "x".into(),
            imp: imp.into(),
            file: file.map(str::to_owned),
        }
    }

    fn rules(src: &str) -> Vec<Rule> {
        File::from_data(Path::new("BUILD"), "", src.as_bytes().to_vec())
            .unwrap()
            .rules
    }

    fn info(mergeable: &[&str], resolve: &[&str]) -> KindInfo {
        KindInfo {
            mergeable: mergeable.iter().map(|s| s.to_string()).collect(),
            resolve: resolve.iter().map(|s| s.to_string()).collect(),
            ..KindInfo::default()
        }
    }

    /// The regular files of the package the tests' rules are in.
    fn package_files() -> HashSet<&'static str> {
        HashSet::from(["a.js", "a.ts", "b.json", "c.ts", "logo.svg", "other.ts"])
    }

    /// What `generated`, providing a symbol for each of `files` and the
    /// symbol `sym` of no file, backs once merged into the rule named `lib`
    /// of `existing`, the package's rules (or alone, when it is empty), as a
    /// rule of package `pkg`, with the regular files [`package_files`], of a
    /// kind `info` describes: the imports it holds, and each it lacks with
    /// the attributes it lacks the file in, each `attr:kept_by:value`.
    fn backs(
        pkg: &str,
        generated: &str,
        files: &[&str],
        existing: &str,
        info: &KindInfo,
    ) -> (Vec<String>, Vec<String>) {
        let mut g = rules(generated).remove(0);
        g.private.provides = files.iter().map(|f| sym(f, Some(f))).collect();
        g.private.provides.push(sym("sym", None));
        g.private.file_attrs = file_attrs(&g, pkg);
        let merged = if existing.is_empty() {
            g
        } else {
            let package = rules(existing);
            let mut dst = package.into_iter().find(|r| r.name() == "lib").unwrap();
            let mut log = Vec::new();
            merge_rules(
                &g,
                &mut dst,
                &info.mergeable,
                SelectMerge::Platforms,
                "BUILD",
                MergeOptions::default(),
                &mut log,
            );
            dst
        };
        let b = backing(&merged, pkg, info, &package_files());
        (
            b.held.iter().map(|s| s.imp.clone()).collect(),
            b.lacking
                .iter()
                .map(|(s, attrs)| {
                    let attrs: Vec<String> = attrs
                        .iter()
                        .map(|a| {
                            let kept_by = a.kept_by.map_or("none", |k| k.name());
                            format!("{}:{kept_by}:{}", a.attr, a.value.source())
                        })
                        .collect();
                    format!("{} {}", s.imp, attrs.join(","))
                })
                .collect(),
        )
    }

    /// The imports [`backs`] finds held.
    fn provided(
        pkg: &str,
        generated: &str,
        files: &[&str],
        existing: &str,
        info: &KindInfo,
    ) -> Vec<String> {
        backs(pkg, generated, files, existing, info).0
    }

    const GEN: &str = r#"x(name = "lib", srcs = ["a.ts", "b.json"])"#;

    #[test]
    fn a_generated_rule_provides_every_file() {
        let i = info(&["srcs"], &[]);
        assert_eq!(
            provided("p", GEN, &["a.ts", "b.json"], "", &i),
            ["a.ts", "b.json", "sym"]
        );
    }

    /// A rule marked `# keep` takes no `provides`; its language's `imports`
    /// hook indexes it.
    #[test]
    fn a_kept_list_provides_only_the_files_it_names() {
        let i = info(&["srcs"], &[]);
        for (existing, want) in [
            (
                r#"x(name = "lib", srcs = ["a.ts"])"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (r#"x(name = "lib", srcs = ["a.ts"])  # keep"#, &[][..]),
            (
                "x(\n    name = \"lib\",\n    # keep\n    srcs = [\"a.ts\"],\n)",
                &["a.ts", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = ["a.ts", "other.ts"],  # keep
)"#,
                &["a.ts", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = ["c.ts"] + (["b.json"]),  # keep
)"#,
                &["b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = [":a.ts", "//p:b.json"],  # keep
)"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = ["//q:a.ts", "@other//p:b.json"],  # keep
)"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = ["a.ts", "//q:c.ts"],  # keep
)"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = ["@//p:a.ts", "@@//p:b.json"],  # keep
)"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = ["a.ts", MORE],  # keep
)"#,
                &["a.ts", "b.json", "sym"][..],
            ),
        ] {
            assert_eq!(
                provided("p", GEN, &["a.ts", "b.json"], existing, &i),
                want,
                "{existing}"
            );
        }
    }

    /// An entry naming no regular file of the package, such as a
    /// `filegroup` or a target a macro creates under a name of its own, may
    /// hold any file, as may a string the value builds with `+`.
    #[test]
    fn an_entry_naming_no_file_or_a_built_string_may_hold_any_file() {
        let i = info(&["srcs"], &[]);
        for (existing, want) in [
            (
                r#"filegroup(name = "more", srcs = ["b.json"])
x(name = "lib", srcs = ["a.ts", ":more"],  # keep
)"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"filegroup(name = "more", srcs = ["b.json"])
x(name = "lib", srcs = ["a.ts", "//p:more"],  # keep
)"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"filegroup(name = "more", srcs = ["b.json"])
x(name = "lib", srcs = ["a.ts", "more"],  # keep
)"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = ["a.ts", ":more"],  # keep
)"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"json_group(name = "jsons")
x(name = "lib", srcs = ["a.ts", ":jsons_files"],  # keep
)"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = ["a.ts", "sub/b.json"],  # keep
)"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = ["a.ts", "c.ts"],  # keep
)"#,
                &["a.ts", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = ["a.ts", "b" + ".json"],  # keep
)"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = ["a.ts", ("b" + ".js") + "on"],  # keep
)"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = ["a.ts"] + ["c.ts"],  # keep
)"#,
                &["a.ts", "sym"][..],
            ),
        ] {
            assert_eq!(
                provided("p", GEN, &["a.ts", "b.json"], existing, &i),
                want,
                "{existing}"
            );
        }
    }

    /// An import the rule backs no symbol of is lacking, with the
    /// attributes of the generated rule that list its file, each with why
    /// the merge kept its value and the value; one another symbol keeps, or
    /// of a file listed nowhere, is not.
    #[test]
    fn an_import_of_only_files_the_rule_lacks_is_lacking() {
        let i = info(&["srcs", "assets"], &[]);
        let kept = r#"x(name = "lib", srcs = ["a.ts"],  # keep
)"#;
        assert_eq!(
            backs("p", GEN, &["a.ts", "b.json"], kept, &i),
            (
                vec!["a.ts".to_owned(), "sym".to_owned()],
                vec![r#"b.json srcs:attr:["a.ts"]"#.to_owned()]
            )
        );
        let glob = r#"x(name = "lib", srcs = glob(["*.ts"]))"#;
        assert_eq!(
            backs("p", GEN, &["a.ts", "b.json"], glob, &i).1,
            [r#"b.json srcs:value:glob(["*.ts"])"#]
        );
        let unmerged = r#"x(name = "lib", srcs = ["a.ts"])"#;
        assert_eq!(
            backs("p", GEN, &["a.ts", "b.json"], unmerged, &info(&[], &[])).1,
            [r#"b.json srcs:none:["a.ts"]"#]
        );
        let generated = r#"x(name = "lib", srcs = ["a.ts", "b.json"], assets = ["b.json"])"#;
        let both_kept = r#"x(name = "lib", srcs = ["a.ts"],  # keep
    assets = [],  # keep
)"#;
        assert_eq!(
            backs(
                "p",
                generated,
                &["a.ts", "b.json", "out/b.js"],
                both_kept,
                &i
            )
            .1,
            [r#"b.json assets:attr:[],srcs:attr:["a.ts"]"#]
        );
        let mut g = rules(r#"x(name = "lib", srcs = ["a.js", "a.ts"])"#).remove(0);
        g.private.provides = vec![
            sym("a", Some("a.ts")),
            sym("a", Some("a.js")),
            sym("b", Some("a.ts")),
            sym("b", Some("a.js")),
        ];
        g.private.file_attrs = file_attrs(&g, "p");
        let mut dst = rules(
            r#"x(name = "lib", srcs = ["a.js"],  # keep
)"#,
        )
        .remove(0);
        merge_rules(
            &g,
            &mut dst,
            &i.mergeable,
            SelectMerge::Platforms,
            "BUILD",
            MergeOptions::default(),
            &mut Vec::new(),
        );
        let b = backing(&dst, "p", &i, &package_files());
        assert!(b.lacking.is_empty(), "{:?}", b.lacking);
        let mut none = rules(
            r#"x(name = "lib", srcs = [],  # keep
)"#,
        )
        .remove(0);
        merge_rules(
            &g,
            &mut none,
            &i.mergeable,
            SelectMerge::Platforms,
            "BUILD",
            MergeOptions::default(),
            &mut Vec::new(),
        );
        let lacking: Vec<String> = backing(&none, "p", &i, &package_files())
            .lacking
            .iter()
            .map(|(s, _)| format!("{} {}", s.imp, s.file.as_deref().unwrap_or("")))
            .collect();
        assert_eq!(
            lacking,
            ["a a.ts", "b a.ts"],
            "each import once, its first file"
        );
    }

    #[test]
    fn a_value_the_merge_keeps_provides_what_it_may_hold() {
        let i = info(&["srcs"], &[]);
        for (existing, want) in [
            (
                r#"x(name = "lib", srcs = glob(["*.ts"]))"#,
                &["a.ts", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = glob(["*"], exclude = ["*.ts"]))"#,
                &["b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = glob(include = ["*.json"], allow_empty = True))"#,
                &["b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = glob(["{a,b}.*"]))"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = glob(PATTERNS))"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = ["a.ts"] + glob(["*.json"]))"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = SRCS,  # keep
)"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = select({"//c": ["a.ts"], "//conditions:default": []}))"#,
                &["a.ts", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = select(BRANCHES))"#,
                &["a.ts", "b.json", "sym"][..],
            ),
            (
                r#"x(name = "lib", srcs = files("a.ts"))"#,
                &["a.ts", "b.json", "sym"][..],
            ),
        ] {
            assert_eq!(
                provided("p", GEN, &["a.ts", "b.json"], existing, &i),
                want,
                "{existing}"
            );
        }
    }

    #[test]
    fn an_attribute_the_kind_does_not_merge_keeps_its_value() {
        let existing = r#"x(name = "lib", srcs = ["a.ts"])"#;
        let i = info(&[], &[]);
        assert_eq!(
            provided("p", GEN, &["a.ts", "b.json"], existing, &i),
            ["a.ts", "sym"]
        );
    }

    #[test]
    fn an_attribute_the_merge_after_resolution_owns_holds_the_generated_files() {
        let existing = r#"x(name = "lib", srcs = ["a.ts"])"#;
        let i = info(&[], &["srcs"]);
        assert_eq!(
            provided("p", GEN, &["a.ts", "b.json"], existing, &i),
            ["a.ts", "b.json", "sym"]
        );
        let kept = r#"x(name = "lib", srcs = ["a.ts"],  # keep
)"#;
        assert_eq!(
            provided("p", GEN, &["a.ts", "b.json"], kept, &i),
            ["a.ts", "sym"]
        );
    }

    #[test]
    fn a_value_the_merge_drops_comes_back_generated() {
        let existing =
            "x(\n    name = \"lib\",\n    srcs =\n        # keep\n        [\"a.ts\"],\n)";
        let i = info(&["srcs"], &[]);
        assert_eq!(
            provided("p", GEN, &["a.ts", "b.json"], existing, &i),
            ["a.ts", "b.json", "sym"]
        );
    }

    #[test]
    fn a_file_in_any_attribute_it_is_listed_in_is_held() {
        let generated = r#"x(name = "lib", srcs = ["a.ts"], assets = ["logo.svg", "a.ts"])"#;
        let existing = r#"x(name = "lib", srcs = [],  # keep
    assets = [],  # keep
)"#;
        let i = info(&["srcs", "assets"], &[]);
        assert_eq!(
            provided("p", generated, &["a.ts", "logo.svg"], existing, &i),
            ["sym"]
        );
        let assets_kept = r#"x(name = "lib", assets = ["a.ts"],  # keep
)"#;
        assert_eq!(
            provided("p", generated, &["a.ts", "logo.svg"], assets_kept, &i),
            ["a.ts", "sym"]
        );
    }

    #[test]
    fn a_file_the_generated_rule_lists_nowhere_is_provided() {
        let existing = r#"x(name = "lib", srcs = [],  # keep
)"#;
        let i = info(&["srcs"], &[]);
        assert_eq!(
            provided("p", GEN, &["a.ts", "out/a.js"], existing, &i),
            ["out/a.js", "sym"]
        );
    }

    #[test]
    fn an_import_of_two_files_stays_while_the_rule_holds_either() {
        let mut g = rules(r#"x(name = "lib", srcs = ["a.js", "a.ts"])"#).remove(0);
        g.private.provides = vec![sym("a", Some("a.ts")), sym("a", Some("a.js"))];
        g.private.file_attrs = file_attrs(&g, "p");
        let i = info(&["srcs"], &[]);
        let merged = |existing: &str| -> Vec<String> {
            let mut dst = rules(existing).remove(0);
            merge_rules(
                &g,
                &mut dst,
                &i.mergeable,
                SelectMerge::Platforms,
                "BUILD",
                MergeOptions::default(),
                &mut Vec::new(),
            );
            backing(&dst, "p", &i, &package_files())
                .held
                .into_iter()
                .map(|s| format!("{} {}", s.imp, s.file.as_deref().unwrap_or("")))
                .collect()
        };
        assert_eq!(
            merged(r#"x(name = "lib", srcs = ["a.ts"])"#),
            ["a a.ts"],
            "once"
        );
        let js_kept = r#"x(name = "lib", srcs = ["a.js"],  # keep
)"#;
        assert_eq!(merged(js_kept), ["a a.js"]);
        let none_kept = r#"x(name = "lib", srcs = [],  # keep
)"#;
        assert!(merged(none_kept).is_empty());
    }

    #[test]
    fn files_are_found_by_how_the_generated_rule_names_them() {
        let generated = r#"x(name = "lib", srcs = [":a.ts", "//p:b.json", "//q:c.ts"], data = glob(["*.txt"]))"#;
        let g = {
            let mut g = rules(generated).remove(0);
            g.private.provides = ["a.ts", "b.json", "c.ts", "d.txt"]
                .iter()
                .map(|f| sym(f, Some(f)))
                .collect();
            g
        };
        let got = file_attrs(&g, "p");
        let want: BTreeMap<String, Vec<String>> =
            [("a.ts", "srcs"), ("b.json", "srcs"), ("d.txt", "data")]
                .into_iter()
                .map(|(f, a)| (f.to_owned(), vec![a.to_owned()]))
                .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn package_files_are_read_by_structure() {
        for (s, want) in [
            ("a.ts", Some("a.ts")),
            ("sub/a.ts", Some("sub/a.ts")),
            ("@icons/logo.svg", Some("@icons/logo.svg")),
            (":a.ts", Some("a.ts")),
            ("//p:a.ts", Some("a.ts")),
            ("//p", Some("p")),
            ("//q/p", None),
            ("//q:a.ts", None),
            ("@//p:a.ts", Some("a.ts")),
            ("@@//p:a.ts", Some("a.ts")),
            ("@r//p:a.ts", None),
            ("@@r//p:a.ts", None),
        ] {
            assert_eq!(package_file("p", s), want, "{s}");
        }
        assert_eq!(package_file("", "//:a.ts"), Some("a.ts"));
    }
}
