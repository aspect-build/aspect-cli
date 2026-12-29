//! Merging a generated rule's attributes into an existing rule: Gazelle's
//! `rule.MergeRules` and the value merges under it.
//!
//! For each mergeable attribute, values the generated rule has replace the
//! existing ones, except what `# keep` protects: a rule, an attribute or a
//! list entry marked `# keep` survives. A mergeable attribute only the
//! existing rule has loses its unkept values and goes when nothing is left.
//! Values merge when they have the shape Gazelle generates: a scalar, a list
//! of strings, `select()`s keyed by platform, or a list plus such selects.
//! Anything else cannot be merged: the existing value stays, and the run
//! reports an error naming the position and Gazelle's reason, which fails
//! it under `strict` (under aspect-gazelle's Gazelle v1 core, a log line
//! naming the position). A kind whose resolved values merge as gazelle_cc's do
//! ([`SelectMerge::Any`]) merges a generated list plus one `select()` with
//! keys of any kind; an existing value of another shape then stays as it is,
//! and nothing is logged.
//!
//! A value holding a `glob()` is the user's, which the merge cannot merge
//! as any other call, unless the repository gives its globs to the
//! generator ([`GlobMode`]); then [`merge_glob`] merges it, a generated glob
//! the same as the existing one keeping it as written. A generated
//! `glob()`, which a language generates with `generate.Glob`, replaces an
//! owned list. Either way a kept list entry a glob expands to goes, as
//! Bazel rejects a label listed twice; the glob expands over the package's
//! files as Bazel expands it ([`orion_extract::bazel_glob`]).
//!
//! What the merge does with an existing attribute is decided once in each merge,
//! by its [`Verdict`], which [`merge_attr_values`] acts on and [`ownership`]
//! reports to languages as the ownership query (`rule.ownership(key,
//! phase)`), with the attributes the rule's kind merges in each phase, so the
//! two cannot disagree. The kind-change step ([`crate::kind_change`]) acts on
//! the same answer. Where a `# keep` comment lands, and so what it marks, is
//! described in [`orion_axl::ownership`].
//!
//! The fixes languages run on existing files use the same shapes:
//! [`flatten_expr`] (Gazelle's `FlattenExpr`) makes such a value one sorted
//! list, and [`squash_rules`] (Gazelle's `SquashRules`) combines one rule
//! into another.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use starlark_cst::{
    AssignExpr, BinaryExpr, CallExpr, Comment, Comments, DictExpr, Expr, KeyValueExpr, ListExpr,
    StringExpr,
};

use orion_axl::ownership::{KeptBy, Ownership, State, is_kept, remove_keep};
use orion_axl::values::SelectMerge;
use orion_axl::view::ExprValue;
use orion_extract::bazel_glob::{Glob, Tree};

use crate::failure::{self, Note};
use crate::label::Label;
use crate::provides::package_file;
use crate::rule::{File, KindInfo, Rule, string_value};

/// Options of a merge.
#[derive(Debug, Clone, Copy, Default)]
pub struct MergeOptions {
    /// Drop `# keep` comments that keep nothing, because the generated value
    /// equals the kept one.
    pub remove_noop_keep_comments: bool,
    /// Report a value the merge cannot merge as aspect-gazelle's Gazelle v1
    /// core does: a log line without the reason, rather than an error.
    pub v1: bool,
}

/// Who owns an existing value holding a `glob()`, which the merge reads
/// as `glob(...)`, `glob(...) + [...]` or `[...] + glob(...)` (any other
/// value holding a glob is one it cannot merge). The root BUILD file's
/// `# aspect:glob_ownership generator` directive records that a
/// repository has switched to [`GlobMode::Generator`]; see
/// `docs/orion/plan.md`, Glob values.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum GlobMode {
    /// The user: the merge leaves the value as it is and logs that it could
    /// not merge it, as Gazelle does. A repository without the directive.
    #[default]
    User,
    /// The generator, unless `# keep` keeps the value: the glob part is
    /// replaced by a generated glob that is not [the same](Glob::same), and
    /// goes with a generated list or without a generated value; the list
    /// part merges as a list. A repository with the directive.
    Generator,
    /// The one run that switches a repository to the generator: a run over
    /// the whole repository, without the directive, with a language that
    /// generates globs. A value the merge would change at all is marked
    /// `# keep` and otherwise left as written, and so is one no merge
    /// decides ([`keep_globs`]); a value the merge leaves as it is gets no
    /// mark. The run then writes the directive.
    Migrate,
}

impl GlobMode {
    /// The mode the ownership query answers in. A migration run keeps
    /// every glob the generator would change, so it answers as the user's;
    /// only a glob the same as the generated one, which no generated value
    /// is known for yet, merges otherwise.
    fn answered(self) -> GlobMode {
        match self {
            GlobMode::Migrate => GlobMode::User,
            m => m,
        }
    }
}

/// What a merge needs for values holding a `glob()`.
#[derive(Clone, Copy, Default)]
pub struct Globs<'a> {
    pub mode: GlobMode,
    /// The package's files, which a glob expands over. Without them no
    /// kept entry is dropped for a glob holding it and no lost file is
    /// reported.
    pub tree: Option<&'a Tree<'a>>,
}

/// Merges `src` into `dst` for the attributes in `mergeable`, as Gazelle's
/// `MergeRules`. A value `src` has merges as `selects` says, and a value
/// holding a glob as `globs` says. An attribute whose values cannot be
/// merged is left as it is; the error for each, `<position>: could not
/// merge expression: <reason>` with `filename` in the position, is
/// returned, as Gazelle returns them after every attribute, except under
/// [`MergeOptions::v1`], where `log` gets the line Gazelle v1 logs, without
/// the reason. Messages about files a replaced glob matched that the new
/// value does not hold go to `log` too.
#[allow(clippy::too_many_arguments)]
pub fn merge_rules(
    src: &Rule,
    dst: &mut Rule,
    mergeable: &[String],
    selects: SelectMerge,
    filename: &str,
    opts: MergeOptions,
    globs: Globs<'_>,
    log: &mut Vec<Note>,
) -> Vec<String> {
    let mut errs = Vec::new();
    if dst.should_keep() {
        return errs;
    }
    let is_mergeable = |k: &str| mergeable.iter().any(|m| m == k);

    for key in dst.attr_names() {
        if src.has_attr(&key) || !is_mergeable(&key) {
            continue;
        }
        let assign = dst
            .attr_assign_mut(&key)
            .expect("a listed key is an attribute");
        if is_kept(&assign.comments) {
            continue;
        }
        let merged = merge_attr_values(
            None,
            assign,
            SelectMerge::Platforms,
            opts,
            globs,
            filename,
            log,
        );
        match merged {
            Err(why) => could_not_merge(filename, &assign.rhs, &why, opts, log, &mut errs),
            Ok(None) => dst.del_attr(&key),
            Ok(Some(v)) => dst.set_attr(&key, v),
        }
    }

    for key in src.attr_names() {
        let src_assign = src.attr_assign(&key).expect("a listed key is an attribute");
        match dst.attr_assign_mut(&key) {
            None => dst.set_attr(&key, src_assign.rhs.clone()),
            Some(dst_assign) if is_mergeable(&key) => {
                let merged = merge_attr_values(
                    Some(&src_assign.rhs),
                    dst_assign,
                    selects,
                    opts,
                    globs,
                    filename,
                    log,
                );
                match merged {
                    Err(why) => {
                        could_not_merge(filename, &dst_assign.rhs, &why, opts, log, &mut errs)
                    }
                    Ok(None) => dst.del_attr(&key),
                    Ok(Some(v)) => dst.set_attr(&key, v),
                }
            }
            Some(_) => {}
        }
    }
    dst.private = src.private.clone();
    errs
}

/// Reports that the value `e` could not be merged, for `why`: an error in
/// `errs`, or under [`MergeOptions::v1`] a line in `log`.
fn could_not_merge(
    filename: &str,
    e: &Expr,
    why: &str,
    opts: MergeOptions,
    log: &mut Vec<Note>,
    errs: &mut Vec<String>,
) {
    let at = position(filename, e);
    if opts.v1 {
        log.push(Note::coded(
            failure::UNMERGEABLE_EXPRESSION,
            format!("{at}: could not merge expression"),
        ));
    } else {
        errs.push(format!("{at}: could not merge expression: {why}"));
    }
}

/// Why a value cannot be merged, as Gazelle's merge words it.
type Unmergeable = String;

/// The reason Gazelle gives for a value that is neither a list nor
/// platform `select()`s combined with `+`.
fn not_matched(what: &str) -> Unmergeable {
    format!("expression could not be matched: {what}")
}

/// Go's `%q` of `s`.
fn quoted(s: &str) -> String {
    orion_axl::go_quote::quote(s, Default::default())
}

