//! The rewrite pass of buildtools' `build.Format` (`build/rewrite.go`): label
//! canonicalization, argument and list sorting, `load` placement and sorting,
//! docstring indentation and number literal spelling.
//!
//! Each rewrite is a [`Rewrite`]; a [`Profile`] lists the ones that run, in
//! order, each with the file types it runs on, and supplies the rule tables
//! they read. Sorting uses ports of Go's sort algorithms ([`crate::gosort`])
//! wherever ties or inconsistent comparisons could make the order depend on the
//! algorithm. The walks follow the profile's features: with
//! `walk_type_annotations` the rewrites also reach type annotations (see
//! `starlark_cst::walk_with`), and with
//! [`Feature::BzlVisibilitySort`](crate::profile::Feature::BzlVisibilitySort)
//! `listsort` sorts the string lists of `visibility()` calls in `.bzl` files.

use std::collections::{HashMap, HashSet};

use starlark_cst::quote::unquote;
use starlark_cst::*;

use crate::FileType;
use crate::gosort::{self, Data};
use crate::labels::{RawLabel, path_base};
use crate::profile::{Feature as RewriteFeature, Profile};

/// One rewrite of the pass, named as buildtools names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Rewrite {
    RemoveParens,
    CallSort,
    Label,
    ListSort,
    MultiPlus,
    LoadTop,
    SameOriginLoad,
    SortLoadStatements,
    LoadSort,
    UseRepoPositionalsSort,
    FormatDocstrings,
    ReorderArguments,
    EditOctal,
    EditFloat,
    CollapseEmpty,
}

type RewriteFn = fn(&mut File, FileType, &Profile);

impl Rewrite {
    pub const ALL: [Rewrite; 15] = [
        Rewrite::RemoveParens,
        Rewrite::CallSort,
        Rewrite::Label,
        Rewrite::ListSort,
        Rewrite::MultiPlus,
        Rewrite::LoadTop,
        Rewrite::SameOriginLoad,
        Rewrite::SortLoadStatements,
        Rewrite::LoadSort,
        Rewrite::UseRepoPositionalsSort,
        Rewrite::FormatDocstrings,
        Rewrite::ReorderArguments,
        Rewrite::EditOctal,
        Rewrite::EditFloat,
        Rewrite::CollapseEmpty,
    ];

    /// The rewrite's name in buildtools' `rewrites` table and in profiles.
    pub fn name(self) -> &'static str {
        match self {
            Rewrite::RemoveParens => "removeParens",
            Rewrite::CallSort => "callsort",
            Rewrite::Label => "label",
            Rewrite::ListSort => "listsort",
            Rewrite::MultiPlus => "multiplus",
            Rewrite::LoadTop => "loadTop",
            Rewrite::SameOriginLoad => "sameOriginLoad",
            Rewrite::SortLoadStatements => "sortLoadStatements",
            Rewrite::LoadSort => "loadsort",
            Rewrite::UseRepoPositionalsSort => "useRepoPositionalsSort",
            Rewrite::FormatDocstrings => "formatdocstrings",
            Rewrite::ReorderArguments => "reorderarguments",
            Rewrite::EditOctal => "editoctal",
            Rewrite::EditFloat => "editfloat",
            Rewrite::CollapseEmpty => "collapseEmpty",
        }
    }

    pub fn from_name(name: &str) -> Option<Rewrite> {
        Rewrite::ALL.into_iter().find(|r| r.name() == name)
    }

    fn function(self) -> RewriteFn {
        match self {
            Rewrite::RemoveParens => remove_parens,
            Rewrite::CallSort => sort_call_args,
            Rewrite::Label => fix_labels,
            Rewrite::ListSort => sort_string_lists,
            Rewrite::MultiPlus => fix_multiline_plus,
            Rewrite::LoadTop => move_load_on_top,
            Rewrite::SameOriginLoad => compress_same_origin_loads,
            Rewrite::SortLoadStatements => sort_load_statements,
            Rewrite::LoadSort => sort_all_load_args,
            Rewrite::UseRepoPositionalsSort => sort_use_repo_positionals,
            Rewrite::FormatDocstrings => format_docstrings,
            Rewrite::ReorderArguments => reorder_arguments,
            Rewrite::EditOctal => edit_octals,
            Rewrite::EditFloat => edit_floats,
            Rewrite::CollapseEmpty => collapse_empty,
        }
    }
}

/// Applies the profile's rewrites whose file types include `ty`, in order.
pub fn rewrite(f: &mut File, ty: FileType, profile: &Profile) {
    for (r, types) in &profile.rewrites {
        if types.contains(&ty) {
            let before = trace::active().then(|| crate::print_with(f, ty, profile));
            (r.function())(f, ty, profile);
            if let Some(before) = before {
                let changed = before != crate::print_with(f, ty, profile);
                trace::event(|| format!("rewrite {ty:?} {} changed={changed}", r.name()));
            }
        }
    }
}

/// Reports whether any comment on the node contains `text`, ignoring case.
fn has_comment(c: &Comments, text: &str) -> bool {
    c.before
        .iter()
        .chain(&c.after)
        .chain(&c.suffix)
        .any(|com| com.token.to_lowercase().contains(text))
}

