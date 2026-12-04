//! Merging a generated rule's attributes into an existing rule: Gazelle's
//! `rule.MergeRules` and the value merges under it.
//!
//! For each mergeable attribute, values the generated rule has replace the
//! existing ones, except what `# keep` protects: a rule, an attribute or a
//! list entry marked `# keep` survives. A mergeable attribute only the
//! existing rule has loses its unkept values and goes when nothing is left.
//! Values merge when they have the shape Gazelle generates: a scalar, a list
//! of strings, `select()`s keyed by platform, or a list plus such selects.
//! Anything else cannot be merged: the existing value stays, and the run logs
//! the position. A kind whose resolved values merge as gazelle_cc's do
//! ([`SelectMerge::Any`]) merges a generated list plus one `select()` with
//! keys of any kind; an existing value of another shape then stays as it is,
//! and nothing is logged.
//!
//! The fixes languages run on existing files use the same shapes:
//! [`flatten_expr`] (Gazelle's `FlattenExpr`) makes such a value one sorted
//! list, and [`squash_rules`] (Gazelle's `SquashRules`) combines one rule
//! into another.

use std::collections::{BTreeMap, HashSet};

use starlark_cst::{
    BinaryExpr, CallExpr, Comments, DictExpr, Expr, KeyValueExpr, ListExpr, StringExpr,
};

use orion_axl::values::SelectMerge;

use crate::label::Label;
use crate::rule::{Rule, remove_keep, should_keep, string_value};

/// Options of a merge.
#[derive(Debug, Clone, Copy, Default)]
pub struct MergeOptions {
    /// Drop `# keep` comments that keep nothing, because the generated value
    /// equals the kept one.
    pub remove_noop_keep_comments: bool,
}

/// Merges `src` into `dst` for the attributes in `mergeable`, as Gazelle's
/// `MergeRules`. A value `src` has merges as `selects` says. Messages about
/// values that could not be merged go to `log`, prefixed with `filename`.
pub fn merge_rules(
    src: &Rule,
    dst: &mut Rule,
    mergeable: &[String],
    selects: SelectMerge,
    filename: &str,
    opts: MergeOptions,
    log: &mut Vec<String>,
) {
    if dst.should_keep() {
        return;
    }
    let is_mergeable = |k: &str| mergeable.iter().any(|m| m == k);

    for key in dst.attr_names() {
        if src.has_attr(&key) || !is_mergeable(&key) {
            continue;
        }
        let assign = dst
            .attr_assign_mut(&key)
            .expect("a listed key is an attribute");
        if should_keep(&assign.comments) {
            continue;
        }
        match merge_attr_values(None, assign, SelectMerge::Platforms, opts) {
            Err(()) => log.push(could_not_merge(filename, &assign.rhs)),
            Ok(None) => dst.del_attr(&key),
            Ok(Some(v)) => dst.set_attr(&key, v),
        }
    }

    for key in src.attr_names() {
        let src_assign = src.attr_assign(&key).expect("a listed key is an attribute");
        match dst.attr_assign_mut(&key) {
            None => dst.set_attr(&key, src_assign.rhs.clone()),
            Some(dst_assign) if is_mergeable(&key) => {
                match merge_attr_values(Some(&src_assign.clone()), dst_assign, selects, opts) {
                    Err(()) => log.push(could_not_merge(filename, &dst_assign.rhs)),
                    Ok(None) => dst.del_attr(&key),
                    Ok(Some(v)) => dst.set_attr(&key, v),
                }
            }
            Some(_) => {}
        }
    }
    dst.private = src.private.clone();
}

fn could_not_merge(filename: &str, e: &Expr) -> String {
    let (start, end) = e.span();
    format!(
        "{filename}:{}.{}-{}.{}: could not merge expression",
        start.line, start.line_rune, end.line, end.line_rune
    )
}

fn is_scalar(e: &Expr) -> bool {
    matches!(e, Expr::String(_) | Expr::Literal(_) | Expr::Ident(_))
}

fn are_scalars_and_equal(x: &Expr, y: &Expr) -> bool {
    match (x, y) {
        (Expr::Literal(x), Expr::Literal(y)) => x.token == y.token,
        (Expr::String(x), Expr::String(y)) => x.value == y.value,
        (Expr::Ident(x), Expr::Ident(y)) => x.name == y.name,
        _ => false,
    }
}