/// `e`'s span in `filename`, as Gazelle prints it.
fn position(filename: &str, e: &Expr) -> String {
    let (start, end) = e.span();
    format!(
        "{filename}:{}.{}-{}.{}",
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

/// What the merge does with an existing attribute, whatever the generated
/// value: Gazelle's `mergeAttrValues` decides it from the assignment's
/// comments, then the value's comments, then the value's shape.
#[derive(Debug, Clone, Copy)]
enum Verdict<'a> {
    /// The assignment is marked `# keep`: the value stays.
    KeptAttr,
    /// The value itself is marked `# keep` (a whole-line comment between
    /// `=` and the value), which Gazelle's merge reads as a value to drop:
    /// the attribute goes. A generated value of an attribute merged before
    /// resolution comes back with the merge after it, the mark gone.
    MarkedValue,
    /// A value of a shape the merge cannot merge with a generated list or
    /// select, which stays.
    Unmergeable,
    /// A value holding a `glob()` the generator owns, or may own in a
    /// migration run ([`GlobMode`]).
    Glob(GlobParts<'a>),
    /// A scalar or name, which the merge replaces or drops, or a list, a
    /// select or a list plus selects of the shape it merges, with its parts.
    Mergeable(Shape<'a>),
}

/// The parts of a value the merge merges, as [`SelectMerge`] reads them.
#[derive(Debug, Clone, Copy)]
enum Shape<'a> {
    Platforms(PlatformParts<'a>),
    Any(AnySelect<'a>),
}

/// The [`Verdict`] on the existing assignment `dst` of a merge whose
/// generated values merge as `selects` says, and whose globs `globs`
/// owns.
fn verdict(dst: &AssignExpr, selects: SelectMerge, globs: GlobMode) -> Verdict<'_> {
    if is_kept(&dst.comments) {
        Verdict::KeptAttr
    } else if is_kept(dst.rhs.comments()) {
        Verdict::MarkedValue
    } else if let Some(p) = glob_parts(&dst.rhs).filter(|_| globs != GlobMode::User) {
        Verdict::Glob(p)
    } else {
        shape(&dst.rhs, selects).map_or(Verdict::Unmergeable, Verdict::Mergeable)
    }
}

/// An existing value holding a `glob()` that the merge takes apart: the
/// call alone, or plus one list in either order.
#[derive(Debug, Clone, Copy)]
struct GlobParts<'a> {
    glob: &'a CallExpr,
    list: Option<&'a ListExpr>,
    glob_first: bool,
}

/// Marks `# keep` each attribute of `rule` named in `attrs` whose value
/// holds a glob the merge takes apart ([`GlobParts`]), unless the rule, the
/// attribute or the value is marked already; returns whether it marked
/// one. A migration run ([`GlobMode::Migrate`]) gives such a value no
/// merge decides to the user this way, as the merge gives it each value it
/// would change.
pub fn keep_globs(rule: &mut Rule, attrs: &BTreeSet<String>) -> bool {
    let keys = globs_to_keep(rule, attrs);
    for k in &keys {
        rule.keep_attr(k);
    }
    !keys.is_empty()
}

/// The attributes [`keep_globs`] marks in `rule`.
fn globs_to_keep(rule: &Rule, attrs: &BTreeSet<String>) -> Vec<String> {
    if rule.should_keep() {
        return Vec::new();
    }
    rule.attr_names()
        .into_iter()
        .filter(|k| attrs.contains(k))
        .filter(|k| {
            rule.attr_assign(k).is_some_and(|a| {
                !is_kept(&a.comments) && !is_kept(a.rhs.comments()) && glob_parts(&a.rhs).is_some()
            })
        })
        .collect()
}

/// The attributes [`keep_globs`] marks in the rules of `f`, a file parsed
/// from disk, each with the line it starts on.
pub fn globs_to_keep_in(f: &File, attrs: &BTreeSet<String>) -> Vec<(String, i32)> {
    let mut out = Vec::new();
    for r in &f.rules {
        for k in globs_to_keep(r, attrs) {
            let line = r
                .attr_assign(&k)
                .expect("a marked attribute")
                .lhs
                .span()
                .0
                .line;
            out.push((k, line));
        }
    }
    out
}

/// The source of `f`, a file parsed from disk, with the marks
/// [`keep_globs`] makes in its rules written into it and every other byte
/// as it was, for a file the run marks without regenerating it; `None`
/// when it needs no mark.
///
/// A value ending its line, after its comma if it has one, gets `  # keep`
/// at the end of that line, as the formatter prints it; any other gets a
/// whole-line `# keep` above its attribute, on a line of its own, breaking
/// the line before the attribute when something precedes it. Both read
/// back as marking the attribute ([`orion_axl::ownership`]); when the
/// result does not, as for a file whose layout these edits do not cover,
/// the file is marked and formatted instead.
pub fn keep_globs_in_source(f: &File, attrs: &BTreeSet<String>) -> Option<Vec<u8>> {
    let content = f.content.as_deref()?;
    let text = std::str::from_utf8(content).ok()?;
    let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let skip = |i: usize| i + text[i..].len() - text[i..].trim_start_matches([' ', '\t']).len();
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    for r in &f.rules {
        for k in globs_to_keep(r, attrs) {
            let a = r.attr_assign(&k).expect("a marked attribute");
            let lhs = a.lhs.span().0.byte as usize;
            let mut end = a.rhs.span().1.byte as usize;
            if text[skip(end)..].starts_with(',') {
                end = skip(end) + 1;
            }
            let rest = &text[skip(end)..];
            if rest.is_empty() || rest.starts_with(['\n', '\r']) {
                edits.push((end, skip(end), "  # keep".to_owned()));
                continue;
            }
            let line_start = text[..lhs].rfind('\n').map_or(0, |i| i + 1);
            let indent_len = skip(line_start) - line_start;
            let indent = &text[line_start..line_start + indent_len];
            if line_start + indent_len == lhs {
                edits.push((line_start, line_start, format!("{indent}# keep{nl}")));
            } else {
                let gap = text[..lhs].trim_end_matches([' ', '\t']).len();
                edits.push((gap, lhs, format!("{nl}{indent}    # keep{nl}{indent}    ")));
            }
        }
    }
    if edits.is_empty() {
        return None;
    }
    edits.sort_by_key(|e| std::cmp::Reverse(e.0));
    let mut out = text.to_owned();
    for (from, to, insert) in edits {
        out.replace_range(from..to, &insert);
    }
    let reread = File::from_data_with(&f.path, &f.pkg, out.clone().into_bytes(), f.profile.clone());
    if reread.is_ok_and(|g| g.rules.iter().all(|r| globs_to_keep(r, attrs).is_empty())) {
        return Some(out.into_bytes());
    }
    let mut f = f.clone();
    for r in &mut f.rules {
        keep_globs(r, attrs);
    }
    Some(f.format())
}

/// `e` as a [`GlobParts`], or `None` for any other shape.
fn glob_parts(e: &Expr) -> Option<GlobParts<'_>> {
    fn glob(e: &Expr) -> Option<&CallExpr> {
        match e {
            Expr::Call(c) if c.x.as_ident() == Some("glob") => Some(c),
            _ => None,
        }
    }
    if let Some(g) = glob(e) {
        return Some(GlobParts {
            glob: g,
            list: None,
            glob_first: true,
        });
    }
    let Expr::Binary(b) = e else { return None };
    if b.op != "+" {
        return None;
    }
    match (&b.x, &b.y) {
        (x, Expr::List(l)) => glob(x).map(|g| GlobParts {
            glob: g,
            list: Some(&**l),
            glob_first: true,
        }),
        (Expr::List(l), y) => glob(y).map(|g| GlobParts {
            glob: g,
            list: Some(&**l),
            glob_first: false,
        }),
        _ => None,
    }
}

/// The parts of an existing value whose shape the merge merges: for
/// [`SelectMerge::Platforms`] a list plus selects keyed by platform, each
/// part optional and other parts ignored; for [`SelectMerge::Any`] a list
/// plus one select of any keys. Each select maps distinct strings to lists.
/// `Err` with the reason for any other shape; under [`SelectMerge::Any`],
/// which leaves such a value as it is without a word, the reason is empty.
fn shape(e: &Expr, selects: SelectMerge) -> Result<Shape<'_>, Unmergeable> {
    match selects {
        SelectMerge::Platforms => {
            let p = platform_parts(e)?;
            for d in [p.os, p.arch, p.platform].into_iter().flatten() {
                dict_entries(d)?;
            }
            Ok(Shape::Platforms(p))
        }
        SelectMerge::Any => any_select(e)
            .filter(|a| a.select.is_none_or(|d| dict_entries(d).is_ok()))
            .map(Shape::Any)
            .ok_or_else(Unmergeable::new),
    }
}

/// The entries marked `# keep` of a value's [`entry_lists`], in file order.
fn kept_entries(e: &Expr) -> Vec<ExprValue> {
    let mut out = Vec::new();
    entry_lists(e, &mut out);
    out.iter()
        .flat_map(|l| &l.list)
        .filter(|x| is_kept(x.comments()))
        .map(|x| ExprValue::new(x.clone()))
        .collect()
}