fn leave_alone1(x: &Expr) -> bool {
    has_comment(x.comments(), "buildifier: leave-alone")
}

fn do_not_sort(x: &Expr) -> bool {
    has_comment(x.comments(), "do not sort")
}

fn keep_sorted(x: &Expr) -> bool {
    has_comment(x.comments(), "keep sorted")
}

/// Walks every node of the file in preorder with, for each ancestor (the file
/// included), whether it is marked `buildifier: leave-alone`.
fn walk_file(f: &mut File, w: &Profile, cb: &mut dyn FnMut(&mut Expr, &[bool])) {
    let mut stack = vec![has_comment(&f.comments, "buildifier: leave-alone")];
    walk_stmts_mut_with(
        &mut f.stmts,
        w.features,
        &mut stack,
        &mut leave_alone1,
        &mut |x, stk| {
            cb(x, stk);
            true
        },
    );
}

fn leave_alone(stk: &[bool], x: &Expr) -> bool {
    stk.iter().any(|&b| b) || leave_alone1(x)
}

/// Walks every node of the file in preorder, as the profile's features walk it;
/// `cb` returns whether to visit the node's children.
fn walk_nodes(f: &mut File, w: &Profile, cb: &mut dyn FnMut(&mut Expr) -> bool) {
    walk_stmts_mut_with(
        &mut f.stmts,
        w.features,
        &mut Vec::new(),
        &mut |_| (),
        &mut |x, _| cb(x),
    );
}

/// Reports whether a comment containing `text` is attached anywhere in the file:
/// to a node the walk visits or, with `def_header_comments` (whose walk visits
/// them), to the `)` or `:` of a `def` header.
fn is_comment_anywhere(f: &mut File, text: &str, w: &Profile) -> bool {
    if has_comment(&f.comments, text) {
        return true;
    }
    let header_comments = w.features.has(Feature::DefHeaderComments);
    let mut found = false;
    walk_nodes(f, w, &mut |x| {
        if !found && has_comment(x.comments(), text) {
            found = true;
        }
        if !found
            && header_comments
            && let Expr::Def(d) = x
            && [&d.params_end, &d.colon]
                .into_iter()
                .flatten()
                .any(|e| has_comment(&e.comments, text))
        {
            found = true;
        }
        !found
    });
    found
}

/// The called rule's name (`cc_library`, `native.genrule`), or "" if the callee is
/// not a name.
fn call_name(call: &CallExpr) -> String {
    call.function_name().unwrap_or_default()
}

/// The keyword of a `key = value` argument, or "".
fn arg_name(x: &Expr) -> &str {
    match x {
        Expr::Assign(a) => a.lhs.as_ident().unwrap_or(""),
        _ => "",
    }
}

/// Removes parentheses around expressions that never need them.
fn remove_parens(f: &mut File, _: FileType, w: &Profile) {
    walk_nodes(f, w, &mut |x| {
        while let Expr::Paren(p) = &*x {
            if p.force_multi_line || !p.comments.is_empty() {
                break;
            }
            let removable = match &p.x {
                Expr::Comprehension(_)
                | Expr::Dict(_)
                | Expr::Ident(_)
                | Expr::List(_)
                | Expr::Literal(_)
                | Expr::Paren(_)
                | Expr::Set(_)
                | Expr::String(_) => true,
                Expr::Call(c) => {
                    let (s, e) = c.x.span();
                    s.line == e.line
                }
                _ => false,
            };
            if !removable {
                break;
            }
            let Expr::Paren(p) = std::mem::replace(x, Expr::ident("")) else {
                unreachable!()
            };
            *x = p.x;
        }
        true
    });
}

fn rule_name_priority(w: &Profile, rule: &str, arg: &str) -> i64 {
    let t = &w.tables;
    if let Some(v) = t.name_priority.get(&format!("{rule}.{arg}")) {
        return *v;
    }
    t.name_priority.get(arg).copied().unwrap_or(0)
}

/// Sorts the trailing keyword arguments of calls by priority, then name.
fn sort_call_args(f: &mut File, _: FileType, w: &Profile) {
    walk_file(f, w, &mut |x, stk| {
        if leave_alone(stk, x) {
            return;
        }
        let Expr::Call(call) = x else { return };
        let mut rule = call_name(call);
        if rule.is_empty() {
            rule = "<complex rule kind>".to_string();
        }
        let mut start = call.list.len();
        while start > 0 && !arg_name(&call.list[start - 1]).is_empty() {
            start -= 1;
        }
        let mut args: Vec<(i64, String, usize, Expr)> = call
            .list
            .drain(start..)
            .enumerate()
            .map(|(i, x)| {
                let name = arg_name(&x).to_string();
                (rule_name_priority(w, &rule, &name), name, i, x)
            })
            .collect();
        let less = |p: &(i64, String, usize, Expr), q: &(i64, String, usize, Expr)| {
            if p.0 != q.0 {
                return p.0 < q.0;
            }
            if p.1 != q.1 {
                return p.1 < q.1;
            }
            p.2 < q.2
        };
        if !gosort::is_sorted_slice(&mut args, less) {
            gosort::sort_slice(&mut args, less);
        }
        call.list.extend(args.into_iter().map(|a| a.3));
    });
}