/// The merged value of an attribute: `Ok(None)` to delete it, `Err(())` when
/// the values cannot be merged. May drop no-op `# keep` comments from `dst`.
/// A generated value merges as `selects` says, as Gazelle hands it to a
/// `Merger` value.
fn merge_attr_values(
    src: Option<&starlark_cst::AssignExpr>,
    dst: &mut starlark_cst::AssignExpr,
    selects: SelectMerge,
    opts: MergeOptions,
) -> Result<Option<Expr>, ()> {
    let merged_scalar_dst = should_keep(&dst.comments).then(|| dst.rhs.clone());
    if should_keep(dst.rhs.comments()) {
        return Ok(merged_scalar_dst);
    }
    if src.is_none() && is_scalar(&dst.rhs) {
        return Ok(merged_scalar_dst);
    }
    if let Some(src) = src
        && is_scalar(&src.rhs)
    {
        if are_scalars_and_equal(&src.rhs, &dst.rhs) && opts.remove_noop_keep_comments {
            dst.comments = remove_keep(&dst.comments);
        } else if merged_scalar_dst.is_some() {
            return Ok(merged_scalar_dst);
        }
        return Ok(Some(src.rhs.clone()));
    }
    if should_keep(&dst.comments) {
        return Ok(merged_scalar_dst);
    }
    if let (Some(src), SelectMerge::Any) = (src, selects) {
        return Ok(merge_any_select(&src.rhs, &dst.rhs, opts));
    }
    let src_exprs = match src {
        Some(s) => extract_platform_strings(&s.rhs)?,
        None => PlatformStrings::default(),
    };
    let dst_exprs = extract_platform_strings(&dst.rhs)?;
    let merged = merge_platform_strings(&src_exprs, &dst_exprs, opts)?;
    Ok(make_platform_strings_expr(merged))
}

/// The parts of a value shaped like Gazelle's `PlatformStrings`: a list plus
/// selects keyed by OS, by architecture and by OS and architecture, each
/// optional, combined with `+` in any order.
#[derive(Debug, Clone, Default)]
struct PlatformStrings {
    generic: Option<ListExpr>,
    os: Option<DictExpr>,
    arch: Option<DictExpr>,
    platform: Option<DictExpr>,
}

/// GOOS/GOARCH pairs rules_go knows, which select keys are matched against.
const KNOWN_PLATFORMS: &[(&str, &str)] = &[
    ("aix", "ppc64"),
    ("android", "386"),
    ("android", "amd64"),
    ("android", "arm"),
    ("android", "arm64"),
    ("darwin", "386"),
    ("darwin", "amd64"),
    ("darwin", "arm"),
    ("darwin", "arm64"),
    ("dragonfly", "amd64"),
    ("freebsd", "386"),
    ("freebsd", "amd64"),
    ("freebsd", "arm"),
    ("freebsd", "arm64"),
    ("illumos", "amd64"),
    ("ios", "amd64"),
    ("ios", "arm64"),
    ("js", "wasm"),
    ("linux", "386"),
    ("linux", "amd64"),
    ("linux", "arm"),
    ("linux", "arm64"),
    ("linux", "mips"),
    ("linux", "mips64"),
    ("linux", "mips64le"),
    ("linux", "mipsle"),
    ("linux", "ppc64"),
    ("linux", "ppc64le"),
    ("linux", "riscv64"),
    ("linux", "s390x"),
    ("netbsd", "386"),
    ("netbsd", "amd64"),
    ("netbsd", "arm"),
    ("netbsd", "arm64"),
    ("openbsd", "386"),
    ("openbsd", "amd64"),
    ("openbsd", "arm"),
    ("openbsd", "arm64"),
    ("osx", "386"),
    ("osx", "amd64"),
    ("osx", "arm"),
    ("osx", "arm64"),
    ("qnx", "386"),
    ("qnx", "amd64"),
    ("qnx", "arm"),
    ("qnx", "arm64"),
    ("plan9", "386"),
    ("plan9", "amd64"),
    ("plan9", "arm"),
    ("solaris", "amd64"),
    ("windows", "386"),
    ("windows", "amd64"),
    ("windows", "arm"),
    ("windows", "arm64"),
];

fn known_os(s: &str) -> bool {
    KNOWN_PLATFORMS.iter().any(|(os, _)| *os == s)
}