/// The lists of a value whose entries can be marked `# keep`: the list parts
/// of a `+` chain and the list branches of its `select()`s.
fn entry_lists<'a>(e: &'a Expr, out: &mut Vec<&'a ListExpr>) {
    match e {
        Expr::Binary(b) => {
            entry_lists(&b.x, out);
            entry_lists(&b.y, out);
        }
        Expr::List(l) => out.push(l),
        Expr::Call(c) if c.x.as_ident() == Some("select") => {
            for arg in &c.list {
                let Expr::Dict(d) = arg else { continue };
                for kv in &d.list {
                    if let Expr::KeyValue(kv) = kv
                        && let Expr::List(l) = &kv.value
                    {
                        out.push(l);
                    }
                }
            }
        }
        _ => {}
    }
}

/// The ownership query: what each merge does with attribute `key` of
/// `rule`, an existing rule of a kind `info` describes; `None` when the rule
/// has no such attribute. Each phase's state comes from the attribute's
/// [`Verdict`] in that phase's merge, `info`'s attributes for it and the
/// rule's own mark, in that order of precedence: the attribute's mark, an
/// attribute the phase does not merge, the rule's mark, the value. The
/// kind-change step's state is the merge before resolution's for an
/// attribute it merges, whatever `info` says, and is what
/// [`crate::kind_change`] acts on. The kept entries are reported whatever
/// the states.
///
/// A state is what the merge does when the generated rule has the
/// attribute. Without a generated value, the merge reads the existing one as
/// [`SelectMerge::Platforms`] does in either phase, so only a resolve
/// attribute of a [`SelectMerge::Any`] kind can tell the two apart. A
/// generated scalar replaces any value no `# keep` keeps, so a value kept
/// for its shape is kept from generated lists and selects only. A value
/// itself marked `# keep` is owned: after resolution its attribute goes even
/// when a value is generated. A value holding a glob is answered as `globs`
/// merges it, a migration run's as the user's ([`GlobMode::Migrate`]).
pub fn ownership(rule: &Rule, key: &str, info: &KindInfo, globs: GlobMode) -> Option<Ownership> {
    let assign = rule.attr_assign(key)?;
    let kept_entries = kept_entries(&assign.rhs);
    let state = |merged: bool, selects: SelectMerge| {
        if is_kept(&assign.comments) {
            State::Kept(KeptBy::Attr)
        } else if !merged {
            State::Unmanaged
        } else if rule.should_keep() {
            State::Kept(KeptBy::Rule)
        } else {
            match verdict(assign, selects, globs.answered()) {
                Verdict::KeptAttr => State::Kept(KeptBy::Attr),
                Verdict::Unmergeable => State::Kept(KeptBy::Value),
                Verdict::Mergeable(_) | Verdict::Glob(_) if !kept_entries.is_empty() => {
                    State::Partial
                }
                Verdict::Mergeable(_) | Verdict::Glob(_) | Verdict::MarkedValue => State::Owned,
            }
        }
    };
    let merges = |attrs: &[String]| attrs.iter().any(|a| a == key);
    Some(Ownership {
        generate: state(merges(&info.mergeable), SelectMerge::Platforms),
        resolve: state(merges(&info.resolve), info.select_merge),
        kind_change: state(true, SelectMerge::Platforms),
        kept_entries,
    })
}

/// The merged value of an attribute: `Ok(None)` to delete it, `Err` with
/// the reason when the values cannot be merged. May drop no-op `# keep` comments from `dst`,
/// and in a migration run add one ([`GlobMode::Migrate`]). A generated
/// value merges as `selects` says, as Gazelle hands it to a `Merger` value;
/// without one, the existing value merges as platform strings. What happens
/// follows `dst`'s [`Verdict`], decided once here, except that a missing
/// generated value drops a scalar and a generated scalar replaces any value
/// that is neither kept nor marked. A generated `glob()` replaces an owned
/// list, its entries marked `# keep` staying unless the glob holds them
/// ([`with_kept_entries`]), and a value holding a glob merges as
/// [`merge_glob`] says. Messages go to `log`, prefixed with `filename`.
fn merge_attr_values(
    src: Option<&Expr>,
    dst: &mut AssignExpr,
    selects: SelectMerge,
    opts: MergeOptions,
    globs: Globs<'_>,
    filename: &str,
    log: &mut Vec<Note>,
) -> Result<Option<Expr>, Unmergeable> {
    let selects = if src.is_some() {
        selects
    } else {
        SelectMerge::Platforms
    };
    let parts = match verdict(dst, selects, globs.mode) {
        Verdict::KeptAttr => {
            if let Some(src) = src
                && is_scalar(src)
                && !is_kept(dst.rhs.comments())
                && are_scalars_and_equal(src, &dst.rhs)
                && opts.remove_noop_keep_comments
            {
                dst.comments = remove_keep(&dst.comments);
                return Ok(Some(src.clone()));
            }
            return Ok(Some(dst.rhs.clone()));
        }
        Verdict::MarkedValue => return Ok(None),
        Verdict::Glob(p) => {
            let (glob, list) = (p.glob.clone(), p.list.cloned());
            let p = GlobParts {
                glob: &glob,
                list: list.as_ref(),
                glob_first: p.glob_first,
            };
            return merge_glob(src, dst, p, selects, opts, globs, filename, log);
        }
        _ if src.is_none() && is_scalar(&dst.rhs) => return Ok(None),
        _ if src.is_some_and(is_scalar) => return Ok(src.cloned()),
        Verdict::Unmergeable => {
            return match selects {
                SelectMerge::Platforms => Err(shape(&dst.rhs, selects).err().unwrap_or_default()),
                SelectMerge::Any => Ok(Some(dst.rhs.clone())),
            };
        }
        Verdict::Mergeable(parts) => parts,
    };
    if let Some(src) = src.filter(|s| generated_glob(s).is_some()) {
        let (list, has_select) = match parts {
            Shape::Platforms(d) => (d.generic, d.os.or(d.arch).or(d.platform).is_some()),
            Shape::Any(d) => (d.generic, d.select.is_some()),
        };
        return match (has_select, selects) {
            (false, _) => Ok(Some(with_kept_entries(
                src.clone(),
                merge_list(None, list, opts),
                true,
                globs,
            ))),
            // Gazelle reads the generated `glob()` as a part it cannot match.
            (true, SelectMerge::Platforms) => Err(not_matched(
                "callee other than select or wrong number of args",
            )),
            (true, SelectMerge::Any) => Ok(Some(dst.rhs.clone())),
        };
    }
    match (src, parts) {
        (Some(src), Shape::Any(d)) => Ok(merge_any_select(src, d, &dst.rhs, opts)),
        (src, Shape::Platforms(d)) => {
            let s = match src {
                Some(s) => platform_parts(s)?,
                None => PlatformParts::default(),
            };
            Ok(make_platform_strings_expr(merge_platform_strings(
                s, d, opts,
            )?))
        }
        (None, Shape::Any(_)) => unreachable!("a merge without a generated value reads platforms"),
    }
}

/// `e` as a glob, when it is a `glob()` call with literal arguments, as
/// `generate.Glob` generates them.
fn generated_glob(e: &Expr) -> Option<Glob> {
    match e {
        Expr::Call(c) => Glob::from_call(c),
        _ => None,
    }
}

/// The merged value of `dst`, an existing value holding a glob whose parts
/// are `p`, and `src`, the generated value, as [`GlobMode`] says for
/// `globs.mode`, [`GlobMode::Generator`] or [`GlobMode::Migrate`]:
///
/// - a generated glob [the same](Glob::same) as the existing one keeps the
///   existing call as written, comments included; a different one replaces
///   it; either way the list part keeps only its entries marked `# keep`,
///   less those the glob holds ([`with_kept_entries`]), in the order the
///   parts had;
/// - a generated list, a scalar or no generated value drops the glob part,
///   and the list part (or nothing) merges with it as any list does;
/// - in a migration run, `dst` is marked `# keep` and stays as it is
///   unless the merge would leave its value as it is: a generated glob the
///   same as the existing one, beside a list whose every entry is marked
///   `# keep` and names no file the glob expands to.
///
/// When the glob part changes, the files the existing glob expands to that
/// the merged value does not hold are reported to `log`, so that a user can
/// claim the glob before a file drops out of the rule unseen.
#[allow(clippy::too_many_arguments)]
fn merge_glob(
    src: Option<&Expr>,
    dst: &mut AssignExpr,
    p: GlobParts<'_>,
    selects: SelectMerge,
    opts: MergeOptions,
    globs: Globs<'_>,
    filename: &str,
    log: &mut Vec<Note>,
) -> Result<Option<Expr>, Unmergeable> {
    let existing = Glob::from_call(p.glob);
    let generated = src.and_then(generated_glob);
    let same = matches!((&existing, &generated), (Some(e), Some(g)) if e.same(g));
    if globs.mode == GlobMode::Migrate {
        let entries = p.list.map_or(0, |l| l.list.len());
        let glob = Expr::Call(Box::new(p.glob.clone()));
        let stay = without_held(merge_list(None, p.list, opts), &glob, globs);
        if !same || stay.list.len() != entries {
            dst.comments.suffix.push(Comment::new("# keep"));
            return Ok(Some(dst.rhs.clone()));
        }
    }
    let merged = match src {
        Some(s) if generated.is_some() => {
            let glob = if same {
                Expr::Call(Box::new(p.glob.clone()))
            } else {
                s.clone()
            };
            Some(with_kept_entries(
                glob,
                merge_list(None, p.list, opts),
                p.glob_first,
                globs,
            ))
        }
        _ => {
            let mut rest = dst.clone();
            rest.rhs = Expr::List(Box::new(p.list.cloned().unwrap_or_default()));
            merge_attr_values(src, &mut rest, selects, opts, globs, filename, log)?
        }
    };
    if !same && let Some(tree) = globs.tree {
        report_lost_files(existing.as_ref(), merged.as_ref(), dst, tree, filename, log);
    }
    Ok(merged)
}