/// The directory of a slash-separated path, as Go's `filepath.Dir` on Unix.
fn path_dir(p: &str) -> String {
    match p.rfind('/') {
        None => ".".to_string(),
        Some(i) => {
            let d = p[..=i].trim_end_matches('/');
            if d.is_empty() {
                "/".to_string()
            } else {
                d.to_string()
            }
        }
    }
}

/// The label up to the target, the repository, the last package directory and the
/// target name, as bytes.
type LabelMatch = (Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>);

/// The submatches of buildtools' label pattern
/// `^(((?:@(\w+))?//|PREFIX)(?:.+/)?([^:]*))(?::([^:]+))?$`, where PREFIX is `//` or,
/// with leading slashes stripped, empty: the label up to the target, the repository,
/// the last package directory and the target name. Alternatives are tried in the
/// order Go's regexp prefers them. It matches bytes, as the pattern matches a Go
/// string: a byte that is not UTF-8 is one character other than `:` and `/`.
fn match_label(s: &[u8], strip: bool) -> Option<LabelMatch> {
    let mut heads: Vec<(usize, &[u8])> = Vec::new();
    if let Some(rest) = s.strip_prefix(b"@") {
        let n = rest
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
            .count();
        if n > 0 && rest[n..].starts_with(b"//") {
            heads.push((1 + n + 2, &rest[..n]));
        }
    }
    if s.starts_with(b"//") {
        heads.push((2, b""));
    }
    if strip {
        heads.push((0, b""));
    }
    for (head, repo) in heads {
        let rest = &s[head..];
        let mut dirs: Vec<usize> = rest
            .iter()
            .enumerate()
            .filter(|&(i, &c)| c == b'/' && i >= 1)
            .map(|(i, _)| i + 1)
            .filter(|&k| !rest[..k].contains(&b'\n'))
            .collect();
        dirs.reverse();
        dirs.push(0);
        for a in dirs {
            let tail = &rest[a..];
            let b = tail.iter().position(|&c| c == b':').unwrap_or(tail.len());
            let after = &tail[b..];
            let target = if after.is_empty() {
                Some(&b""[..])
            } else {
                let t = &after[1..];
                (!t.is_empty() && !t.contains(&b':')).then_some(t)
            };
            if let Some(t) = target {
                return Some((
                    s[..head + a + b].to_vec(),
                    repo.to_vec(),
                    tail[..b].to_vec(),
                    t.to_vec(),
                ));
            }
        }
    }
    None
}

/// Joins `"//x" + ":y"` into one string and shortens redundant labels, in the
/// label-valued keyword arguments of calls.
fn fix_labels(f: &mut File, _: FileType, w: &Profile) {
    let dir = path_dir(&f.path);
    let label_prefix = if w.tables.strip_label_leading_slashes {
        ""
    } else {
        "//"
    };

    let join_label = |p: &mut Expr| {
        let Expr::Binary(add) = &*p else { return };
        if add.op != "+" {
            return;
        }
        let ok1 = matches!(&add.x, Expr::String(s) if s.value.starts_with(b"//") && !s.value.contains(&b' '));
        let ok2 = matches!(&add.y, Expr::String(s) if !s.value.contains(&b' '));
        if !(ok1 && ok2) {
            return;
        }
        let Expr::Binary(add) = std::mem::replace(p, Expr::ident("")) else {
            unreachable!()
        };
        let add = *add;
        let (Expr::String(mut str1), Expr::String(str2)) = (add.x, add.y) else {
            unreachable!()
        };
        str1.value.extend_from_slice(&str2.value);
        let mut com = add.comments;
        com.before.extend(str1.comments.before.iter().cloned());
        com.before.extend(str2.comments.before.iter().cloned());
        com.suffix.extend(str1.comments.suffix.iter().cloned());
        com.suffix.extend(str2.comments.suffix.iter().cloned());
        str1.comments = com;
        *p = Expr::String(str1);
    };

    let shorten_label = |v: &mut Expr| {
        let Expr::String(s) = v else { return };
        if w.tables.strip_label_leading_slashes
            && s.value.starts_with(b"//")
            && (dir == "." || !s.value.starts_with(b"//:"))
        {
            s.value.drain(..2);
        }
        if w.tables.shorten_absolute_labels_to_relative {
            let this_package = format!("{label_prefix}{dir}");
            if s.value == this_package.as_bytes() {
                s.value = format!(":{}", path_base(&this_package)).into_bytes();
            } else if s.value.starts_with(format!("{this_package}:").as_bytes()) {
                s.value.drain(..this_package.len());
            }
        }
        let Some((m1, m3, m4, m5)) = match_label(&s.value, w.tables.strip_label_leading_slashes)
        else {
            return;
        };
        if !m4.is_empty() && m4 == m5 {
            s.value = m1;
        } else if !m3.is_empty() && m4.is_empty() && m3 == m5 {
            s.value = [b"@".as_slice(), &m3].concat();
        }
    };

    let fix_container = &mut |e: &mut Expr| {
        let items = match e {
            Expr::List(l) => Some(&mut l.list),
            Expr::Set(s) => Some(&mut s.list),
            _ => None,
        };
        if let Some(items) = items {
            for item in items.iter_mut() {
                if leave_alone1(item) {
                    continue;
                }
                join_label(item);
                shorten_label(item);
            }
        }
        if !matches!(e, Expr::Set(_)) {
            join_label(e);
            shorten_label(e);
        }
    };

    walk_file(f, w, &mut |x, stk| {
        if leave_alone(stk, x) {
            return;
        }
        let Expr::Call(call) = x else { return };
        let rule = call_name(call);
        for arg in call.list.iter_mut() {
            if leave_alone1(arg) {
                continue;
            }
            let Expr::Assign(a) = arg else { continue };
            let Some(key) = a.lhs.as_ident() else {
                continue;
            };
            if !w.tables.label_args.contains(key)
                || w.tables.label_denylist.contains(&format!("{rule}.{key}"))
            {
                continue;
            }
            if leave_alone1(&a.rhs) {
                continue;
            }
            find_and_modify_strings(&mut a.rhs, fix_container);
        }
    });
}