fn known_arch(s: &str) -> bool {
    KNOWN_PLATFORMS.iter().any(|(_, arch)| *arch == s)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Which {
    Os,
    Arch,
    Platform,
}

fn extract_platform_strings(expr: &Expr) -> Result<PlatformStrings, ()> {
    let mut ps = PlatformStrings::default();
    let mut parts = Vec::new();
    let mut e = expr;
    loop {
        match e {
            Expr::Binary(b) => {
                parts.push(&b.y);
                e = &b.x;
            }
            _ => {
                parts.push(e);
                break;
            }
        }
    }
    for part in parts {
        match part {
            Expr::List(l) => {
                if ps.generic.is_some() {
                    return Err(());
                }
                ps.generic = Some((**l).clone());
            }
            Expr::Call(c) => {
                if c.x.as_ident() != Some("select") || c.list.len() != 1 {
                    return Err(());
                }
                let Expr::Dict(arg) = &c.list[0] else {
                    return Err(());
                };
                let mut which = None;
                for kv in &arg.list {
                    let Expr::KeyValue(kv) = kv else {
                        return Err(());
                    };
                    let Some(k) = string_value(&kv.key) else {
                        return Err(());
                    };
                    if k == "//conditions:default" {
                        continue;
                    }
                    let key = Label::parse(&k).map_err(|_| ())?;
                    which = Some(if known_os(&key.name) {
                        Which::Os
                    } else if known_arch(&key.name) {
                        Which::Arch
                    } else {
                        let parts: Vec<&str> = key.name.split('_').collect();
                        if parts.len() != 2 || !known_os(parts[0]) || !known_arch(parts[1]) {
                            return Err(());
                        }
                        Which::Platform
                    });
                    break;
                }
                let slot = match which.unwrap_or(Which::Platform) {
                    Which::Os => &mut ps.os,
                    Which::Arch => &mut ps.arch,
                    Which::Platform => &mut ps.platform,
                };
                if slot.is_some() {
                    return Err(());
                }
                *slot = Some((**arg).clone());
            }
            _ => {}
        }
    }
    Ok(ps)
}

fn merge_platform_strings(
    src: &PlatformStrings,
    dst: &PlatformStrings,
    opts: MergeOptions,
) -> Result<PlatformStrings, ()> {
    Ok(PlatformStrings {
        generic: merge_list(src.generic.as_ref(), dst.generic.as_ref(), opts),
        os: merge_dict(src.os.as_ref(), dst.os.as_ref(), opts)?,
        arch: merge_dict(src.arch.as_ref(), dst.arch.as_ref(), opts)?,
        platform: merge_dict(src.platform.as_ref(), dst.platform.as_ref(), opts)?,
    })
}

/// A list and one `select()` with keys of any kind, gazelle_cc's
/// `ccPlatformStringsExprs`.
#[derive(Debug, Clone, Default)]
struct AnySelect {
    generic: Option<ListExpr>,
    select: Option<DictExpr>,
}

/// `e` as a list plus one `select()`, combined with `+` in any order, each
/// optional: gazelle_cc's `parseCcPlatformStringsExprs`. `None` for any
/// other shape.
fn any_select(e: &Expr) -> Option<AnySelect> {
    fn add(e: &Expr, out: &mut AnySelect) -> Option<()> {
        match e {
            Expr::List(l) if out.generic.is_none() => out.generic = Some((**l).clone()),
            Expr::Call(c)
                if out.select.is_none()
                    && c.x.as_ident() == Some("select")
                    && c.list.len() == 1 =>
            {
                let Expr::Dict(d) = &c.list[0] else {
                    return None;
                };
                out.select = Some((**d).clone());
            }
            Expr::Binary(b) if b.op == "+" => {
                add(&b.x, out)?;
                add(&b.y, out)?;
            }
            _ => return None,
        }
        Some(())
    }
    let mut out = AnySelect::default();
    add(e, &mut out)?;
    Some(out)
}

/// gazelle_cc's `ccPlatformStringsExprs.Merge`: the generated list and
/// select merged with the existing ones by [`merge_list`] and [`merge_dict`];
/// the existing value as it is when it has another shape or its select
/// cannot merge, and `None` when nothing is left.
fn merge_any_select(src: &Expr, dst: &Expr, opts: MergeOptions) -> Option<Expr> {
    let Some(s) = any_select(src) else {
        return Some(dst.clone());
    };
    let Some(d) = any_select(dst) else {
        return Some(dst.clone());
    };
    let Ok(select) = merge_dict(s.select.as_ref(), d.select.as_ref(), opts) else {
        return Some(dst.clone());
    };
    make_platform_strings_expr(PlatformStrings {
        generic: merge_list(s.generic.as_ref(), d.generic.as_ref(), opts),
        platform: select,
        ..PlatformStrings::default()
    })
}

/// Merges two lists of strings, as Gazelle's `MergeList`: strings in `src`
/// stay (with `dst`'s comments when `dst` has them too), strings only in
/// `dst` go unless kept. `None` when nothing is left.
pub fn merge_list(
    src: Option<&ListExpr>,
    dst: Option<&ListExpr>,
    opts: MergeOptions,
) -> Option<ListExpr> {
    let Some(dst) = dst else {
        return src.cloned();
    };
    let empty = ListExpr::default();
    let src = src.unwrap_or(&empty);
    let src_set: std::collections::BTreeSet<String> = src
        .list
        .iter()
        .filter_map(string_value)
        .filter(|s| !s.is_empty())
        .collect();
    let mut merged = Vec::new();
    let mut kept = std::collections::BTreeSet::new();
    let mut keep_comment = false;
    for v in &dst.list {
        let s = string_value(v).unwrap_or_default();
        let keep = should_keep(v.comments());
        let in_src = !s.is_empty() && src_set.contains(&s);
        if keep || in_src {
            let mut v = v.clone();
            if in_src && opts.remove_noop_keep_comments {
                *v.comments_mut() = remove_keep(v.comments());
            } else {
                keep_comment = keep_comment || keep;
            }
            merged.push(v);
            if !s.is_empty() {
                kept.insert(s);
            }
        }
    }
    for v in &src.list {
        let s = string_value(v).unwrap_or_default();
        if kept.contains(&s) {
            continue;
        }
        merged.push(v.clone());
    }
    if merged.is_empty() {
        return None;
    }
    Some(ListExpr {
        list: merged,
        force_multi_line: src.force_multi_line || dst.force_multi_line || keep_comment,
        ..ListExpr::default()
    })
}

/// Merges two dicts from strings to lists of strings, as Gazelle's
/// `MergeDict`: cases merge with [`merge_list`], sorted, the default case
/// last and kept even when empty.
fn merge_dict(
    src: Option<&DictExpr>,
    dst: Option<&DictExpr>,
    opts: MergeOptions,
) -> Result<Option<DictExpr>, ()> {
    let Some(dst) = dst else {
        return Ok(src.cloned());
    };
    let empty = DictExpr::default();
    let src = src.unwrap_or(&empty);

    struct Entry {
        key: String,
        dst: Option<ListExpr>,
        src: Option<ListExpr>,
        merged: Option<ListExpr>,
    }
    let mut entries: Vec<Entry> = Vec::new();
    for kv in &dst.list {
        let (k, v) = dict_entry(kv)?;
        if entries.iter().any(|e| e.key == k) {
            return Err(());
        }
        entries.push(Entry {
            key: k,
            dst: Some(v),
            src: None,
            merged: None,
        });
    }
    for kv in &src.list {
        let (k, v) = dict_entry(kv)?;
        match entries.iter_mut().find(|e| e.key == k) {
            Some(e) => e.src = Some(v),
            None => entries.push(Entry {
                key: k,
                dst: None,
                src: Some(v),
                merged: None,
            }),
        }
    }
    let mut keys = Vec::new();
    let mut have_default = false;
    for e in &mut entries {
        e.merged = merge_list(e.src.as_ref(), e.dst.as_ref(), opts);
        if e.key == "//conditions:default" {
            have_default = true;
            if e.merged.is_none() {
                e.merged = Some(ListExpr::default());
            }
        } else if e.merged.is_some() {
            keys.push(e.key.clone());
        } else if e.src.as_ref().is_some_and(|s| s.list.is_empty()) {
            e.merged = Some(ListExpr::default());
            keys.push(e.key.clone());
        }
    }
    let default_empty = entries
        .iter()
        .find(|e| e.key == "//conditions:default")
        .and_then(|e| e.merged.as_ref())
        .is_none_or(|l| l.list.is_empty());
    if keys.is_empty() && (!have_default || default_empty) {
        return Ok(None);
    }
    keys.sort();
    if have_default {
        keys.push("//conditions:default".to_owned());
    }
    let list = keys
        .iter()
        .map(|k| {
            let e = entries.iter_mut().find(|e| &e.key == k).unwrap();
            Expr::KeyValue(Box::new(KeyValueExpr {
                comments: Comments::default(),
                key: Expr::string(k.as_str()),
                colon: Default::default(),
                value: Expr::List(Box::new(e.merged.take().unwrap_or_default())),
            }))
        })
        .collect();
    Ok(Some(DictExpr {
        list,
        force_multi_line: true,
        ..DictExpr::default()
    }))
}

fn dict_entry(e: &Expr) -> Result<(String, ListExpr), ()> {
    let Expr::KeyValue(kv) = e else {
        return Err(());
    };
    let k = string_value(&kv.key).ok_or(())?;
    let Expr::List(v) = &kv.value else {
        return Err(());
    };
    Ok((k, (**v).clone()))
}

fn select(dict: DictExpr) -> Expr {
    Expr::Call(Box::new(CallExpr {
        comments: Comments::default(),
        x: Expr::ident("select"),
        list_start: Default::default(),
        list: vec![Expr::Dict(Box::new(dict))],
        end: Default::default(),
        force_compact: false,
        force_multi_line: false,
    }))
}

fn make_platform_strings_expr(ps: PlatformStrings) -> Option<Expr> {
    let mut parts = Vec::new();
    if let Some(g) = ps.generic {
        parts.push(Expr::List(Box::new(g)));
    }
    for d in [ps.os, ps.arch, ps.platform].into_iter().flatten() {
        parts.push(select(d));
    }
    if parts.len() <= 1 {
        return parts.pop();
    }
    let force = |e: &mut Expr| match e {
        Expr::List(l) => l.force_multi_line = true,
        Expr::Call(c) => {
            if let Some(Expr::Dict(d)) = c.list.first_mut() {
                d.force_multi_line = true;
            }
        }
        _ => {}
    };
    let mut parts = parts.into_iter();
    let mut expr = parts.next().unwrap();
    force(&mut expr);
    for mut part in parts {
        force(&mut part);
        expr = Expr::Binary(Box::new(BinaryExpr {
            comments: Comments::default(),
            x: expr,
            op_start: Default::default(),
            op: "+".to_owned(),
            line_break: false,
            y: part,
        }));
    }
    Some(expr)
}

/// Gazelle's `listSquasher`: distinct strings, sorted, each carrying the
/// comments of every copy added, a comment text once per string.
#[derive(Default)]
struct ListSquasher {
    unique: BTreeMap<Vec<u8>, StringExpr>,
    seen: HashSet<(Vec<u8>, String)>,
}

impl ListSquasher {
    fn add(&mut self, s: &StringExpr) {
        let copy = self.unique.entry(s.value.clone()).or_insert_with(|| {
            let mut c = s.clone();
            c.comments = Comments::new(Vec::new(), Vec::new(), s.comments.after.clone());
            c
        });
        for c in &s.comments.before {
            if self.seen.insert((s.value.clone(), c.token.clone())) {
                copy.comments.before.push(c.clone());
            }
        }
        for c in &s.comments.suffix {
            if self.seen.insert((s.value.clone(), c.token.clone())) {
                copy.comments.suffix.push(c.clone());
            }
        }
    }

    /// Adds every element of `l`; false when one is not a string.
    fn add_list(&mut self, l: &ListExpr) -> bool {
        for e in &l.list {
            let Expr::String(s) = e else { return false };
            self.add(s);
        }
        true
    }

    fn list(self) -> ListExpr {
        ListExpr {
            list: self
                .unique
                .into_values()
                .map(|s| Expr::String(Box::new(s)))
                .collect(),
            ..ListExpr::default()
        }
    }
}

/// Gazelle's `FlattenExpr`: a value shaped like `PlatformStrings` (a list plus
/// platform `select()`s) as one sorted list of its distinct strings, the
/// comments of every copy kept; None when `e` has another shape or holds
/// something other than strings. A part of `e` that is neither a list nor a
/// call, such as a name, contributes nothing, as in Gazelle.
pub fn flatten_expr(e: &Expr) -> Option<ListExpr> {
    let ps = extract_platform_strings(e).ok()?;
    let mut ls = ListSquasher::default();
    if let Some(g) = &ps.generic
        && !ls.add_list(g)
    {
        return None;
    }
    for d in [&ps.os, &ps.arch, &ps.platform].into_iter().flatten() {
        for kv in &d.list {
            let Expr::KeyValue(kv) = kv else { return None };
            let Expr::List(l) = &kv.value else {
                return None;
            };
            if !ls.add_list(l) {
                return None;
            }
        }
    }
    Some(ls.list())
}

/// Gazelle's `SquashRules`: merges `src` into `dst`. An attribute `dst` lacks
/// is copied; one both have combines unless `dst`'s assignment is marked
/// `# keep`: `dst`'s value wins when it is a scalar or marked `# keep`, and
/// otherwise lists and platform `select()`s of strings combine into sorted
/// lists of distinct strings. `src`'s comments join `dst`'s. Nothing changes
/// when `dst` is marked `# keep`. When a value cannot be squashed, nothing
/// changes either (Gazelle may already have changed attributes before the
/// one that fails, in map order), and the error names its position in
/// `filename`.
pub fn squash_rules(src: &Rule, dst: &mut Rule, filename: &str) -> Result<(), String> {
    if dst.should_keep() {
        return Ok(());
    }
    let mut updates = Vec::new();
    for key in src.attr_names() {
        let src_value = src.attr(&key).expect("a listed key is an attribute");
        match dst.attr_assign(&key) {
            None => updates.push((key, Some(src_value.clone()))),
            Some(a) if !should_keep(&a.comments) => {
                let squashed = squash_exprs(src_value, &a.rhs).map_err(|()| {
                    let (start, end) = a.rhs.span();
                    format!(
                        "{filename}:{}.{}-{}.{}: could not squash expression",
                        start.line, start.line_rune, end.line, end.line_rune
                    )
                })?;
                updates.push((key, squashed));
            }
            Some(_) => {}
        }
    }
    for (key, value) in updates {
        if let Some(v) = value {
            dst.set_attr(&key, v);
        }
    }
    dst.append_comments(src);
    Ok(())
}

/// Gazelle's `squashExprs`; `Ok(None)` when neither value has a part to keep.
fn squash_exprs(src: &Expr, dst: &Expr) -> Result<Option<Expr>, ()> {
    if should_keep(dst.comments()) || is_scalar(dst) {
        return Ok(Some(dst.clone()));
    }
    let x = extract_platform_strings(src)?;
    let y = extract_platform_strings(dst)?;
    let squashed = PlatformStrings {
        generic: squash_list(x.generic.as_ref(), y.generic.as_ref())?,
        os: squash_dict(x.os.as_ref(), y.os.as_ref())?,
        arch: squash_dict(x.arch.as_ref(), y.arch.as_ref())?,
        platform: squash_dict(x.platform.as_ref(), y.platform.as_ref())?,
    };
    Ok(make_platform_strings_expr(squashed))
}

/// Gazelle's `squashList`: the distinct strings of both lists, sorted, with
/// both lists' own comments.
fn squash_list(x: Option<&ListExpr>, y: Option<&ListExpr>) -> Result<Option<ListExpr>, ()> {
    let (x, y) = match (x, y) {
        (None, y) => return Ok(y.cloned()),
        (x, None) => return Ok(x.cloned()),
        (Some(x), Some(y)) => (x, y),
    };
    let mut ls = ListSquasher::default();
    if !ls.add_list(x) || !ls.add_list(y) {
        return Err(());
    }
    let mut squashed = ls.list();
    squashed.comments = joined_comments(&x.comments, &y.comments);
    Ok(Some(squashed))
}

/// Gazelle's `squashDict`: the cases of both dicts, those with the same key
/// squashed, sorted with the default case last; `x`'s layout, both dicts'
/// comments.
fn squash_dict(x: Option<&DictExpr>, y: Option<&DictExpr>) -> Result<Option<DictExpr>, ()> {
    let (x, y) = match (x, y) {
        (None, y) => return Ok(y.cloned()),
        (x, None) => return Ok(x.cloned()),
        (Some(x), Some(y)) => (x, y),
    };
    let mut cases: BTreeMap<String, KeyValueExpr> = BTreeMap::new();
    for e in x.list.iter().chain(&y.list) {
        let Expr::KeyValue(kv) = e else {
            return Err(());
        };
        let key = match &kv.key {
            Expr::String(k) => String::from_utf8_lossy(&k.value).into_owned(),
            _ => return Err(()),
        };
        let Expr::List(value) = &kv.value else {
            return Err(());
        };
        match cases.get_mut(&key) {
            Some(c) => {
                let Expr::List(existing) = &c.value else {
                    return Err(());
                };
                let squashed = squash_list(Some(value), Some(existing))?.unwrap_or_default();
                c.value = Expr::List(Box::new(squashed));
            }
            None => {
                cases.insert(key, (**kv).clone());
            }
        }
    }
    let default = cases.remove("//conditions:default");
    let mut squashed = x.clone();
    squashed.comments = joined_comments(&x.comments, &y.comments);
    squashed.list = cases
        .into_values()
        .chain(default)
        .map(|kv| Expr::KeyValue(Box::new(kv)))
        .collect();
    Ok(Some(squashed))
}

/// `x`'s comments followed by `y`'s, list by list.
fn joined_comments(x: &Comments, y: &Comments) -> Comments {
    let join = |a: &[starlark_cst::Comment], b: &[starlark_cst::Comment]| {
        a.iter().chain(b).cloned().collect::<Vec<_>>()
    };
    Comments::new(
        join(&x.before, &y.before),
        join(&x.suffix, &y.suffix),
        join(&x.after, &y.after),
    )
}

/// `e` with `f` applied to each string inside it, as Gazelle's
/// `MapExprStrings`: a string `f` maps to empty goes, and so do lists, dicts
/// and selects left empty.
pub fn map_expr_strings(e: &Expr, f: &dyn Fn(&str) -> String) -> Option<Expr> {
    match e {
        Expr::String(s) => {
            let mapped = f(&String::from_utf8_lossy(&s.value));
            if mapped.is_empty() {
                return None;
            }
            let mut out = (**s).clone();
            out.value = mapped.into_bytes();
            out.token.clear();
            Some(Expr::String(Box::new(out)))
        }
        Expr::List(l) => {
            let list: Vec<Expr> = l
                .list
                .iter()
                .filter_map(|e| map_expr_strings(e, f))
                .collect();
            if list.is_empty() && !l.list.is_empty() {
                return None;
            }
            let mut out = (**l).clone();
            out.list = list;
            Some(Expr::List(Box::new(out)))
        }
        Expr::Dict(d) => {
            let mut cases = Vec::new();
            let mut is_empty = true;
            for kv in &d.list {
                let Expr::KeyValue(kv) = kv else { continue };
                if let Some(value) = map_expr_strings(&kv.value, f) {
                    if string_value(&kv.key).as_deref() != Some("//conditions:default") {
                        is_empty = false;
                    }
                    cases.push(Expr::KeyValue(Box::new(KeyValueExpr {
                        comments: Comments::default(),
                        key: kv.key.clone(),
                        colon: Default::default(),
                        value,
                    })));
                }
            }
            if is_empty {
                return None;
            }
            let mut out = (**d).clone();
            out.list = cases;
            Some(Expr::Dict(Box::new(out)))
        }
        Expr::Call(c) if c.x.as_ident() == Some("select") && c.list.len() == 1 => {
            let arg = map_expr_strings(&c.list[0], f)?;
            let mut out = (**c).clone();
            out.list[0] = arg;
            Some(Expr::Call(Box::new(out)))
        }
        Expr::Binary(b) => {
            let x = map_expr_strings(&b.x, f);
            let y = map_expr_strings(&b.y, f);
            match (x, y) {
                (None, y) => y,
                (x, None) => x,
                (Some(x), Some(y)) => {
                    let mut out = (**b).clone();
                    out.x = x;
                    out.y = y;
                    Some(Expr::Binary(Box::new(out)))
                }
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rule::File;
    use std::path::Path;

    fn rules(src: &str) -> Vec<Rule> {
        File::from_data(Path::new("BUILD"), "", src.as_bytes().to_vec())
            .unwrap()
            .rules
    }

    fn merged(gen_src: &str, old_src: &str, mergeable: &[&str], opts: MergeOptions) -> String {
        merged_with(gen_src, old_src, mergeable, SelectMerge::Platforms, opts).0
    }

    /// The merged file and what the merge logged.
    fn merged_with(
        gen_src: &str,
        old_src: &str,
        mergeable: &[&str],
        selects: SelectMerge,
        opts: MergeOptions,
    ) -> (String, Vec<String>) {
        let src = rules(gen_src).remove(0);
        let mut f = File::from_data(Path::new("BUILD"), "", old_src.as_bytes().to_vec()).unwrap();
        let mergeable: Vec<String> = mergeable.iter().map(|s| s.to_string()).collect();
        let mut log = Vec::new();
        merge_rules(
            &src,
            &mut f.rules[0],
            &mergeable,
            selects,
            "BUILD",
            opts,
            &mut log,
        );
        (String::from_utf8(f.format()).unwrap(), log)
    }

    #[test]
    fn any_selects_merge_on_constraints_of_every_kind() {
        let old = "x(\n    name = \"n\",\n    deps = [\"//:old\"] + select({\n        \"//p:linux_x86\": [\n            \"//:l\",\n            \"//:k\",  # keep\n        ],\n        \"//conditions:default\": [],\n    }),\n)\n";
        let generated = "x(name = \"n\", deps = [\"//:new\"] + select({\"//p:linux_x86\": [\"//:l2\"], \"@platforms//os:windows\": [\"//:w\"], \"//conditions:default\": []}))";
        let (got, log) = merged_with(
            generated,
            old,
            &["deps"],
            SelectMerge::Any,
            MergeOptions::default(),
        );
        assert!(log.is_empty(), "{log:?}");
        assert_eq!(
            got,
            "x(\n    name = \"n\",\n    deps = [\n        \"//:new\",\n    ] + select({\n        \"//p:linux_x86\": [\n            \"//:k\",  # keep\n            \"//:l2\",\n        ],\n        \"@platforms//os:windows\": [\"//:w\"],\n        \"//conditions:default\": [],\n    }),\n)\n"
        );
        let (_, log) = merged_with(
            generated,
            old,
            &["deps"],
            SelectMerge::Platforms,
            MergeOptions::default(),
        );
        assert_eq!(log.len(), 1, "{log:?}");
        let (got, log) = merged_with(
            generated,
            "x(name = \"n\", deps = DEPS)\n",
            &["deps"],
            SelectMerge::Any,
            MergeOptions::default(),
        );
        assert!(log.is_empty() && got.contains("deps = DEPS"), "{got}");
    }

    fn file(src: &str) -> File {
        File::from_data(Path::new("BUILD"), "", src.as_bytes().to_vec()).unwrap()
    }

    #[test]
    fn flatten_makes_one_sorted_list_with_every_comment() {
        let mut f = file(
            "x(\n    name = \"n\",\n    srcs = [\"z\"] + select({\n        \"@io_bazel_rules_go//go/platform:linux\": [\n            # a\n            \"b\",  # c\n            \"a\",\n        ],\n        \"@io_bazel_rules_go//go/platform:darwin\": [\n            # a\n            \"b\",\n        ],\n        \"//conditions:default\": [],\n    }),\n)\n",
        );
        let flat = flatten_expr(f.rules[0].attr("srcs").unwrap()).unwrap();
        f.rules[0].set_attr("srcs", Expr::List(Box::new(flat)));
        assert_eq!(
            String::from_utf8(f.format()).unwrap(),
            "x(\n    name = \"n\",\n    srcs = [\n        \"a\",\n        # a\n        \"b\",  # c\n        \"z\",\n    ],\n)\n"
        );
        let f = file("x(name = \"n\", srcs = glob([\"*.go\"]), deps = [1])\n");
        assert!(flatten_expr(f.rules[0].attr("srcs").unwrap()).is_none());
        assert!(flatten_expr(f.rules[0].attr("deps").unwrap()).is_none());
    }

    #[test]
    fn squash_combines_lists_keeps_scalars_and_changes_nothing_on_failure() {
        let mut f = file(
            "x(\n    name = \"t\",\n    srcs = [\"b\"],\n    embed = [\":lib\"],\n)\n\n# x\nx(\n    name = \"xt\",\n    srcs = [\"a\", \"b\"],\n    size = \"small\",\n)\n",
        );
        let src = f.rules[1].clone();
        squash_rules(&src, &mut f.rules[0], "BUILD").unwrap();
        f.rules[1].delete();
        f.sync();
        assert_eq!(
            String::from_utf8(f.format()).unwrap(),
            "# x\nx(\n    name = \"t\",\n    size = \"small\",\n    srcs = [\n        \"a\",\n        \"b\",\n    ],\n    embed = [\":lib\"],\n)\n"
        );
        let mut f = file(
            "x(name = \"t\", srcs = glob([\"*\"]))\n\nx(name = \"xt\", srcs = [\"a\"], data = [\"d\"])\n",
        );
        let src = f.rules[1].clone();
        let err = squash_rules(&src, &mut f.rules[0], "BUILD").unwrap_err();
        assert!(err.ends_with("could not squash expression"), "{err}");
        assert!(!f.rules[0].has_attr("data"));
    }

    #[test]
    fn mergeable_lists_keep_kept_entries_and_comments() {
        let got = merged(
            "x(name = \"n\", srcs = [\"a\", \"c\"])",
            "x(\n    name = \"n\",\n    srcs = [\n        \"a\",  # why\n        \"b\",  # keep\n        \"d\",\n    ],\n)\n",
            &["srcs"],
            MergeOptions::default(),
        );
        assert_eq!(
            got,
            "x(\n    name = \"n\",\n    srcs = [\n        \"a\",  # why\n        \"b\",  # keep\n        \"c\",\n    ],\n)\n"
        );
    }

    #[test]
    fn an_unmergeable_attribute_of_the_existing_rule_stays() {
        let got = merged(
            "x(name = \"n\", srcs = [\"a\"], visibility = [\"//v\"])",
            "x(name = \"n\", visibility = [\"//w\"], data = [\"d\"])\n",
            &["srcs", "data"],
            MergeOptions::default(),
        );
        assert_eq!(
            got,
            "x(\n    name = \"n\",\n    srcs = [\"a\"],\n    visibility = [\"//w\"],\n)\n"
        );
    }

    #[test]
    fn a_kept_scalar_survives_and_a_noop_keep_can_be_dropped() {
        let old = "x(\n    name = \"n\",\n    importpath = \"a\",  # keep\n)\n";
        assert_eq!(
            merged(
                "x(name = \"n\", importpath = \"b\")",
                old,
                &["importpath"],
                MergeOptions::default()
            ),
            old
        );
        assert_eq!(
            merged(
                "x(name = \"n\", importpath = \"a\")",
                old,
                &["importpath"],
                MergeOptions {
                    remove_noop_keep_comments: true
                }
            ),
            "x(\n    name = \"n\",\n    importpath = \"a\",\n)\n"
        );
    }

    #[test]
    fn selects_merge_by_case_with_the_default_last() {
        let got = merged(
            "x(name = \"n\", srcs = [\"a\"] + select({\"@io_bazel_rules_go//go/platform:linux\": [\"l\"], \"//conditions:default\": []}))",
            "x(name = \"n\", srcs = [\"a\", \"z\"] + select({\"@io_bazel_rules_go//go/platform:darwin\": [\"d\"], \"//conditions:default\": [\"k\"]}))\n",
            &["srcs"],
            MergeOptions::default(),
        );
        assert_eq!(
            got,
            "x(\n    name = \"n\",\n    srcs = [\n        \"a\",\n    ] + select({\n        \"@io_bazel_rules_go//go/platform:linux\": [\"l\"],\n        \"//conditions:default\": [],\n    }),\n)\n"
        );
    }

    #[test]
    fn substitution_maps_strings_and_drops_empties() {
        let e = Expr::string_list([":a", ":b"]);
        let out = map_expr_strings(&e, &|s| {
            if s == ":a" {
                ":c".into()
            } else {
                String::new()
            }
        })
        .unwrap();
        let Expr::List(l) = out else { unreachable!() };
        assert_eq!(l.list.len(), 1);
        assert_eq!(string_value(&l.list[0]).unwrap(), ":c");
    }
}