/// `glob`, a generated glob, plus `kept`, the entries marked `# keep` of the
/// existing value's list, after it, or before it unless `glob_first`. A
/// kept entry naming a file the glob expands to goes, since Bazel rejects a
/// label listed twice; an entry naming any other file, or a target, stays.
/// Without `globs.tree` no entry goes.
fn with_kept_entries(
    glob: Expr,
    kept: Option<ListExpr>,
    glob_first: bool,
    globs: Globs<'_>,
) -> Expr {
    let kept = without_held(kept, &glob, globs);
    if kept.list.is_empty() {
        return glob;
    }
    let list = Expr::List(Box::new(kept));
    let (x, y) = if glob_first {
        (glob, list)
    } else {
        (list, glob)
    };
    Expr::Binary(Box::new(BinaryExpr {
        comments: Comments::default(),
        x,
        op_start: Default::default(),
        op: "+".to_owned(),
        line_break: false,
        y,
    }))
}

/// `kept`, less its entries naming a file `glob` expands to in `globs.tree`;
/// without the tree, all of it.
fn without_held(kept: Option<ListExpr>, glob: &Expr, globs: Globs<'_>) -> ListExpr {
    let mut kept = kept.unwrap_or_default();
    if let (Some(tree), Some(g)) = (globs.tree, generated_glob(glob)) {
        kept.list.retain(|e| {
            !e.as_str()
                .and_then(|s| package_file(tree.pkg, s))
                .is_some_and(|f| tree.holds(&g, f))
        });
    }
    kept
}

/// How many lost files [`report_lost_files`] names before counting the rest.
const LOST_FILES_SHOWN: usize = 5;

/// Logs the files `existing`, the glob of `dst` that the merge replaces,
/// expands to in `tree` that `merged`, the merged value or `None` for a
/// removed attribute, does not hold. Nothing is logged when no file is lost,
/// or when what `merged` holds is unknown (a name or a call). A glob whose
/// arguments are not literals, which expands to unknown files, is reported
/// as such.
fn report_lost_files(
    existing: Option<&Glob>,
    merged: Option<&Expr>,
    dst: &AssignExpr,
    tree: &Tree<'_>,
    filename: &str,
    log: &mut Vec<Note>,
) {
    let key = dst.lhs.as_ident().unwrap_or_default();
    let at = position(filename, &dst.rhs);
    let fix = format!("mark {key} # keep to keep the glob");
    let Some(existing) = existing else {
        log.push(
            format!(
                "{at}: {key}: the merge changes a glob whose arguments are not literals, so files it matched may drop out; {fix}"
            )
            .into(),
        );
        return;
    };
    let held = match merged {
        Some(m) => match held_files(m, tree) {
            Some(h) => h,
            None => return,
        },
        None => BTreeSet::new(),
    };
    let lost: Vec<String> = tree
        .expand(existing)
        .into_iter()
        .filter(|f| !held.contains(f))
        .collect();
    if lost.is_empty() {
        return;
    }
    let mut named = lost[..lost.len().min(LOST_FILES_SHOWN)].join(", ");
    if lost.len() > LOST_FILES_SHOWN {
        named.push_str(&format!(" and {} more", lost.len() - LOST_FILES_SHOWN));
    }
    log.push(
        format!("{at}: {key}: the merge drops {named}, which this glob matched; {fix}").into(),
    );
}

/// The files of `tree`'s package that `e`, a merged value, holds: the
/// files its strings name (a label of another package names none), the
/// files its globs expand to, through `+`, parentheses and the branches of
/// a `select()`. `None` when a part holds unknown files: a name, another
/// call, a glob whose arguments are not literals, or a list entry that is
/// not a string.
fn held_files(e: &Expr, tree: &Tree<'_>) -> Option<BTreeSet<String>> {
    fn add(e: &Expr, tree: &Tree<'_>, out: &mut BTreeSet<String>) -> Option<()> {
        match e {
            Expr::String(_) => {
                if let Some(f) = e.as_str().and_then(|s| package_file(tree.pkg, s)) {
                    out.insert(f.to_owned());
                }
            }
            Expr::List(l) => l.list.iter().try_for_each(|x| add(x, tree, out))?,
            Expr::Paren(p) => add(&p.x, tree, out)?,
            Expr::Binary(b) if b.op == "+" => {
                add(&b.x, tree, out)?;
                add(&b.y, tree, out)?;
            }
            Expr::Call(c) if c.x.as_ident() == Some("select") => {
                for arg in &c.list {
                    let Expr::Dict(d) = arg else { return None };
                    for kv in &d.list {
                        let Expr::KeyValue(kv) = kv else { return None };
                        add(&kv.value, tree, out)?;
                    }
                }
            }
            Expr::Call(c) => out.extend(tree.expand(&Glob::from_call(c)?)),
            _ => return None,
        }
        Some(())
    }
    let mut out = BTreeSet::new();
    add(e, tree, &mut out)?;
    Some(out)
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

/// The parts of a [`PlatformStrings`], borrowed from the value.
#[derive(Debug, Clone, Copy, Default)]
struct PlatformParts<'a> {
    generic: Option<&'a ListExpr>,
    os: Option<&'a DictExpr>,
    arch: Option<&'a DictExpr>,
    platform: Option<&'a DictExpr>,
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

/// The parts of `expr`, split at each binary operator: one list, and
/// selects told apart by the platform their first key other than
/// `//conditions:default` names; a part of another kind is ignored. `Err`,
/// with Gazelle's reason, for a second list, a call other than a
/// one-argument `select` of a dict, a key that is not a string naming a
/// known platform, or a second select of one kind.
fn platform_parts(expr: &Expr) -> Result<PlatformParts<'_>, Unmergeable> {
    let mut ps = PlatformParts::default();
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
                    return Err(not_matched("multiple list expressions"));
                }
                ps.generic = Some(&**l);
            }
            Expr::Call(c) => {
                if c.x.as_ident() != Some("select") || c.list.len() != 1 {
                    return Err(not_matched(
                        "callee other than select or wrong number of args",
                    ));
                }
                let Expr::Dict(arg) = &c.list[0] else {
                    return Err(not_matched("select argument not dict"));
                };
                let mut which = None;
                for kv in &arg.list {
                    let key = match kv {
                        Expr::KeyValue(kv) => string_value(&kv.key),
                        _ => None,
                    };
                    let Some(k) = key else {
                        return Err(not_matched("dict keys are not all strings"));
                    };
                    if k == "//conditions:default" {
                        continue;
                    }
                    let key = Label::parse(&k).map_err(|_| {
                        not_matched(&format!("dict key is not label: {}", quoted(&k)))
                    })?;
                    which = Some(if known_os(&key.name) {
                        Which::Os
                    } else if known_arch(&key.name) {
                        Which::Arch
                    } else {
                        let parts: Vec<&str> = key.name.split('_').collect();
                        if parts.len() != 2 || !known_os(parts[0]) || !known_arch(parts[1]) {
                            return Err(not_matched(&format!(
                                "dict key contains unknown platform: {}",
                                quoted(&k)
                            )));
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
                    return Err(not_matched(
                        "multiple selects that are either os-specific, arch-specific, or platform-specific",
                    ));
                }
                *slot = Some(&**arg);
            }
            _ => {}
        }
    }
    Ok(ps)
}

/// Gazelle's `mergePlatformStringsExprs`.
fn merge_platform_strings(
    src: PlatformParts<'_>,
    dst: PlatformParts<'_>,
    opts: MergeOptions,
) -> Result<PlatformStrings, Unmergeable> {
    Ok(PlatformStrings {
        generic: merge_list(src.generic, dst.generic, opts),
        os: merge_dict(src.os, dst.os, opts)?,
        arch: merge_dict(src.arch, dst.arch, opts)?,
        platform: merge_dict(src.platform, dst.platform, opts)?,
    })
}

/// A list and one `select()` with keys of any kind, gazelle_cc's
/// `ccPlatformStringsExprs`, borrowed from the value.
#[derive(Debug, Clone, Copy, Default)]
struct AnySelect<'a> {
    generic: Option<&'a ListExpr>,
    select: Option<&'a DictExpr>,
}