/// Calls `callback` on `x` and on the lists inside it that sorting and label fixes
/// reach: the operands of `+` and the values of a `select` dict.
fn find_and_modify_strings(x: &mut Expr, callback: &mut dyn FnMut(&mut Expr)) {
    callback(x);
    match x {
        Expr::Binary(b) => {
            if b.op != "+" {
                return;
            }
            find_and_modify_strings(&mut b.x, callback);
            find_and_modify_strings(&mut b.y, callback);
        }
        Expr::Call(c) => {
            if c.x.as_ident() != Some("select") {
                return;
            }
            let Some(Expr::Dict(d)) = c.list.first_mut() else {
                return;
            };
            for kv in d.list.iter_mut() {
                if let Expr::KeyValue(kv) = kv {
                    find_and_modify_strings(&mut kv.value, callback);
                }
            }
        }
        _ => {}
    }
}

/// Sorts string lists in sortable keyword arguments (and, with
/// `bzl_visibility_sort`, the arguments of `visibility()` in `.bzl` files), and
/// lists marked `keep sorted`.
fn sort_string_lists(f: &mut File, ty: FileType, w: &Profile) {
    let sort_list = &mut |x: &mut Expr| sort_string_list(x, w);
    let bzl_visibility = w.has(RewriteFeature::BzlVisibilitySort);
    walk_file(f, w, &mut |x, stk| match x {
        Expr::Call(_) => {
            if ty == FileType::Default
                || (ty == FileType::Bzl && !bzl_visibility)
                || leave_alone(stk, x)
            {
                return;
            }
            let Expr::Call(call) = x else { unreachable!() };
            if ty == FileType::Bzl {
                // Sorts the lists passed to `visibility()` like a sortable
                // argument's, ignoring comments on the arguments themselves.
                if call.x.as_ident() == Some("visibility") {
                    for arg in call.list.iter_mut() {
                        find_and_modify_strings(arg, sort_list);
                    }
                }
                return;
            }
            let rule = call_name(call);
            for arg in call.list.iter_mut() {
                if leave_alone1(arg) {
                    continue;
                }
                let Expr::Assign(a) = arg else { continue };
                let Some(key) = a.lhs.as_ident() else {
                    continue;
                };
                let context = format!("{rule}.{key}");
                if w.tables.sortable_denylist.contains(&context) {
                    continue;
                }
                if w.tables.sortable_list_args.contains(key)
                    || w.tables.sortable_allowlist.contains(&context)
                {
                    if has_comment(&a.comments, "do not sort") {
                        deduplicate_string_list(&mut a.rhs);
                    } else {
                        find_and_modify_strings(&mut a.rhs, sort_list);
                    }
                }
            }
        }
        Expr::Assign(a) => {
            if has_comment(&a.comments, "keep sorted") {
                find_and_modify_strings(&mut a.rhs, sort_list);
            }
        }
        Expr::KeyValue(kv) => {
            if has_comment(&kv.comments, "keep sorted") {
                find_and_modify_strings(&mut kv.value, sort_list);
            }
        }
        Expr::List(l)
            if !l.list.is_empty()
                && (has_comment(&l.comments, "keep sorted") || keep_sorted(&l.list[0])) =>
        {
            find_and_modify_strings(x, sort_list);
        }
        _ => {}
    });
}

fn deduplicate_string_list(x: &mut Expr) {
    if let Expr::List(l) = x {
        l.list = deduplicate_string_exprs(std::mem::take(&mut l.list));
    }
}

/// Removes repeated strings, keeping the first of each and moving the dropped ones'
/// whole-line comments onto the next kept element.
fn deduplicate_string_exprs(list: Vec<Expr>) -> Vec<Expr> {
    let mut comments: Vec<Comment> = Vec::new();
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut out = Vec::with_capacity(list.len());
    for mut value in list {
        let Expr::String(s) = &value else {
            out.push(value);
            continue;
        };
        if seen.contains(&s.value) {
            comments.extend(s.comments.before.iter().cloned());
            comments.extend(s.comments.after.iter().cloned());
            continue;
        }
        seen.insert(s.value.clone());
        if !comments.is_empty() {
            let c = value.comments_mut();
            comments.append(&mut c.before);
            c.before = std::mem::take(&mut comments);
        }
        out.push(value);
    }
    out
}

/// Sorts a list of strings in chunks separated by non-strings and comments, unless
/// comments say not to.
fn sort_string_list(x: &mut Expr, w: &Profile) {
    let Expr::List(list) = x else { return };
    if list.list.len() < 2 {
        return;
    }
    if do_not_sort(&list.list[0]) {
        list.list = deduplicate_string_exprs(std::mem::take(&mut list.list));
        return;
    }
    let force = has_comment(&list.comments, "keep sorted") || keep_sorted(&list.list[0]);
    if !force && has_line_comments(list) {
        list.list = deduplicate_string_exprs(std::mem::take(&mut list.list));
        return;
    }
    list.list = sort_string_exprs(std::mem::take(&mut list.list), w);
}

fn has_line_comments(list: &ListExpr) -> bool {
    !list.comments.before.is_empty()
        || !list.comments.after.is_empty()
        || !list.end.comments.before.is_empty()
        || list.list.iter().any(|e| !e.comments().before.is_empty())
}

/// A string's sort key: phase (other, `:`, `//`, `@`), then the value split at `.`
/// and `:`, then the value, then the original index.
struct SortKey {
    phase: i32,
    split: Vec<Vec<u8>>,
    value: Vec<u8>,
    original: usize,
}

fn make_sort_key(index: usize, s: &StringExpr, w: &Profile) -> SortKey {
    let v = &s.value;
    let phase = if v.starts_with(b":") {
        1
    } else if v.starts_with(b"//") || (w.tables.strip_label_leading_slashes && !v.starts_with(b"@"))
    {
        2
    } else if v.starts_with(b"@") {
        3
    } else {
        0
    };
    SortKey {
        phase,
        split: v
            .split(|&b| b == b':' || b == b'.')
            .map(<[u8]>::to_vec)
            .collect(),
        value: v.clone(),
        original: index,
    }
}

fn key_less(a: &SortKey, b: &SortKey) -> bool {
    if a.phase != b.phase {
        return a.phase < b.phase;
    }
    for (x, y) in a.split.iter().zip(&b.split) {
        if x != y {
            return x < y;
        }
    }
    if a.split.len() != b.split.len() {
        return a.split.len() < b.split.len();
    }
    if a.value != b.value {
        return a.value < b.value;
    }
    a.original < b.original
}

/// Sorts and deduplicates each run of strings with no comments before them. As in
/// buildtools, a run that loses duplicates makes the scan skip as many elements
/// after it.
fn sort_string_exprs(list: Vec<Expr>, w: &Profile) -> Vec<Expr> {
    if list.len() < 2 {
        return list;
    }
    let mut list = list;
    let mut i = 0;
    while i < list.len() {
        if !matches!(list[i], Expr::String(_)) {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < list.len() {
            match &list[j] {
                Expr::String(s) if s.comments.before.is_empty() => j += 1,
                _ => break,
            }
        }
        let mut chunk: Vec<(SortKey, usize)> = (i..j)
            .map(|k| match &list[k] {
                Expr::String(s) => (make_sort_key(k - i, s, w), k),
                _ => unreachable!(),
            })
            .collect();
        let sorted = gosort::is_sorted_slice(&mut chunk, |a, b| key_less(&a.0, &b.0));
        let unique = chunk.windows(2).all(|p| p[0].0.value != p[1].0.value);
        if !sorted || !unique {
            let before = std::mem::take(&mut list[chunk[0].1].comments_mut().before);
            gosort::sort_slice(&mut chunk, |a, b| key_less(&a.0, &b.0));
            let mut kept: Vec<(SortKey, usize)> = Vec::with_capacity(chunk.len());
            for c in chunk {
                if kept.last().is_none_or(|l| l.0.value != c.0.value) {
                    kept.push(c);
                }
            }
            let mut slots: Vec<Option<Expr>> = list.drain(i..j).map(Some).collect();
            let mut new: Vec<Expr> = kept
                .iter()
                .map(|(_, k)| slots[k - i].take().unwrap())
                .collect();
            new[0].comments_mut().before = before;
            let tail: Vec<Expr> = list.drain(i..).collect();
            list.extend(new);
            list.extend(tail);
        }
        i = j;
    }
    list
}

fn is_list(x: &Expr) -> bool {
    match x {
        Expr::List(_) => true,
        Expr::Call(c) if c.list.len() == 1 => is_list(&c.list[0]),
        _ => false,
    }
}

fn is_multi_line(x: &Expr) -> bool {
    match x {
        Expr::List(l) => l.force_multi_line || l.list.len() > 1,
        Expr::Call(c) => {
            if c.force_multi_line || (c.list.len() > 1 && !c.force_compact) {
                return true;
            }
            c.list.len() == 1 && is_multi_line(&c.list[0])
        }
        _ => false,
    }
}

fn force_multi_line(x: &mut Expr) -> bool {
    match x {
        Expr::List(l) => {
            if l.force_multi_line {
                return true;
            }
            if l.list.len() == 1 && force_multi_line(&mut l.list[0]) {
                return true;
            }
            l.force_multi_line = true;
            true
        }
        Expr::Call(c) if c.list.len() == 1 => force_multi_line(&mut c.list[0]),
        _ => false,
    }
}

/// Collects the addends of a left-nested chain of `+`.
fn plus_addends<'a>(b: &'a BinaryExpr, out: &mut Vec<&'a Expr>) {
    match &b.x {
        Expr::Binary(inner) if inner.op == "+" => plus_addends(inner, out),
        x => out.push(x),
    }
    out.push(&b.y);
}