/// `e` as a list plus one `select()`, combined with `+` in any order, each
/// optional: gazelle_cc's `parseCcPlatformStringsExprs`. `None` for any
/// other shape.
fn any_select(e: &Expr) -> Option<AnySelect<'_>> {
    fn add<'a>(e: &'a Expr, out: &mut AnySelect<'a>) -> Option<()> {
        match e {
            Expr::List(l) if out.generic.is_none() => out.generic = Some(&**l),
            Expr::Call(c)
                if out.select.is_none()
                    && c.x.as_ident() == Some("select")
                    && c.list.len() == 1 =>
            {
                let Expr::Dict(d) = &c.list[0] else {
                    return None;
                };
                out.select = Some(&**d);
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
/// select merged with `d`, the parts of the existing value `dst`, by
/// [`merge_list`] and [`merge_dict`]; `dst` as it is when the generated
/// value has another shape or the selects cannot merge, and `None` when
/// nothing is left.
fn merge_any_select(src: &Expr, d: AnySelect<'_>, dst: &Expr, opts: MergeOptions) -> Option<Expr> {
    let Some(s) = any_select(src) else {
        return Some(dst.clone());
    };
    let Ok(select) = merge_dict(s.select, d.select, opts) else {
        return Some(dst.clone());
    };
    make_platform_strings_expr(PlatformStrings {
        generic: merge_list(s.generic, d.generic, opts),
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
        let keep = is_kept(v.comments());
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
) -> Result<Option<DictExpr>, Unmergeable> {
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
    let mut entries: Vec<Entry> = dict_entries(dst)?
        .into_iter()
        .map(|(key, v)| Entry {
            key,
            dst: Some(v.clone()),
            src: None,
            merged: None,
        })
        .collect();
    for kv in &src.list {
        let (k, v) = dict_entry(kv)?;
        let v = v.clone();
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

/// A dict entry's string key and list value. Gazelle's reasons end in a
/// dump of the Go value, which the reason here leaves out.
fn dict_entry(e: &Expr) -> Result<(String, &ListExpr), Unmergeable> {
    let Expr::KeyValue(kv) = e else {
        return Err("dict entry was not a key-value pair".to_owned());
    };
    let k = string_value(&kv.key).ok_or("dict key was not string")?;
    let Expr::List(v) = &kv.value else {
        return Err("dict value was not list".to_owned());
    };
    Ok((k, v))
}

/// The entries of an existing select's dict, each a string key and a list,
/// the keys distinct; `Err` when they are not.
fn dict_entries(d: &DictExpr) -> Result<Vec<(String, &ListExpr)>, Unmergeable> {
    let mut out: Vec<(String, &ListExpr)> = Vec::with_capacity(d.list.len());
    for kv in &d.list {
        let (k, v) = dict_entry(kv)?;
        if out.iter().any(|(seen, _)| *seen == k) {
            return Err(format!(
                "dst dict contains more than one case named {}",
                quoted(&k)
            ));
        }
        out.push((k, v));
    }
    Ok(out)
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
    let ps = platform_parts(e).ok()?;
    let mut ls = ListSquasher::default();
    if let Some(g) = ps.generic
        && !ls.add_list(g)
    {
        return None;
    }
    for d in [ps.os, ps.arch, ps.platform].into_iter().flatten() {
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
            Some(a) if !is_kept(&a.comments) => {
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
    if is_kept(dst.comments()) || is_scalar(dst) {
        return Ok(Some(dst.clone()));
    }
    let x = platform_parts(src).map_err(drop)?;
    let y = platform_parts(dst).map_err(drop)?;
    let squashed = PlatformStrings {
        generic: squash_list(x.generic, y.generic)?,
        os: squash_dict(x.os, y.os)?,
        arch: squash_dict(x.arch, y.arch)?,
        platform: squash_dict(x.platform, y.platform)?,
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
    use orion_axl::ownership::Phase;
    use starlark_cst::{PrintOptions, Style};
    use std::path::Path;

    fn rules(src: &str) -> Vec<Rule> {
        File::from_data(Path::new("BUILD"), "", src.as_bytes().to_vec())
            .unwrap()
            .rules
    }

    fn merged(gen_src: &str, old_src: &str, mergeable: &[&str], opts: MergeOptions) -> String {
        merged_with(gen_src, old_src, mergeable, SelectMerge::Platforms, opts).0
    }

    /// The merged file and what the merge logged, then its errors.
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
        let errs = merge_rules(
            &src,
            &mut f.rules[0],
            &mergeable,
            selects,
            "BUILD",
            opts,
            Globs::default(),
            &mut log,
        );
        let log = log.into_iter().map(|n| n.text).chain(errs).collect();
        (String::from_utf8(f.format()).unwrap(), log)
    }

    /// `old`'s rule after merging `gen_src`'s into it for `srcs`, with
    /// globs owned as `mode` says over `tree`'s files, and the log, its
    /// temporary paths cut, then the errors.
    fn merged_globs(
        gen_src: &str,
        old: &str,
        mode: GlobMode,
        tree: Option<&Tree<'_>>,
    ) -> (String, Vec<String>) {
        let src = rules(gen_src).remove(0);
        let mut f = file(old);
        let mut log = Vec::new();
        let errs = merge_rules(
            &src,
            &mut f.rules[0],
            &["srcs".to_owned()],
            SelectMerge::Platforms,
            "BUILD",
            MergeOptions::default(),
            Globs { mode, tree },
            &mut log,
        );
        let log = log.into_iter().map(|n| n.text).chain(errs).collect();
        (String::from_utf8(f.format()).unwrap(), log)
    }

    /// A package `pkg` holding `a.txt`, `b.txt`, `c.md` and `sub/d.txt`,
    /// and the subpackage `pkg/inner` holding `e.txt`.
    fn glob_package() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for f in [
            "a.txt",
            "b.txt",
            "c.md",
            "sub/d.txt",
            "inner/BUILD",
            "inner/e.txt",
        ] {
            let p = d.path().join("pkg").join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        }
        d
    }

    #[test]
    fn a_generated_glob_replaces_an_owned_list_and_a_user_glob_stays() {
        let d = glob_package();
        let tree = Tree {
            root: d.path(),
            pkg: "pkg",
            ignored_dir: &|_| false,
        };
        let old = "x(\n    name = \"n\",\n    srcs = [\n        \"a.txt\",  # keep\n        \"//pkg:b.txt\",  # keep\n        \"inner/e.txt\",  # keep\n        \"missing.txt\",  # keep\n        \":gen\",  # keep\n        \"stale.txt\",\n    ],\n)\n";
        let generated = "x(name = \"n\", srcs = glob([\"**/*.txt\"]))";
        for mode in GLOB_MODES {
            let (got, log) = merged_globs(generated, old, mode, Some(&tree));
            assert!(log.is_empty(), "{log:?}");
            assert_eq!(
                got,
                "x(\n    name = \"n\",\n    srcs = glob([\"**/*.txt\"]) + [\n        \"inner/e.txt\",  # keep\n        \"missing.txt\",  # keep\n        \":gen\",  # keep\n    ],\n)\n",
                "{mode:?}: kept entries the glob holds go, as Bazel rejects a label listed twice"
            );
        }
        let (got, _) = merged_globs(generated, old, GlobMode::User, None);
        assert!(
            got.contains("\"a.txt\",  # keep"),
            "without the files nothing goes: {got}"
        );

        let user = "x(\n    name = \"n\",\n    srcs = glob([\"*.txt\"]),\n)\n";
        let (got, log) = merged_globs(generated, user, GlobMode::User, Some(&tree));
        assert_eq!(got, user);
        assert_eq!(
            log,
            [
                "BUILD:3.12-3.27: could not merge expression: expression could not be matched: callee other than select or wrong number of args"
            ]
        );
        let (src, mut dst) = (rules(generated).remove(0), file(user));
        let mut notes = Vec::new();
        let errs = merge_rules(
            &src,
            &mut dst.rules[0],
            &["srcs".to_owned()],
            SelectMerge::Platforms,
            "BUILD",
            MergeOptions {
                v1: true,
                ..MergeOptions::default()
            },
            Globs {
                mode: GlobMode::User,
                tree: Some(&tree),
            },
            &mut notes,
        );
        assert!(errs.is_empty());
        assert_eq!(notes[0].code, Some(failure::UNMERGEABLE_EXPRESSION));
        assert_eq!(notes[0].text, "BUILD:3.12-3.27: could not merge expression");
    }

    #[test]
    fn the_generator_owns_a_glob_no_keep_keeps() {
        let d = glob_package();
        let tree = Tree {
            root: d.path(),
            pkg: "pkg",
            ignored_dir: &|_| false,
        };
        let merge =
            |gen_src: &str, old: &str| merged_globs(gen_src, old, GlobMode::Generator, Some(&tree));
        let rule = |srcs: &str| format!("x(\n    name = \"n\",\n    srcs = {srcs},\n)\n");
        let glob_txt = "x(name = \"n\", srcs = glob([\"*.txt\"]))";

        let same = rule("glob([\n        \"b.txt\",  # second\n        \"a.txt\",\n    ])");
        let gen_same = "x(name = \"n\", srcs = glob([\"a.txt\", \"b.txt\"]))";
        assert_eq!(
            merge(gen_same, &same),
            (same.clone(), vec![]),
            "the same glob stays as written"
        );

        let (got, log) = merge(glob_txt, &rule("glob([\"**/*.txt\", \"*.md\"])"));
        assert_eq!(got, rule("glob([\"*.txt\"])"));
        assert_eq!(
            log,
            [
                "BUILD:3.12-3.38: srcs: the merge drops c.md, sub/d.txt, which this glob matched; mark srcs # keep to keep the glob"
            ],
            "a subpackage's files are no glob's"
        );

        let (got, log) = merge(
            "x(name = \"n\", srcs = [\"a.txt\", \"b.txt\"])",
            &rule("glob([\"*.txt\"]) + [\":gen\"]"),
        );
        assert_eq!(
            got,
            rule("[\n        \"a.txt\",\n        \"b.txt\",\n    ]")
        );
        assert!(log.is_empty(), "the list holds every file: {log:?}");

        for generated in [
            "x(name = \"n\", srcs = [])",
            "x(name = \"n\", srcs = [\"z.txt\"])",
        ] {
            let from_glob = merge(generated, &rule("glob([\"c.md\"])")).0;
            let from_list = merge(generated, &rule("[\"c.md\"]")).0;
            assert_eq!(
                from_glob, from_list,
                "an empty and a non-empty list alike: {generated}"
            );
        }

        let (got, log) = merge(
            "x(name = \"n\")",
            &rule("[\n        \"k\",  # keep\n    ] + glob([\"*.md\"])"),
        );
        assert_eq!(got, rule("[\n        \"k\",  # keep\n    ]"));
        assert_eq!(log.len(), 1, "{log:?}");

        let (got, _) = merge(
            "x(name = \"n\", srcs = glob([\"*.md\"]))",
            &rule("[\n        \"k\",  # keep\n    ] + glob([\"*.md\"])"),
        );
        assert_eq!(
            got,
            rule("[\n        \"k\",  # keep\n    ] + glob([\"*.md\"])"),
            "the parts keep their order"
        );

        let (got, log) = merge(glob_txt, &rule("glob([\"*.txt\"], allow_empty = True)"));
        assert_eq!(got, rule("glob([\"*.txt\"])"), "allow_empty differs");
        assert!(log.is_empty(), "{log:?}");

        let (got, log) = merge(glob_txt, &rule("glob(SRCS)"));
        assert_eq!(got, rule("glob([\"*.txt\"])"));
        assert_eq!(
            log,
            [
                "BUILD:3.12-3.22: srcs: the merge changes a glob whose arguments are not literals, so files it matched may drop out; mark srcs # keep to keep the glob"
            ]
        );

        let kept = "x(\n    name = \"n\",\n    srcs = glob([\"*.md\"]),  # keep\n)\n";
        assert_eq!(merge(glob_txt, kept).0, kept);
        let sel = rule("glob([\"*.md\"]) + select({\":c\": [\"x\"]})");
        let (got, log) = merge(glob_txt, &sel);
        assert_eq!(
            (got, log.len()),
            (sel, 1),
            "a glob plus a select cannot merge"
        );
    }

    #[test]
    fn a_migration_marks_every_glob_the_generator_would_change() {
        let merge = |gen_src: &str, old: &str| merged_globs(gen_src, old, GlobMode::Migrate, None);
        let rule = |srcs: &str| format!("x(\n    name = \"n\",\n    srcs = {srcs},\n)\n");
        let glob_md = rule("glob([\"*.md\"]) + [\"x\"]");
        let marked =
            "x(\n    name = \"n\",\n    srcs = glob([\"*.md\"]) + [\"x\"],  # keep\n)\n".to_owned();
        for generated in [
            "x(name = \"n\", srcs = glob([\"*.txt\"]))",
            "x(name = \"n\", srcs = glob([\"*.md\"], allow_empty = True))",
            "x(name = \"n\", srcs = [\"a.md\"])",
            "x(name = \"n\", srcs = [])",
            "x(name = \"n\", srcs = \"a.md\")",
            "x(name = \"n\")",
        ] {
            assert_eq!(
                merge(generated, &glob_md),
                (marked.clone(), vec![]),
                "{generated}"
            );
        }
        assert_eq!(
            merge("x(name = \"n\", srcs = glob([\"*.md\"]))", &glob_md),
            (marked.clone(), vec![]),
            "the same glob beside an unkept entry would lose it"
        );
        let same = "x(name = \"n\", srcs = glob([\"*.md\"]))";
        for unchanged in [
            rule("glob([\"*.md\"])"),
            "x(\n    name = \"n\",\n    srcs = [\n        \":gen\",  # keep\n    ] + glob([\"*.md\"]),\n)\n".to_owned(),
        ] {
            assert_eq!(
                merge(same, &unchanged),
                (unchanged.clone(), vec![]),
                "the merge leaves the value as it is"
            );
        }

        let d = glob_package();
        let tree = Tree {
            root: d.path(),
            pkg: "pkg",
            ignored_dir: &|_| false,
        };
        let held = "x(\n    name = \"n\",\n    srcs = glob([\"*.txt\"]) + [\n        \"a.txt\",  # keep\n    ],\n)\n";
        let (got, _) = merged_globs(
            "x(name = \"n\", srcs = glob([\"*.txt\"]))",
            held,
            GlobMode::Migrate,
            Some(&tree),
        );
        assert!(
            got.contains("],  # keep\n"),
            "a kept entry the same glob holds would go: {got}"
        );
        let user = "x(\n    name = \"n\",\n    srcs = glob([\"*.md\"]),  # keep\n)\n";
        assert_eq!(
            merge("x(name = \"n\")", user).0,
            user,
            "a kept glob gets no second mark"
        );
    }

    /// An existing value the merge cannot merge stays, and the error gives
    /// Gazelle's reason; each of a rule's attributes gives its own error.
    #[test]
    fn unmergeable_values_give_gazelles_reasons() {
        let gen_src = "x(name = \"n\", srcs = [\"a\"], deps = [\"b\"])";
        for (value, reason) in [
            (
                "[\"a\"] + [\"b\"]",
                "expression could not be matched: multiple list expressions",
            ),
            (
                "f([\"a\"])",
                "expression could not be matched: callee other than select or wrong number of args",
            ),
            (
                "select(d)",
                "expression could not be matched: select argument not dict",
            ),
            (
                "select({1: []})",
                "expression could not be matched: dict keys are not all strings",
            ),
            (
                "select({\"//a:b:c\": []})",
                "expression could not be matched: dict key is not label: \"//a:b:c\"",
            ),
            (
                "select({\"@io_bazel_rules_go//go/platform:plan10\": []})",
                "expression could not be matched: dict key contains unknown platform: \"@io_bazel_rules_go//go/platform:plan10\"",
            ),
            (
                "select({\"@io_bazel_rules_go//go/platform:linux\": []}) + select({\"@io_bazel_rules_go//go/platform:darwin\": []})",
                "expression could not be matched: multiple selects that are either os-specific, arch-specific, or platform-specific",
            ),
            (
                "select({\"@io_bazel_rules_go//go/platform:linux\": x})",
                "dict value was not list",
            ),
            (
                "select({\"@io_bazel_rules_go//go/platform:linux\": [], \"@io_bazel_rules_go//go/platform:linux\": []})",
                "dst dict contains more than one case named \"@io_bazel_rules_go//go/platform:linux\"",
            ),
        ] {
            let old = format!("x(\n    name = \"n\",\n    srcs = {value},\n)\n");
            let (got, errs) = merged_with(
                "x(name = \"n\", srcs = [\"a\"])",
                &old,
                &["srcs"],
                SelectMerge::Platforms,
                MergeOptions::default(),
            );
            let unchanged = file(&old).format();
            assert_eq!(got.as_bytes(), unchanged, "{value}");
            assert_eq!(errs.len(), 1, "{value}");
            assert!(
                errs[0].ends_with(&format!(": could not merge expression: {reason}")),
                "{value}: {}",
                errs[0]
            );
        }
        let old = "x(\n    name = \"n\",\n    srcs = f(),\n    deps = g(),\n)\n";
        let (_, errs) = merged_with(
            gen_src,
            old,
            &["srcs", "deps"],
            SelectMerge::Platforms,
            MergeOptions::default(),
        );
        let reason =
            "expression could not be matched: callee other than select or wrong number of args";
        assert_eq!(
            errs,
            [
                format!("BUILD:4.12-4.15: could not merge expression: {reason}"),
                format!("BUILD:3.12-3.15: could not merge expression: {reason}"),
            ]
        );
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
                    remove_noop_keep_comments: true,
                    ..MergeOptions::default()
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

    /// Every value form the ownership query reads, one assignment each, its
    /// attribute named `ATTR`: each `# keep` position, then each shape.
    const FORMS: &[(&str, &str)] = &[
        ("line", "# keep\n    ATTR = [\"a\"],"),
        ("suffix", "ATTR = [\n        \"a\",\n    ],  # keep"),
        ("glob_keep", "ATTR = glob([\"*.ts\"]),  # keep"),
        ("scalar_keep", "ATTR = \"a\",  # keep: reason"),
        (
            "open",
            "ATTR = [  # keep\n        \"a\",\n        \"b\",\n    ],",
        ),
        (
            "entries",
            "ATTR = [\n        \"a\",\n        \"b\",  # keep\n        \"c\",  # keep: reason\n        # keep\n        \"d\",\n        EXTRA,  # keep\n        EXTRA[0],  # keep\n        \":lbl\",  # keep\n        \"e\",  # keeper\n        \"f\",  # keep it\n    ],",
        ),
        (
            "marked",
            "ATTR =\n        # keep\n        [\n            \"a\",  # keep\n        ],",
        ),
        ("glob", "ATTR = glob([\"*.ts\"]),"),
        (
            "glob_open",
            "ATTR = glob(  # keep\n        [\"*.ts\"],\n    ),",
        ),
        ("sel_cfg", "ATTR = select({\":cfg\": [\"a\"]}),"),
        (
            "sel_cfg_keep",
            "ATTR = [\"a\"] + select({\n        \":cfg\": [\n            \"b\",  # keep\n            \"c\",\n        ],\n        \"//conditions:default\": [],\n    }),",
        ),
        (
            "sel_dup",
            "ATTR = select({\n        \"@io_bazel_rules_go//go/platform:linux\": [\"a\"],\n        \"@io_bazel_rules_go//go/platform:linux\": [\"b\"],\n    }),",
        ),
        ("list_glob", "ATTR = [\"a\"] + glob([\"*.ts\"]),"),
        (
            "glob_kept_entry",
            "ATTR = glob([\"*.ts\"]) + [\n        \"k\",  # keep\n        \"u\",\n    ],",
        ),
        (
            "glob_sel",
            "ATTR = glob([\"*.ts\"]) + select({\":cfg\": [\"b\"]}),",
        ),
        ("list_sel", "ATTR = [\"a\"] + select({\":cfg\": [\"b\"]}),"),
        (
            "sel_platform",
            "ATTR = [\"a\"] + select({\n        \"@io_bazel_rules_go//go/platform:linux\": [\n            \"b\",  # keep\n            \"c\",\n        ],\n        \"//conditions:default\": [],\n    }),",
        ),
        (
            "sel_os_arch",
            "ATTR = select({\"@io_bazel_rules_go//go/platform:linux\": [\"a\"]}) + select({\"@io_bazel_rules_go//go/platform:amd64\": [\"b\"]}),",
        ),
        (
            "sel_default",
            "ATTR = select({\"//conditions:default\": [\"a\"]}),",
        ),
        ("two_lists", "ATTR = [\"a\"] + [\"b\"],"),
        ("name_value", "ATTR = SRCS,"),
        ("list_name", "ATTR = [\"a\"] + SRCS,"),
        (
            "list_name_keep",
            "ATTR = [\n        \"a\",\n        \"b\",  # keep\n    ] + SRCS,",
        ),
        ("scalar", "ATTR = \"a\","),
        ("number", "ATTR = 1,"),
        ("none", "ATTR = None,"),
        ("call", "ATTR = foo(),"),
        ("dict", "ATTR = {\"a\": [\"b\"]},"),
        ("plain", "ATTR = [\n        \"a\",\n        \"b\",\n    ],"),
    ];

    /// Every [`GlobMode`].
    const GLOB_MODES: [GlobMode; 3] = [GlobMode::User, GlobMode::Generator, GlobMode::Migrate];

    /// A rule of kind `kind` holding `form` as attribute `attr`, marked
    /// `# keep` when `keep`.
    fn form_rule(kind: &str, attr: &str, form: &str, keep: bool) -> Rule {
        let mark = if keep { "# keep\n" } else { "" };
        let form = form.replace("ATTR", attr);
        rules(&format!(
            "{mark}{kind}(\n    name = \"n\",\n    {form}\n)\n"
        ))
        .remove(0)
    }

    /// The rules the keep-position tests read: every keep position of a
    /// rule, and every form as an attribute of its own name.
    fn ownership_rule(name: &str) -> Rule {
        let forms: String = FORMS
            .iter()
            .map(|(n, f)| format!("    {}\n", f.replace("ATTR", n)))
            .collect();
        let src = format!(
            r#"# keep
x(name = "rule_above", srcs = ["a"])

x(name = "rule_suffix", srcs = ["a"])  # keep

x(  # keep
    name = "rule_open",
    srcs = ["a"],
)

# keep
x(
    name = "rule_and_attr",
    srcs = ["a"],  # keep
    glob = glob(["*.ts"]),
    entries = [
        "a",
        "b",  # keep
    ],
)

x(
    name = "attrs",
{forms})
"#
        );
        rules(&src).into_iter().find(|r| r.name() == name).unwrap()
    }

    /// A kind whose merge before resolution merges every attribute of `r`
    /// but `name`.
    fn merging_all(r: &Rule) -> KindInfo {
        KindInfo {
            mergeable: r.attr_names().into_iter().filter(|k| k != "name").collect(),
            ..KindInfo::default()
        }
    }

    /// `e` as source, without its comments.
    fn bare(e: &Expr) -> String {
        let mut e = e.clone();
        *e.comments_mut() = Comments::default();
        starlark_cst::print_expr(&e, &PrintOptions::new(Style::Default))
    }

    /// `(state before resolution, kept entries as source)` of `rule`'s
    /// attribute `key`, for a kind that merges every attribute then.
    fn owner(rule: &Rule, key: &str) -> (State, Vec<String>) {
        let o = rule
            .ownership(key, &merging_all(rule), GlobMode::User)
            .unwrap();
        (
            o.generate,
            o.kept_entries.iter().map(|e| bare(e.expr())).collect(),
        )
    }

    #[test]
    fn ownership_reads_every_keep_position() {
        use KeptBy::*;
        use State::*;
        let none: Vec<String> = Vec::new();
        let kept = |state: State| (state, none.clone());

        for name in ["rule_above", "rule_suffix"] {
            let r = ownership_rule(name);
            assert!(r.should_keep(), "{name}");
            assert_eq!(owner(&r, "srcs"), kept(Kept(Rule)), "{name}");
        }

        let r = ownership_rule("rule_open");
        assert!(
            !r.should_keep(),
            "a keep after `(` marks the first argument"
        );
        assert_eq!(owner(&r, "name"), kept(Kept(Attr)));
        assert_eq!(owner(&r, "srcs"), kept(Owned));

        let r = ownership_rule("rule_and_attr");
        assert_eq!(
            owner(&r, "srcs"),
            kept(Kept(Attr)),
            "the attribute's own mark shows"
        );
        assert_eq!(owner(&r, "glob"), kept(Kept(Rule)));
        assert_eq!(owner(&r, "entries"), (Kept(Rule), vec!["\"b\"".into()]));

        let r = ownership_rule("attrs");
        assert!(
            r.ownership("missing", &merging_all(&r), GlobMode::User)
                .is_none()
        );
        for key in ["line", "suffix", "glob_keep", "scalar_keep"] {
            assert_eq!(owner(&r, key), kept(Kept(Attr)), "{key}");
        }
        assert_eq!(
            owner(&r, "open"),
            (Partial, vec!["\"a\"".into()]),
            "a keep after `[` marks the first entry only"
        );
        assert_eq!(
            owner(&r, "entries"),
            (
                Partial,
                ["\"b\"", "\"c\"", "\"d\"", "EXTRA", "EXTRA[0]", "\":lbl\""]
                    .map(String::from)
                    .to_vec()
            )
        );
        assert_eq!(
            owner(&r, "marked"),
            (Owned, vec!["\"a\"".into()]),
            "a mark on the value itself keeps nothing"
        );
        assert_eq!(owner(&r, "sel_platform"), (Partial, vec!["\"b\"".into()]));
    }

    #[test]
    fn ownership_reads_every_value_form() {
        use KeptBy::*;
        use State::*;
        let r = ownership_rule("attrs");
        for key in [
            "glob",
            "glob_open",
            "sel_cfg",
            "sel_dup",
            "list_glob",
            "glob_kept_entry",
            "glob_sel",
            "list_sel",
            "two_lists",
            "call",
        ] {
            assert_eq!(owner(&r, key).0, Kept(Value), "{key}");
        }
        assert_eq!(owner(&r, "sel_cfg_keep").0, Kept(Value));
        for key in [
            "sel_os_arch",
            "sel_default",
            "name_value",
            "list_name",
            "scalar",
            "number",
            "none",
            "dict",
            "plain",
        ] {
            assert_eq!(owner(&r, key), (Owned, vec![]), "{key}");
        }
        assert_eq!(owner(&r, "list_name_keep").0, Partial);
        let r = ownership_rule("rule_above");
        assert_eq!(
            r.ownership("srcs", &merging_all(&r), GlobMode::User)
                .unwrap(),
            Ownership {
                generate: Kept(Rule),
                resolve: Unmanaged,
                kind_change: Kept(Rule),
                kept_entries: vec![]
            }
        );
    }

    /// Each phase answers for its own merge: an attribute the kind does not
    /// merge then is unmanaged, and a resolve attribute's value is judged
    /// as the kind's `select_merge` reads it.
    #[test]
    fn ownership_follows_the_kind_and_the_phase() {
        use KeptBy::*;
        use State::*;
        let js_library = KindInfo {
            mergeable: vec!["srcs".into()],
            resolve: vec!["deps".into()],
            ..KindInfo::default()
        };
        let r = form_rule("js_library", "assets", "ATTR = [\"x.png\"],", false);
        let o = r.ownership("assets", &js_library, GlobMode::User).unwrap();
        assert_eq!((o.generate, o.resolve), (Unmanaged, Unmanaged));
        let r = form_rule("js_library", "assets", FORMS[0].1, true);
        let o = r.ownership("assets", &js_library, GlobMode::User).unwrap();
        assert_eq!(
            (o.generate, o.resolve),
            (Kept(Attr), Kept(Attr)),
            "the attribute's own mark is never hidden"
        );
        let r = form_rule("js_library", "srcs", "ATTR = [\"a.js\"],", true);
        let o = r.ownership("srcs", &js_library, GlobMode::User).unwrap();
        assert_eq!((o.generate, o.resolve), (Kept(Rule), Unmanaged));

        let cc_library = KindInfo {
            mergeable: vec!["srcs".into()],
            resolve: vec!["deps".into()],
            select_merge: SelectMerge::Any,
            ..KindInfo::default()
        };
        let r = form_rule(
            "cc_library",
            "deps",
            "ATTR = select({\":cfg\": [\"//a\"]}),",
            false,
        );
        let o = r.ownership("deps", &cc_library, GlobMode::User).unwrap();
        assert_eq!((o.generate, o.resolve), (Unmanaged, Owned));
        let platforms = KindInfo {
            select_merge: SelectMerge::Platforms,
            ..cc_library.clone()
        };
        assert_eq!(
            r.ownership("deps", &platforms, GlobMode::User)
                .unwrap()
                .resolve,
            Kept(Value)
        );
        let r = form_rule("cc_library", "deps", "ATTR = [\"//a\"] + SRCS,", false);
        assert_eq!(
            r.ownership("deps", &cc_library, GlobMode::User)
                .unwrap()
                .resolve,
            Kept(Value)
        );
        assert_eq!(
            r.ownership("deps", &platforms, GlobMode::User)
                .unwrap()
                .resolve,
            Owned
        );
    }

    /// `orion/`, read when the test runs: cargo sets `CARGO_MANIFEST_DIR`,
    /// and a Bazel-run test starts at the root of its runfiles.
    fn orion_dir() -> std::path::PathBuf {
        match std::env::var_os("CARGO_MANIFEST_DIR") {
            Some(dir) => Path::new(&dir).join("../../orion"),
            None => std::env::current_dir().unwrap().join("orion"),
        }
    }

    /// Every kind the extensions declare, and the generic kinds, by name.
    fn extension_kinds() -> Vec<(String, KindInfo)> {
        let refs: Vec<orion_axl::ExtensionRef> = [
            "buf",
            "bzl",
            "cc",
            "go",
            "js",
            "kotlin",
            "proto",
            "python",
            "visibility",
        ]
        .iter()
        .map(|ext| orion_axl::ExtensionRef {
            module: "test".into(),
            root: orion_dir().join("extensions").join(ext),
            file: format!("{ext}.axl").into(),
            symbols: vec![ext.to_string()],
        })
        .collect();
        let mut kinds: Vec<(String, KindInfo)> = ["alias", "filegroup"]
            .map(|k| (k.to_owned(), crate::rule::generic_kind(k).unwrap()))
            .to_vec();
        for lang in orion_axl::load(&refs).unwrap().languages {
            for k in &lang.spec.kinds {
                kinds.push((k.name.clone(), crate::language::kind_info(k).unwrap()));
            }
        }
        assert!(kinds.len() > 30, "{}", kinds.len());
        kinds
    }

    /// Each phase's merge does what the ownership query says: for every
    /// kind the extensions declare, under each `select_merge` mode, for each
    /// attribute the kind merges and one it does not, every value form, on
    /// a rule marked `# keep` or not, in every [`GlobMode`], with a
    /// generated list and with none; and the kind-change step's answer is
    /// what the merge before resolution does with the attribute alone and
    /// no generated value. A migration run's answer is the user's, and its
    /// merge keeps every glob a generated list or no generated value would
    /// change.
    #[test]
    fn the_merge_agrees_with_the_ownership_query() {
        let show = |e: Option<&Expr>| {
            e.map(|e| starlark_cst::print_expr(e, &PrintOptions::new(Style::Default)))
        };
        let entries = |e: &Expr| -> Vec<String> {
            let mut out = Vec::new();
            entry_lists(e, &mut out);
            out.iter().flat_map(|l| &l.list).map(bare).collect()
        };
        let mut checked = 0;
        for (kind, base) in extension_kinds() {
            for selects in [SelectMerge::Platforms, SelectMerge::Any] {
                let info = KindInfo {
                    select_merge: selects,
                    ..base.clone()
                };
                let platforms = KindInfo {
                    select_merge: SelectMerge::Platforms,
                    ..base.clone()
                };
                let mut attrs: Vec<&str> = info
                    .mergeable
                    .iter()
                    .chain(&info.resolve)
                    .map(String::as_str)
                    .chain(["unmanaged"])
                    .filter(|a| *a != "name")
                    .collect();
                attrs.sort();
                attrs.dedup();
                for attr in attrs {
                    let with = rules(&format!("{kind}(name = \"n\", {attr} = [\"g\"])")).remove(0);
                    let without = rules(&format!("{kind}(name = \"n\")")).remove(0);
                    for (form_name, form) in FORMS {
                        let keeps = [false, true].into_iter();
                        for (keep, globs) in keeps.flat_map(|k| GLOB_MODES.map(|g| (k, g))) {
                            let old = form_rule(&kind, attr, form, keep);
                            let o = old.ownership(attr, &info, globs).unwrap();
                            let kept: Vec<String> =
                                o.kept_entries.iter().map(|e| bare(e.expr())).collect();
                            let assign = old.attr_assign(attr).unwrap();
                            let marked_value =
                                !is_kept(&assign.comments) && is_kept(assign.rhs.comments());
                            let alone = vec![attr.to_owned()];
                            for phase in [Phase::Generate, Phase::Resolve, Phase::KindChange] {
                                let (merged, phase_selects) = match phase {
                                    Phase::Generate => (&info.mergeable, SelectMerge::Platforms),
                                    Phase::Resolve => (&info.resolve, info.select_merge),
                                    Phase::KindChange => (&alone, SelectMerge::Platforms),
                                };
                                for (generated, src) in [(true, &with), (false, &without)] {
                                    if phase == Phase::KindChange && generated {
                                        continue;
                                    }
                                    let state = if generated {
                                        o.state(phase)
                                    } else {
                                        old.ownership(attr, &platforms, globs).unwrap().state(phase)
                                    };
                                    let mut dst = old.clone();
                                    merge_rules(
                                        src,
                                        &mut dst,
                                        merged,
                                        phase_selects,
                                        "BUILD",
                                        MergeOptions::default(),
                                        Globs {
                                            mode: globs,
                                            tree: None,
                                        },
                                        &mut Vec::new(),
                                    );
                                    let before = show(old.attr(attr));
                                    let after = show(dst.attr(attr));
                                    let what = format!(
                                        "{kind} ({selects:?}).{attr} = {form_name}, rule keep: {keep}, {globs:?}, {phase:?}, generated: {generated}, {state:?}"
                                    );
                                    checked += 1;
                                    match state {
                                        State::Kept(_) | State::Unmanaged => {
                                            assert_eq!(after, before, "{what}")
                                        }
                                        State::Owned if marked_value => {
                                            assert_eq!(after, None, "{what}")
                                        }
                                        State::Owned => assert_eq!(
                                            after,
                                            generated.then(|| "[\"g\"]".to_string()),
                                            "{what}"
                                        ),
                                        State::Partial => {
                                            let got = entries(
                                                dst.attr(attr).expect("kept entries remain"),
                                            );
                                            for k in &kept {
                                                assert!(
                                                    got.contains(k),
                                                    "{what}: {k} gone from {got:?}"
                                                );
                                            }
                                            for e in entries(old.attr(attr).unwrap()) {
                                                if !kept.contains(&e) {
                                                    assert!(
                                                        !got.contains(&e),
                                                        "{what}: {e} survived in {got:?}"
                                                    );
                                                }
                                            }
                                            assert_eq!(
                                                got.contains(&"\"g\"".to_string()),
                                                generated,
                                                "{what}"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(checked > 10000, "{checked}");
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