/// Processes the `+` operators of a chain from the innermost out: a line break
/// after `+` moves into the following list, or is dropped after a multi-line list.
fn fix_plus_chain(b: &mut BinaryExpr, skip: &mut HashSet<usize>) {
    if let Expr::Binary(inner) = &mut b.x
        && inner.op == "+"
    {
        skip.insert(&**inner as *const BinaryExpr as usize);
        fix_plus_chain(inner, skip);
    }
    if !b.line_break {
        return;
    }
    if force_multi_line(&mut b.y) {
        b.line_break = false;
        return;
    }
    let prev = match &b.x {
        Expr::Binary(inner) if inner.op == "+" => &inner.y,
        x => x,
    };
    if is_multi_line(prev) {
        b.line_break = false;
    }
}

/// Turns `x +\n[...]` into `x + [\n...\n]`, which suits the compact layout better.
fn fix_multiline_plus(f: &mut File, _: FileType, w: &Profile) {
    let mut skip: HashSet<usize> = HashSet::new();
    walk_nodes(f, w, &mut |x| {
        let Expr::Binary(b) = x else { return true };
        if b.op != "+" || skip.contains(&(&**b as *const BinaryExpr as usize)) {
            return true;
        }
        let mut addends = Vec::new();
        plus_addends(b, &mut addends);
        if !addends.iter().any(|a| is_list(a)) {
            let mut inner = &b.x;
            while let Expr::Binary(i) = inner {
                if i.op != "+" {
                    break;
                }
                skip.insert(&**i as *const BinaryExpr as usize);
                inner = &i.x;
            }
            return true;
        }
        fix_plus_chain(b, &mut skip);
        true
    });
}

fn is_function_call(x: &Expr, name: &str) -> bool {
    matches!(x, Expr::Call(c) if c.x.as_ident() == Some(name))
}

/// Moves `load` statements above the first other statement (after any docstring,
/// comment blocks and `workspace()` call). Not in WORKSPACE files.
fn move_load_on_top(f: &mut File, ty: FileType, w: &Profile) {
    if ty == FileType::Workspace || is_comment_anywhere(f, "disable=load-on-top", w) {
        return;
    }
    let mut misplaced: Vec<usize> = Vec::new();
    let mut first: Option<usize> = None;
    for (i, stmt) in f.stmts.iter().enumerate() {
        if matches!(stmt, Expr::String(_) | Expr::CommentBlock(_))
            || is_function_call(stmt, "workspace")
        {
            continue;
        }
        if !matches!(stmt, Expr::Load(_)) {
            first.get_or_insert(i);
            continue;
        }
        if first.is_some() {
            misplaced.push(i);
        }
    }
    let mut first = first.unwrap_or(0);
    let mut offset = misplaced.len();
    if offset == 0 {
        return;
    }
    let copy = f.stmts.clone();
    for (i, stmt) in copy.iter().enumerate() {
        if i < first {
            continue;
        } else if misplaced.contains(&i) {
            f.stmts[first] = stmt.clone();
            first += 1;
            offset -= 1;
            if offset == 0 {
                break;
            }
        } else {
            f.stmts[i + offset] = stmt.clone();
        }
    }
}

/// Merges `load` statements of the same module into the first one.
fn compress_same_origin_loads(f: &mut File, _: FileType, _: &Profile) {
    let mut first_of: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut removed = vec![false; f.stmts.len()];
    #[allow(clippy::needless_range_loop)]
    for i in 0..f.stmts.len() {
        let Expr::Load(load) = &f.stmts[i] else {
            continue;
        };
        let module = load.module.value.clone();
        let Some(&p) = first_of.get(&module) else {
            first_of.insert(module, i);
            continue;
        };
        let disabled = |x: &Expr| has_comment(x.comments(), "disable=same-origin-load");
        if disabled(&f.stmts[p]) || disabled(&f.stmts[i]) {
            continue;
        }
        let (head, tail) = f.stmts.split_at_mut(i);
        let (Expr::Load(prev), Expr::Load(cur)) = (&mut head[p], &mut tail[0]) else {
            unreachable!()
        };
        prev.from.extend(cur.from.iter().cloned());
        prev.to.extend(cur.to.iter().cloned());
        removed[i] = true;
    }
    let mut i = 0;
    f.stmts.retain(|_| {
        i += 1;
        !removed[i - 1]
    });
}

/// Compares two paths element by element, case-insensitively first, with `/`
/// ordering before every other character.
fn compare_paths(p1: &[u8], p2: &[u8]) -> bool {
    if p1 == p2 {
        return false;
    }
    let c1: Vec<&[u8]> = p1.split(|&c| c == b'/').collect();
    let c2: Vec<&[u8]> = p2.split(|&c| c == b'/').collect();
    for (i, a) in c1.iter().enumerate() {
        if i >= c2.len() {
            return false;
        }
        let (la, lb) = (go_to_lower(a), go_to_lower(c2[i]));
        if la != lb {
            return la < lb;
        }
    }
    p1 <= p2
}

/// Go's `strings.ToLower`: bytes that are not UTF-8 become U+FFFD, and each
/// character maps to its simple lowercase (`İ` to `i`, `Σ` always to `σ`).
fn go_to_lower(s: &[u8]) -> Vec<u8> {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(s.len());
    for chunk in s.utf8_chunks() {
        for c in chunk.valid().chars() {
            out.push(c.to_lowercase().next().unwrap_or(c));
        }
        for _ in chunk.invalid() {
            out.push(char::REPLACEMENT_CHARACTER);
        }
    }
    out.into_bytes()
}

/// Orders `load` modules: explicit repositories first, then by repository, the root
/// package first, then by package and file; relative labels last.
fn compare_load_labels(l1: &[u8], l2: &[u8]) -> bool {
    let (r1, r2) = (l1.starts_with(b"@"), l2.starts_with(b"@"));
    if r1 != r2 {
        return r1;
    }
    let a = RawLabel::parse_relative(l1, "\u{7f}".as_bytes());
    let b = RawLabel::parse_relative(l2, "\u{7f}".as_bytes());
    if a.repository != b.repository {
        return a.repository < b.repository;
    }
    if a.package.is_empty() != b.package.is_empty() {
        return a.package.is_empty();
    }
    if a.package != b.package {
        return compare_paths(&a.package, &b.package);
    }
    compare_paths(&a.target, &b.target)
}

/// Sorts each run of consecutive `load` statements by module.
fn sort_load_statements(f: &mut File, _: FileType, w: &Profile) {
    if is_comment_anywhere(f, "disable=out-of-order-load", w) {
        return;
    }
    let mut chunks: Vec<Vec<usize>> = Vec::new();
    let mut new_chunk = true;
    for (i, stmt) in f.stmts.iter().enumerate() {
        if !matches!(stmt, Expr::Load(_)) {
            new_chunk = true;
            continue;
        }
        if new_chunk {
            chunks.push(Vec::new());
            new_chunk = false;
        }
        chunks.last_mut().unwrap().push(i);
    }
    let module = |x: &Expr| match x {
        Expr::Load(l) => l.module.value.clone(),
        _ => unreachable!(),
    };
    let mut sorted: Vec<usize> = Vec::new();
    for chunk in &chunks {
        let mut c: Vec<(Vec<u8>, usize)> =
            chunk.iter().map(|&i| (module(&f.stmts[i]), i)).collect();
        gosort::stable_slice(&mut c, |a, b| compare_load_labels(&a.0, &b.0));
        sorted.extend(c.into_iter().map(|(_, i)| i));
    }
    let positions: Vec<usize> = chunks.into_iter().flatten().collect();
    let mut slots: Vec<Option<Expr>> = f.stmts.drain(..).map(Some).collect();
    let loads: Vec<Expr> = sorted.iter().map(|&i| slots[i].take().unwrap()).collect();
    for (pos, load) in positions.into_iter().zip(loads) {
        slots[pos] = Some(load);
    }
    f.stmts = slots.into_iter().map(Option::unwrap).collect();
}

struct LoadArgs<'a> {
    from: &'a mut Vec<LoadSymbol>,
    to: &'a mut Vec<LoadSymbol>,
}

impl Data for LoadArgs<'_> {
    fn len(&self) -> usize {
        self.from.len()
    }
    fn less(&self, i: usize, j: usize) -> bool {
        let ei = self.from[i].name == self.to[i].name;
        let ej = self.from[j].name == self.to[j].name;
        if ei != ej {
            return ei;
        }
        self.to[i].name < self.to[j].name
    }
    fn swap(&mut self, i: usize, j: usize) {
        self.from.swap(i, j);
        self.to.swap(i, j);
    }
}

/// Sorts a `load`'s symbols (plain ones before renamed ones, each by local name)
/// and drops repeated local names, keeping the last.
pub fn sort_load_args(load: &mut LoadStmt) {
    gosort::sort(&mut LoadArgs {
        from: &mut load.from,
        to: &mut load.to,
    });
    let mut from: Vec<LoadSymbol> = Vec::new();
    let mut to: Vec<LoadSymbol> = Vec::new();
    for (f, t) in load.from.drain(..).zip(load.to.drain(..)) {
        if to.last().is_some_and(|l: &LoadSymbol| l.name == t.name) {
            *from.last_mut().unwrap() = f;
            *to.last_mut().unwrap() = t;
        } else {
            from.push(f);
            to.push(t);
        }
    }
    load.from = from;
    load.to = to;
}

fn sort_all_load_args(f: &mut File, _: FileType, w: &Profile) {
    walk_nodes(f, w, &mut |x| {
        if let Expr::Load(l) = x {
            sort_load_args(l);
        }
        true
    });
}

/// Sorts the repository names of `use_repo` calls in MODULE.bazel.
fn sort_use_repo_positionals(f: &mut File, _: FileType, w: &Profile) {
    walk_nodes(f, w, &mut |x| {
        let Expr::Call(call) = x else { return true };
        if call.x.as_ident() != Some("use_repo") || call.list.len() < 3 {
            return true;
        }
        let list = std::mem::take(&mut call.list);
        call.list = if has_comment(&call.comments, "do not sort")
            || do_not_sort(&list[0])
            || do_not_sort(&list[1])
        {
            deduplicate_string_exprs(list)
        } else {
            sort_string_exprs(list, w)
        };
        true
    });
}

/// Reindents a docstring's lines from `old` to `new` columns and trims trailing
/// spaces from every line but the last, which positions the closing quotes.
fn format_string(value: &str, old: i32, new: i32) -> String {
    let difference = new - old;
    let mut lines: Vec<String> = value.split('\n').map(str::to_string).collect();
    let n = lines.len();
    for (i, line) in lines.iter_mut().enumerate() {
        if i == 0 {
            continue;
        }
        let mut l = line.clone();
        if difference > 0 {
            l = format!("{}{}", " ".repeat(difference as usize), l);
        } else {
            for (bi, c) in line.char_indices() {
                if bi as i32 == -difference || c != ' ' {
                    l = line[bi..].to_string();
                    break;
                }
            }
        }
        if i != n - 1 {
            l = l.trim_end_matches(' ').to_string();
        }
        *line = l;
    }
    lines.join("\n")
}

/// Reindents the triple-quoted docstrings of functions to the function body.
fn format_docstrings(f: &mut File, _: FileType, w: &Profile) {
    walk_file(f, w, &mut |x, stk| {
        let Expr::Def(def) = x else { return };
        let Some(Expr::String(doc)) = def.body.first_mut() else {
            return;
        };
        if !doc.triple_quote {
            return;
        }
        let old = doc.start.line_rune - 1;
        let new = 4 * stk.len() as i32;
        let updated = format_string(&doc.token, old, new);
        if updated != doc.token {
            doc.value = unquote(&updated).value;
            doc.token = updated;
        }
    });
}

fn argument_type(x: &Expr) -> i32 {
    match x {
        Expr::Unary(u) if u.op == "**" => 4,
        Expr::Unary(u) if u.op == "*" => 3,
        Expr::Assign(_) => 2,
        _ => 1,
    }
}

/// Orders call arguments: positional, keyword, `*args`, `**kwargs`.
fn reorder_arguments(f: &mut File, _: FileType, w: &Profile) {
    walk_nodes(f, w, &mut |x| {
        if let Expr::Call(call) = x {
            let less = |a: &Expr, b: &Expr| argument_type(a) < argument_type(b);
            if !gosort::is_sorted_slice(&mut call.list, less) {
                gosort::stable_slice(&mut call.list, less);
            }
        }
        true
    });
}

fn edit_literals(f: &mut File, w: &Profile, edit: fn(&mut String)) {
    walk_nodes(f, w, &mut |x| {
        if let Expr::Literal(l) = x {
            edit(&mut l.token);
        }
        true
    });
}

/// Spells octal literals `0o123` rather than `0123`.
fn edit_octals(f: &mut File, _: FileType, w: &Profile) {
    edit_literals(f, w, |t| {
        let b = t.as_bytes();
        if b.len() > 1 && b[0] == b'0' && b[1].is_ascii_digit() {
            *t = format!("0o{}", &t[1..]);
        }
    });
}

/// Spells floats with a leading `0` and a lowercase exponent without `+` or
/// leading zeros.
fn edit_floats(f: &mut File, _: FileType, w: &Profile) {
    edit_literals(f, w, |t| {
        if !t.contains('.') {
            return;
        }
        if t.starts_with('.') {
            *t = format!("0{t}");
        }
        if !t.contains(['e', 'E']) {
            return;
        }
        let parts = t.split_once('e').or_else(|| t.split_once('E'));
        let Some((mantissa, exponent)) = parts else {
            return;
        };
        *t = format!("{mantissa}e{}", exponent.trim_start_matches(['0', '+']));
    });
}

/// Prints calls without arguments as `f()` even if the source broke the line.
fn collapse_empty(f: &mut File, _: FileType, w: &Profile) {
    walk_nodes(f, w, &mut |x| {
        if let Expr::Call(c) = x
            && c.list.is_empty()
        {
            c.force_multi_line = false;
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_pattern() {
        let m = match_label(b"//foo/bar:bar", false).unwrap();
        assert_eq!(
            m,
            (
                b"//foo/bar".to_vec(),
                vec![],
                b"bar".to_vec(),
                b"bar".to_vec()
            )
        );
        let m = match_label(b"@foo//:foo", false).unwrap();
        assert_eq!(
            m,
            (b"@foo//".to_vec(), b"foo".to_vec(), vec![], b"foo".to_vec())
        );
        assert!(match_label(b"foo", false).is_none());
        assert!(match_label(b"//a:b:c", false).is_none());
        let m = match_label(b"foo/bar:bar", true).unwrap();
        assert_eq!(m.2, b"bar");
        let m = match_label(b"//a/b\xff:b\xff", false).unwrap();
        assert_eq!(m.0, b"//a/b\xff");
    }

    #[test]
    fn docstring_indent() {
        assert_eq!(
            format_string("\"\"\"a\n  b  \n  \"\"\"", 2, 4),
            "\"\"\"a\n    b\n    \"\"\""
        );
        assert_eq!(
            format_string("\"\"\"a\n        b\n    \"\"\"", 8, 4),
            "\"\"\"a\n    b\n\"\"\""
        );
    }
}
