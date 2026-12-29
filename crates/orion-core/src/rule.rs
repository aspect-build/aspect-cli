//! Editing BUILD files rule by rule: a port of Gazelle's `rule` package on top
//! of `starlark-cst`.
//!
//! A [`File`] is a parsed BUILD file seen as its statements, with the `load`
//! statements as [`Load`]s and the rule-like calls (a call of a name or a
//! dotted name) as [`Rule`]s. Edits go to the loads and rules; [`File::sync`]
//! writes them back into the statement list, inserting, deleting and
//! re-printing what changed, and [`File::format`] syncs and formats the file
//! as `build.Format` does.
//!
//! Gazelle's rule layer relies on shared pointers into the syntax tree. Here
//! each rule and load owns its expression, and the file's statement list holds
//! [`Slot`]s naming them, so [`File::sync`] reproduces Gazelle's statement
//! bookkeeping (indices, insertions before a given statement, deletions by
//! index) without aliasing. A rule that was never changed keeps its arguments
//! in their original order; a changed rule is re-printed with its keyword
//! arguments sorted by `tables.NamePriority`, then name, and its `deps` and
//! `srcs` lists sorted as buildifier sorts labels.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bazel_starlark::{BazelFile, FileType, IntoProfile, Profile};
use orion_axl::AttrValue;
use orion_axl::ownership::{Ownership, is_kept};
use orion_axl::values::{SelectMerge, Symbol};
use starlark_cst::{
    AssignExpr, BinaryExpr, CallExpr, Comment, Comments, DictExpr, DotExpr, Expr, KeyValueExpr,
    ListExpr, LiteralExpr, LoadStmt, LoadSymbol, StringExpr,
};

use crate::directive::{self, Directive};
use crate::label::Label;

/// How merging treats a rule kind: Gazelle's `rule.KindInfo`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KindInfo {
    pub name: String,
    /// The `.bzl` file the kind is loaded from, by module name; `None` for a
    /// native rule.
    pub loaded_from: Option<Label>,
    /// Whether the one existing rule of the kind matches whatever its name.
    pub match_any: bool,
    /// Attributes whose equal values make rules match, in order.
    pub match_attrs: Vec<String>,
    /// Attributes that keep a rule from being deleted as empty, Gazelle's
    /// `NonEmptyAttrs`: `None` (nil) when the kind declares none, and the
    /// generic kinds' are used, so a rule of any other kind is never empty;
    /// `Some` of an empty list makes every rule of the kind empty.
    pub non_empty: Option<Vec<String>>,
    /// Attributes whose generated labels are renamed when the rules they name
    /// match existing rules of another name.
    pub substitute: Vec<String>,
    /// Attributes merged before resolution.
    pub mergeable: Vec<String>,
    /// Attributes merged after resolution.
    pub resolve: Vec<String>,
    /// How the resolved value of a resolve attribute with a `select()`
    /// merges into the existing one.
    pub select_merge: SelectMerge,
    /// Whether a `map_kind` key may qualify the kind, `<kind>:<qualifier>`
    /// (see [`crate::config::MappedKind`]).
    pub qualified_map_kind: bool,
}

impl KindInfo {
    /// Whether the merge merges attribute `key` of the kind, before or
    /// after resolution.
    pub fn merges(&self, key: &str) -> bool {
        self.mergeable.iter().chain(&self.resolve).any(|a| a == key)
    }
}

/// The kinds of native rules no language owns, as Gazelle's `GenericKinds`.
pub fn generic_kind(kind: &str) -> Option<KindInfo> {
    let attrs = match kind {
        "alias" => "actual",
        "filegroup" => "srcs",
        _ => return None,
    };
    Some(KindInfo {
        non_empty: Some(vec![attrs.to_owned()]),
        mergeable: vec![attrs.to_owned()],
        ..KindInfo::default()
    })
}

/// What the core keeps about a rule besides its syntax: Gazelle's private
/// attributes. What its language generated it with is shared: a merge gives
/// the file's rule a copy of the generated rule's private attributes, and a
/// run keeps both.
#[derive(Debug, Clone, Default)]
pub struct Private {
    /// The language that generated the rule, by index in the run's languages.
    pub lang: Option<usize>,
    /// The kind info the merge uses for the rule: its language's, or for a
    /// `ctx.targets.remove` mark the info aspect-gazelle's merge used
    /// (`declared_only`).
    pub kind: Option<Arc<KindInfo>>,
    /// For an empty rule whose kind is an `alias_kind` wrapper, the kind
    /// info of the kind it wraps, which decides whether a rule of the
    /// wrapper's kind it empties is left empty, as in Gazelle's merge
    /// ([`crate::merger::merge_file`]).
    pub wrapped_kind: Option<Arc<KindInfo>>,
    /// Where to insert the rule when it matches no existing rule.
    pub insert_at: Option<usize>,
    /// Whether an existing rule of the same name and another kind takes this
    /// rule's kind before the merge (see [`crate::kind_change`]).
    pub change_kind: bool,
    /// Attributes this rule's kind lacks, which an existing rule of the same
    /// name loses before the merge (see [`crate::kind_change`]).
    pub lacks: Vec<String>,
    /// The `map_kind` key the rule is renamed by in place of its kind, such
    /// as `ts_project:{dirname}_tests`: given by its language, or taken by
    /// an existing rule whose kind the kind-change step changed to such a
    /// rule's.
    pub map_kind_key: Option<String>,
    /// Whether the rule is a `ctx.targets.remove` mark, whose kind info the
    /// merge takes from the run's declarations only (see
    /// `orion_axl::generate::Empty`).
    pub declared_only: bool,
    /// What the rule provides to the index.
    pub provides: Arc<[Symbol]>,
    /// For each file a symbol of `provides` names, the attributes the
    /// generated rule lists it in, which decide whether the merged rule still
    /// provides it (see [`crate::provides`]).
    pub file_attrs: Arc<BTreeMap<String, Vec<String>>>,
    /// Attributes holding `generate.Import` placeholders, set when the rule is
    /// resolved.
    pub pending: Vec<(String, AttrValue)>,
    /// The private data its language generated it with, which other
    /// languages and its `resolve` read and the BUILD file never shows.
    pub data: Arc<[(String, AttrValue)]>,
}

/// An entry of a rule's call arguments in their original order.
#[derive(Debug, Clone)]
enum Arg {
    /// The positional argument at this index of [`Rule::args`].
    Positional(usize),
    /// The keyword argument of this name in [`Rule::attrs`].
    Keyword(String),
    /// A keyword argument that a later one of the same name shadows.
    Shadowed(Expr),
}

#[derive(Debug, Clone, Default)]
struct StmtState {
    index: usize,
    deleted: bool,
    inserted: bool,
    updated: bool,
    /// Comment tokens to set before the statement, when `comments_updated`.
    comments: Vec<String>,
    comments_updated: bool,
}

/// A rule: a call statement of a name such as `go_library` or a dotted name
/// such as `selects.config_setting_group`.
#[derive(Debug, Clone)]
pub struct Rule {
    id: u64,
    st: StmtState,
    /// The call, with an empty argument list; the arguments are `args` and
    /// `attrs`, put back in the order `layout` gives.
    call: CallExpr,
    kind: String,
    args: Vec<Expr>,
    attrs: BTreeMap<String, AssignExpr>,
    layout: Vec<Arg>,
    sorted_attrs: Vec<&'static str>,
    pub private: Private,
}

/// A `load` statement.
#[derive(Debug, Clone)]
pub struct Load {
    id: u64,
    st: StmtState,
    stmt: LoadStmt,
    name: String,
    /// Loaded symbols by the name they bind, with the name they load.
    symbols: BTreeMap<String, (LoadSymbol, LoadSymbol)>,
}

/// A statement of a [`File`].
#[derive(Debug, Clone)]
enum Slot {
    Other(Expr),
    Rule(u64),
    Load(u64),
}

/// A BUILD file being edited.
#[derive(Debug, Clone)]
pub struct File {
    /// The file system path.
    pub path: PathBuf,
    /// The package, relative to the repository root.
    pub pkg: String,
    /// The directives among its top-level comments, in order.
    pub directives: Vec<Directive>,
    /// The content on disk, or `None` for a file that does not exist yet.
    pub content: Option<Vec<u8>>,
    /// The formatting profile whose parser read the file and whose formatter
    /// prints it.
    pub profile: Arc<Profile>,
    pub loads: Vec<Load>,
    pub rules: Vec<Rule>,
    /// Whether [`File::sync`] keeps the directive comments of a statement it
    /// deletes, as Gazelle v2 does from 2.0.0-beta.3 on; aspect-gazelle's
    /// Gazelle v1 core drops them with the statement.
    pub keep_deleted_directives: bool,
    comments: Comments,
    slots: Vec<Slot>,
    next_id: u64,
}

/// A comment block of the directives among `comments`' comments before and
/// after their statement, as Gazelle's `directiveCommentBlock` keeps them;
/// None when there are none.
fn directive_block(comments: &Comments) -> Option<Expr> {
    let directives: Vec<Comment> = comments
        .before
        .iter()
        .chain(&comments.after)
        .filter(|c| directive::parse_comment(&c.token).is_some())
        .cloned()
        .collect();
    if directives.is_empty() {
        return None;
    }
    // The parser keeps the comments of a standalone block after it.
    Some(Expr::CommentBlock(Box::new(starlark_cst::CommentBlock {
        comments: Comments::new(Vec::new(), Vec::new(), directives),
        start: Default::default(),
    })))
}

/// The sort priority of an attribute name, as Gazelle's rule sync reads it from
/// the `tables.NamePriority` of the buildtools it vendors (the Gazelle v2
/// reference's profile; every synced commit has the same table).
pub fn name_priority(name: &str) -> i64 {
    let profile = bazel_starlark::profiles::for_buildtools(bazel_starlark::Buildtools::default());
    profile.tables.name_priority.get(name).copied().unwrap_or(0)
}

fn attr_order(a: &str, b: &str) -> std::cmp::Ordering {
    name_priority(a)
        .cmp(&name_priority(b))
        .then_with(|| a.cmp(b))
}

/// The expression for a kind name: an identifier, or a chain of dotted names.
fn kind_expr(kind: &str) -> Expr {
    let mut parts = kind.split('.');
    let mut x = Expr::ident(parts.next().unwrap_or_default());
    for name in parts {
        x = Expr::Dot(Box::new(DotExpr {
            comments: Comments::default(),
            x,
            dot: Default::default(),
            name_pos: Default::default(),
            name: name.to_owned(),
        }));
    }
    x
}

/// The expression for a plain attribute value, as Gazelle's `ExprFromValue`:
/// strings, `True` and `False`, integers, lists, and dicts with sorted keys
/// whose list values print one entry per line. A select is Gazelle's
/// `SelectStringListValue`: its keys sorted with `//conditions:default`
/// last, its dict and each non-empty list of another key one entry per line.
/// A concatenation joins its parts with `+`, a first part that is a list
/// printed one entry per line, as Gazelle's `PlatformStrings` prints. A glob
/// is `glob(patterns)`, with `exclude = [...]` when it has exclusions and
/// `allow_empty = True` when it allows that, each list sorted and without
/// duplicates.
/// `None` and placeholders have no expression.
pub fn expr_from_value(value: &AttrValue) -> Option<Expr> {
    Some(match value {
        AttrValue::None | AttrValue::Import(_) => return None,
        AttrValue::Bool(b) => Expr::ident(if *b { "True" } else { "False" }),
        AttrValue::Int(i) => Expr::Literal(Box::new(LiteralExpr {
            token: i.to_string(),
            ..LiteralExpr::default()
        })),
        AttrValue::String(s) => Expr::string(s.as_str()),
        AttrValue::List(items) => Expr::list(items.iter().filter_map(expr_from_value).collect()),
        AttrValue::Dict(entries) => {
            let mut entries: Vec<_> = entries.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let list = entries
                .into_iter()
                .filter_map(|(k, v)| {
                    let mut value = expr_from_value(v)?;
                    if let Expr::List(l) = &mut value {
                        l.force_multi_line = true;
                    }
                    Some(Expr::KeyValue(Box::new(KeyValueExpr {
                        comments: Comments::default(),
                        key: Expr::string(k.as_str()),
                        colon: Default::default(),
                        value,
                    })))
                })
                .collect();
            Expr::Dict(Box::new(DictExpr {
                list,
                force_multi_line: true,
                ..DictExpr::default()
            }))
        }
        AttrValue::Expr(e) => e.expr().clone(),
        AttrValue::Select(entries) => {
            const DEFAULT: &str = "//conditions:default";
            let mut entries: Vec<_> = entries.iter().collect();
            entries.sort_by(|a, b| (a.0 == DEFAULT, &a.0).cmp(&(b.0 == DEFAULT, &b.0)));
            let list = entries
                .into_iter()
                .filter_map(|(k, v)| {
                    let mut value = expr_from_value(v)?;
                    if let Expr::List(l) = &mut value
                        && k != DEFAULT
                        && !l.list.is_empty()
                    {
                        l.force_multi_line = true;
                    }
                    Some(Expr::KeyValue(Box::new(KeyValueExpr {
                        comments: Comments::default(),
                        key: Expr::string(k.as_str()),
                        colon: Default::default(),
                        value,
                    })))
                })
                .collect();
            call(
                "select",
                vec![Expr::Dict(Box::new(DictExpr {
                    list,
                    force_multi_line: true,
                    ..DictExpr::default()
                }))],
            )
        }
        AttrValue::Concat(parts) => {
            let mut parts = parts.iter().filter_map(expr_from_value);
            let mut expr = parts.next()?;
            let mut rest = parts.peekable();
            if rest.peek().is_some()
                && let Expr::List(l) = &mut expr
            {
                l.force_multi_line = true;
            }
            for y in rest {
                expr = Expr::Binary(Box::new(BinaryExpr {
                    comments: Comments::default(),
                    x: expr,
                    op_start: Default::default(),
                    op: "+".to_owned(),
                    line_break: false,
                    y,
                }));
            }
            expr
        }
        AttrValue::Glob(glob) => {
            let strings = |v: &[String]| {
                let sorted: std::collections::BTreeSet<&str> =
                    v.iter().map(String::as_str).collect();
                Expr::list(sorted.into_iter().map(Expr::string).collect())
            };
            let kwarg = |name: &str, rhs: Expr| {
                Expr::Assign(Box::new(AssignExpr {
                    comments: Comments::default(),
                    lhs: Expr::ident(name),
                    op_pos: Default::default(),
                    op: "=".to_owned(),
                    line_break: false,
                    rhs,
                }))
            };
            let mut args = vec![strings(&glob.patterns)];
            if !glob.exclude.is_empty() {
                args.push(kwarg("exclude", strings(&glob.exclude)));
            }
            if glob.allow_empty {
                args.push(kwarg("allow_empty", Expr::ident("True")));
            }
            call("glob", args)
        }
    })
}

/// A call of the function `name` with arguments `list`.
fn call(name: &str, list: Vec<Expr>) -> Expr {
    Expr::Call(Box::new(CallExpr {
        comments: Comments::default(),
        x: Expr::ident(name),
        list_start: Default::default(),
        list,
        end: Default::default(),
        force_compact: false,
        force_multi_line: false,
    }))
}

/// The string value of a string literal.
pub fn string_value(e: &Expr) -> Option<String> {
    match e {
        Expr::String(s) => String::from_utf8(s.value.clone()).ok(),
        _ => None,
    }
}

fn label_phase(s: &[u8]) -> i32 {
    if s.starts_with(b":") {
        1
    } else if s.starts_with(b"//") {
        2
    } else if s.starts_with(b"@") {
        3
    } else {
        0
    }
}

fn compare_string_value(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    for (x, y) in a.iter().zip(b) {
        if x != y {
            let sep_a = *x == b'.' || *x == b':';
            let sep_b = *y == b'.' || *y == b':';
            if sep_a != sep_b {
                return if sep_a {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
            }
            if !sep_a {
                return x.cmp(y);
            }
        }
    }
    if a.len() != b.len() {
        return a.len().cmp(&b.len());
    }
    a.cmp(b)
}

/// Gazelle's label order: plain strings, then `:` labels, `//` labels and
/// `@` labels, each by their `.`/`:`-separated segments.
fn compare_string_expr(a: &Expr, b: &Expr) -> std::cmp::Ordering {
    let (Expr::String(a), Expr::String(b)) = (a, b) else {
        return std::cmp::Ordering::Equal;
    };
    label_phase(&a.value)
        .cmp(&label_phase(&b.value))
        .then_with(|| compare_string_value(&a.value, &b.value))
}

/// Sorts every list of strings in `e` and its subexpressions, keeping a
/// comment block above the first entry at the top, as Gazelle's
/// `sortExprLabels`.
pub fn sort_labels(e: &mut Expr) {
    if let Expr::List(list) = e {
        sort_list(list);
    }
    starlark_cst::for_each_child_mut(e, &mut |c| sort_labels(c));
}

fn sort_list(list: &mut ListExpr) {
    if list.list.len() < 2 || !list.list.iter().all(|e| matches!(e, Expr::String(_))) {
        return;
    }
    let before = std::mem::take(&mut list.list[0].comments_mut().before);
    list.list.sort_by(compare_string_expr);
    let first = &mut list.list[0].comments_mut().before;
    let rest = std::mem::take(first);
    *first = before;
    first.extend(rest);
}

impl Rule {
    /// A new rule of `kind` named `name`; no `name` attribute when `name` is
    /// empty.
    pub fn new(kind: &str, name: &str) -> Rule {
        let mut r = Rule {
            id: 0,
            st: StmtState::default(),
            call: CallExpr {
                comments: Comments::default(),
                x: kind_expr(kind),
                list_start: Default::default(),
                list: Vec::new(),
                end: Default::default(),
                force_compact: false,
                force_multi_line: false,
            },
            kind: kind.to_owned(),
            args: Vec::new(),
            attrs: BTreeMap::new(),
            layout: Vec::new(),
            sorted_attrs: vec!["deps", "srcs"],
            private: Private::default(),
        };
        if !name.is_empty() {
            r.attrs
                .insert("name".to_owned(), assign("name", Expr::string(name)));
            r.layout.push(Arg::Keyword("name".to_owned()));
        }
        r
    }

    fn from_call(id: u64, index: usize, mut call: CallExpr) -> Option<Rule> {
        let kind = call.function_name()?;
        let mut args = Vec::new();
        let mut attrs: BTreeMap<String, AssignExpr> = BTreeMap::new();
        let mut layout = Vec::new();
        for arg in std::mem::take(&mut call.list) {
            match arg {
                Expr::Assign(a) if a.op == "=" && a.lhs.as_ident().is_some() => {
                    let key = a.lhs.as_ident().unwrap().to_owned();
                    if let Some(old) = attrs.insert(key.clone(), *a) {
                        let at = layout
                            .iter()
                            .position(|l| matches!(l, Arg::Keyword(k) if *k == key))
                            .expect("a shadowed keyword is in the layout");
                        layout[at] = Arg::Shadowed(Expr::Assign(Box::new(old)));
                    }
                    layout.push(Arg::Keyword(key));
                }
                other => {
                    layout.push(Arg::Positional(args.len()));
                    args.push(other);
                }
            }
        }
        let comments = call
            .comments
            .before
            .iter()
            .map(|c| c.token.clone())
            .collect();
        Some(Rule {
            id,
            st: StmtState {
                index,
                comments,
                ..StmtState::default()
            },
            call,
            kind,
            args,
            attrs,
            layout,
            sorted_attrs: Vec::new(),
            private: Private::default(),
        })
    }

    /// The rule's id in its file: unique within the file, 0 for a rule in
    /// none.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The rule's kind, such as `go_library`.
    pub fn kind(&self) -> &str {
        &self.kind
    }

    /// Changes the rule's kind.
    pub fn set_kind(&mut self, kind: &str) {
        self.kind = kind.to_owned();
        self.st.updated = true;
    }

    /// The `name` attribute when it is a string, or empty.
    pub fn name(&self) -> String {
        self.attr_string("name").unwrap_or_default()
    }

    /// The statement index: where the rule is in its file, or where it will be
    /// inserted.
    pub fn index(&self) -> usize {
        self.st.index
    }

    /// Whether the rule is marked `# keep`: on the line above it or at the
    /// end of its closing line, not after its opening parenthesis (which
    /// marks the first argument).
    pub fn should_keep(&self) -> bool {
        is_kept(&self.call.comments)
    }

    /// The ownership query on attribute `key` of this rule, of a kind `info`
    /// describes, in a run whose merge gives values holding a glob to
    /// `globs`: see [`crate::merge::ownership`].
    pub fn ownership(
        &self,
        key: &str,
        info: &KindInfo,
        globs: crate::merge::GlobMode,
    ) -> Option<Ownership> {
        crate::merge::ownership(self, key, info, globs)
    }

    /// The comment tokens before the rule.
    pub fn comments(&self) -> &[String] {
        &self.st.comments
    }

    /// The attribute names, by `NamePriority` and then name.
    pub fn attr_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.attrs.keys().cloned().collect();
        keys.sort_by(|a, b| attr_order(a, b));
        keys
    }

    /// The attribute names, in name order.
    pub fn attr_names(&self) -> Vec<String> {
        self.attrs.keys().cloned().collect()
    }

    /// The value of attribute `key`.
    pub fn attr(&self, key: &str) -> Option<&Expr> {
        self.attrs.get(key).map(|a| &a.rhs)
    }

    /// The assignment of attribute `key`, with its comments.
    pub fn attr_assign(&self, key: &str) -> Option<&AssignExpr> {
        self.attrs.get(key)
    }

    pub(crate) fn attr_assign_mut(&mut self, key: &str) -> Option<&mut AssignExpr> {
        self.attrs.get_mut(key)
    }

    /// The value of attribute `key` when it is a string.
    pub fn attr_string(&self, key: &str) -> Option<String> {
        self.attr(key).and_then(string_value)
    }

    /// The string entries of attribute `key` when it is a list.
    pub fn attr_strings(&self, key: &str) -> Option<Vec<String>> {
        match self.attr(key)? {
            Expr::List(l) => Some(l.list.iter().filter_map(string_value).collect()),
            _ => None,
        }
    }

    /// Whether the rule has attribute `key`.
    pub fn has_attr(&self, key: &str) -> bool {
        self.attrs.contains_key(key)
    }

    /// Removes attribute `key`.
    pub fn del_attr(&mut self, key: &str) {
        self.attrs.remove(key);
        self.st.updated = true;
    }

    /// Sets attribute `key` to `value`, keeping the comments of an existing
    /// assignment.
    pub fn set_attr(&mut self, key: &str, value: Expr) {
        match self.attrs.get_mut(key) {
            Some(a) => a.rhs = value,
            None => {
                self.attrs.insert(key.to_owned(), assign(key, value));
            }
        }
        self.st.updated = true;
    }

    /// Marks attribute `key` `# keep`, at the end of its line.
    pub fn keep_attr(&mut self, key: &str) {
        if let Some(a) = self.attrs.get_mut(key) {
            a.comments.suffix.push(Comment::new("# keep"));
            self.st.updated = true;
        }
    }

    /// The positional arguments.
    pub fn args(&self) -> &[Expr] {
        &self.args
    }

    /// Replaces positional argument `i`.
    pub fn update_arg(&mut self, i: usize, value: Expr) {
        if i < self.args.len() {
            self.args[i] = value;
            self.st.updated = true;
        }
    }

    /// Appends `src`'s comments to the rule's: those before it, at the end of
    /// its line and after it.
    pub fn append_comments(&mut self, src: &Rule) {
        if !src.st.comments.is_empty() {
            self.st.comments.extend(src.st.comments.iter().cloned());
            self.st.comments_updated = true;
        }
        let suffix = src.call.comments.suffix.clone();
        let after = src.call.comments.after.clone();
        if !suffix.is_empty() || !after.is_empty() {
            self.call.comments.suffix.extend(suffix);
            self.call.comments.after.extend(after);
        }
    }

    /// Marks the rule for deletion at the next sync.
    pub fn delete(&mut self) {
        self.st.deleted = true;
    }

    /// Whether the rule has none of the attributes that make its kind
    /// buildable, as Gazelle's `IsEmpty`.
    pub fn is_empty(&self, info: &KindInfo) -> bool {
        let generic;
        let non_empty = match &info.non_empty {
            Some(attrs) => attrs,
            None => match generic_kind(&self.kind) {
                Some(g) => {
                    generic = g;
                    generic.non_empty.as_deref().unwrap_or_default()
                }
                None => return false,
            },
        };
        !non_empty.iter().any(|k| self.attrs.contains_key(k))
    }

    /// Writes the rule's changes into its call: comments, the kind, and when
    /// anything changed, the arguments in attribute order with `deps` and
    /// `srcs` sorted.
    fn sync(&mut self) {
        if self.st.comments_updated {
            self.st.comments_updated = false;
            self.call.comments.before = self.st.comments.iter().map(Comment::new).collect();
        }
        if !self.st.updated {
            return;
        }
        self.st.updated = false;
        for k in &self.sorted_attrs {
            if let Some(a) = self.attrs.get_mut(*k) {
                sort_labels(&mut a.rhs);
            }
        }
        self.call.x = kind_expr(&self.kind);
        if self.attrs.len() > 1 {
            self.call.force_multi_line = true;
        }
        self.layout = (0..self.args.len()).map(Arg::Positional).collect();
        let keys = self.attr_keys();
        self.layout.extend(keys.into_iter().map(Arg::Keyword));
    }

    /// The rule as a call expression.
    pub fn to_expr(&self) -> Expr {
        let mut call = self.call.clone();
        call.list = self
            .layout
            .iter()
            .filter_map(|a| match a {
                Arg::Positional(i) => self.args.get(*i).cloned(),
                Arg::Keyword(k) => self.attrs.get(k).map(|a| Expr::Assign(Box::new(a.clone()))),
                Arg::Shadowed(e) => Some(e.clone()),
            })
            .collect();
        Expr::Call(Box::new(call))
    }

    /// Calls `f` with the rule as a call expression.
    pub(crate) fn with_expr<R>(&self, f: impl FnOnce(&Expr) -> R) -> R {
        f(&self.to_expr())
    }
}

fn assign(key: &str, value: Expr) -> AssignExpr {
    AssignExpr {
        comments: Comments::default(),
        lhs: Expr::ident(key),
        op_pos: Default::default(),
        op: "=".to_owned(),
        line_break: false,
        rhs: value,
    }
}

impl Load {
    /// A new, empty load of `name`.
    pub fn new(name: &str) -> Load {
        Load {
            id: 0,
            st: StmtState::default(),
            stmt: LoadStmt {
                module: StringExpr {
                    value: name.as_bytes().to_vec(),
                    ..StringExpr::default()
                },
                force_compact: true,
                ..LoadStmt::default()
            },
            name: name.to_owned(),
            symbols: BTreeMap::new(),
        }
    }

    fn from_stmt(id: u64, index: usize, stmt: LoadStmt) -> Load {
        let name = String::from_utf8_lossy(&stmt.module.value).into_owned();
        let symbols = stmt
            .from
            .iter()
            .zip(&stmt.to)
            .map(|(from, to)| {
                let key = String::from_utf8_lossy(&to.name).into_owned();
                (key, (from.clone(), to.clone()))
            })
            .collect();
        Load {
            id,
            st: StmtState {
                index,
                comments: stmt
                    .comments
                    .before
                    .iter()
                    .map(|c| c.token.clone())
                    .collect(),
                ..StmtState::default()
            },
            stmt,
            name,
            symbols,
        }
    }

    /// The loaded file.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The load's statement index in its file.
    pub fn index(&self) -> usize {
        self.st.index
    }

    /// The names the load binds, sorted.
    pub fn symbols(&self) -> Vec<String> {
        self.symbols.keys().cloned().collect()
    }

    /// The name `sym` has in the loaded file: Gazelle's `Load.Unalias`.
    pub fn unalias(&self, sym: &str) -> Option<String> {
        self.symbols
            .get(sym)
            .map(|(from, _)| String::from_utf8_lossy(&from.name).into_owned())
    }

    /// Whether the load binds `sym`.
    pub fn has(&self, sym: &str) -> bool {
        self.symbols.contains_key(sym)
    }

    /// Adds `sym` unless it is loaded already.
    pub fn add(&mut self, sym: &str) {
        if !self.symbols.contains_key(sym) {
            let symbol = LoadSymbol::new(sym.as_bytes());
            self.symbols
                .insert(sym.to_owned(), (symbol.clone(), symbol));
            self.st.updated = true;
        }
    }

    /// Removes `sym` if it is loaded.
    pub fn remove(&mut self, sym: &str) {
        if self.symbols.remove(sym).is_some() {
            self.st.updated = true;
        }
    }

    /// Whether the load binds nothing.
    pub fn is_empty(&self) -> bool {
        self.symbols.is_empty()
    }

    /// Marks the load for deletion at the next sync.
    pub fn delete(&mut self) {
        self.st.deleted = true;
    }

    fn sync(&mut self) {
        if self.st.comments_updated {
            self.st.comments_updated = false;
            self.stmt.comments.before = self.st.comments.iter().map(Comment::new).collect();
        }
        if !self.st.updated {
            return;
        }
        self.st.updated = false;
        let (plain, aliased): (Vec<_>, Vec<_>) = self
            .symbols
            .iter()
            .partition(|(_, (from, to))| from.name == to.name);
        self.stmt.module.value = self.name.as_bytes().to_vec();
        self.stmt.from.clear();
        self.stmt.to.clear();
        for (_, (from, to)) in plain.into_iter().chain(aliased) {
            if from.name != to.name {
                self.stmt.force_compact = false;
            }
            self.stmt.from.push(from.clone());
            self.stmt.to.push(to.clone());
        }
    }
}

/// What Gazelle reads of a `.bzl` file's repository macro: see
/// [`File::load_macro`].
#[derive(Debug, Clone)]
pub struct MacroFile {
    pub loads: Vec<Load>,
    pub rules: Vec<Rule>,
    pub directives: Vec<Directive>,
}

/// Why a BUILD file could not be loaded.
#[derive(Debug)]
pub enum LoadError {
    Io(std::io::Error),
    /// Not UTF-8.
    NotUtf8(PathBuf),
    Parse(starlark_cst::ParseError),
    /// Two rules have one name.
    DuplicateName(PathBuf, String),
}

impl std::fmt::Display for LoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoadError::Io(e) => e.fmt(f),
            LoadError::NotUtf8(p) => write!(f, "{}: file is not UTF-8", p.display()),
            LoadError::Parse(e) => e.fmt(f),
            LoadError::DuplicateName(p, name) => {
                write!(f, "{}: multiple rules have the name {name:?}", p.display())
            }
        }
    }
}

impl std::error::Error for LoadError {}

impl File {
    /// A new file at `path` for package `pkg`, with no statements.
    pub fn empty(path: PathBuf, pkg: &str) -> File {
        File {
            path,
            pkg: pkg.to_owned(),
            directives: Vec::new(),
            content: None,
            profile: bazel_starlark::Buildtools::default().into_profile(),
            loads: Vec::new(),
            rules: Vec::new(),
            keep_deleted_directives: true,
            comments: Comments::default(),
            slots: Vec::new(),
            next_id: 1,
        }
    }

    /// Reads and parses the BUILD file at `path` with `profile`.
    pub fn load(path: &Path, pkg: &str, profile: impl IntoProfile) -> Result<File, LoadError> {
        let data = std::fs::read(path).map_err(LoadError::Io)?;
        File::from_data_with(path, pkg, data, profile)
    }

    /// Parses `data` as the BUILD file at `path`, as Gazelle's `LoadData`:
    /// a parse error, or two rules with one name, is an error.
    pub fn from_data(path: &Path, pkg: &str, data: Vec<u8>) -> Result<File, LoadError> {
        File::from_data_with(path, pkg, data, bazel_starlark::Buildtools::default())
    }

    /// [`File::from_data`], parsing and later formatting with `profile`.
    pub fn from_data_with(
        path: &Path,
        pkg: &str,
        data: Vec<u8>,
        profile: impl IntoProfile,
    ) -> Result<File, LoadError> {
        let profile = profile.into_profile();
        let text = std::str::from_utf8(&data).map_err(|_| LoadError::NotUtf8(path.to_owned()))?;
        let parsed = starlark_cst::parse_with(&path.to_string_lossy(), text, profile.features)
            .map_err(LoadError::Parse)?;
        let mut f = File::from_cst(path.to_owned(), pkg, parsed);
        f.profile = profile;
        let mut names = std::collections::BTreeSet::new();
        for r in &f.rules {
            let name = r.name();
            if !name.is_empty() && !names.insert(name.clone()) {
                return Err(LoadError::DuplicateName(path.to_owned(), name));
            }
        }
        f.content = Some(data);
        Ok(f)
    }

    fn from_cst(path: PathBuf, pkg: &str, parsed: starlark_cst::File) -> File {
        let directives = directive::parse_stmts(&parsed.stmts);
        let mut f = File::empty(path, pkg);
        f.comments = parsed.comments;
        for (index, stmt) in parsed.stmts.into_iter().enumerate() {
            let id = f.next_id;
            match stmt {
                Expr::Load(l) => {
                    f.next_id += 1;
                    f.loads.push(Load::from_stmt(id, index, *l));
                    f.slots.push(Slot::Load(id));
                }
                Expr::Call(c) if is_dotted_name(&c.x) => {
                    f.next_id += 1;
                    let rule = Rule::from_call(id, index, *c).expect("a dotted name is a kind");
                    f.rules.push(rule);
                    f.slots.push(Slot::Rule(id));
                }
                other => f.slots.push(Slot::Other(other)),
            }
        }
        f.directives = directives;
        f
    }

    /// Reads the `.bzl` file at `path` for the function `def_name`, as
    /// Gazelle's `LoadMacroFile`: its top-level loads, and the rules called
    /// at the top level of the function's body with the directives in that
    /// body. Without such a function, the file's top-level rules and no
    /// directives. Two rules with one name are an error, as in a BUILD file.
    pub fn load_macro(
        path: &Path,
        def_name: &str,
        profile: impl IntoProfile,
    ) -> Result<MacroFile, LoadError> {
        let data = std::fs::read(path).map_err(LoadError::Io)?;
        let text = std::str::from_utf8(&data).map_err(|_| LoadError::NotUtf8(path.to_owned()))?;
        let parsed = starlark_cst::parse_with(
            &path.to_string_lossy(),
            text,
            profile.into_profile().features,
        )
        .map_err(LoadError::Parse)?;
        let def = parsed.stmts.iter().rev().find_map(|s| match s {
            Expr::Def(d) if d.name == def_name => Some((**d).clone()),
            _ => None,
        });
        let f = File::from_cst(path.to_owned(), "", parsed);
        let (rules, directives) = match def {
            Some(def) => {
                let directives = directive::parse_stmts(&def.body);
                let rules = def
                    .body
                    .into_iter()
                    .enumerate()
                    .filter_map(|(index, stmt)| match stmt {
                        Expr::Call(c) if is_dotted_name(&c.x) => Rule::from_call(0, index, *c),
                        _ => None,
                    })
                    .collect();
                (rules, directives)
            }
            None => (f.rules, Vec::new()),
        };
        let mut names = std::collections::BTreeSet::new();
        for r in &rules {
            let name = r.name();
            if !name.is_empty() && !names.insert(name.clone()) {
                return Err(LoadError::DuplicateName(path.to_owned(), name));
            }
        }
        Ok(MacroFile {
            loads: f.loads,
            rules,
            directives,
        })
    }

    /// How many top-level statements the file has.
    pub fn stmt_count(&self) -> usize {
        self.slots.len()
    }

    /// Whether a `package` rule sets `default_visibility`.
    pub fn has_default_visibility(&self) -> bool {
        self.rules
            .iter()
            .any(|r| r.kind == "package" && r.has_attr("default_visibility"))
    }

    /// Inserts `rule` before statement `index`; rules inserted at one index
    /// keep their insertion order. Returns the rule's id in the file.
    pub fn insert_rule_at(&mut self, mut rule: Rule, index: usize) -> u64 {
        rule.id = self.next_id;
        self.next_id += 1;
        rule.st.index = index;
        rule.st.inserted = true;
        let id = rule.id;
        self.rules.push(rule);
        id
    }

    /// Inserts `rule` at the end of the file. Returns the rule's id in the
    /// file.
    pub fn insert_rule(&mut self, rule: Rule) -> u64 {
        let n = self.slots.len();
        self.insert_rule_at(rule, n)
    }

    /// The rule with id `id`.
    pub fn rule(&self, id: u64) -> Option<&Rule> {
        self.rules.iter().find(|r| r.id == id)
    }

    /// The rule with id `id`.
    pub fn rule_mut(&mut self, id: u64) -> Option<&mut Rule> {
        self.rules.iter_mut().find(|r| r.id == id)
    }

    /// Inserts `load` before statement `index`.
    pub fn insert_load(&mut self, mut load: Load, index: usize) {
        load.id = self.next_id;
        self.next_id += 1;
        load.st.index = index;
        load.st.inserted = true;
        self.loads.push(load);
    }

    /// Adds the directive `# aspect:<key> <value>` as a comment block of its
    /// own after the file's leading comment blocks (a license header, the
    /// directives already there), so before its first load or rule.
    pub fn add_directive(&mut self, key: &str, value: &str) {
        self.sync();
        let at = self
            .slots
            .iter()
            .take_while(|s| matches!(s, Slot::Other(Expr::CommentBlock(_))))
            .count();
        for r in &mut self.rules {
            if r.st.index >= at {
                r.st.index += 1;
            }
        }
        for l in &mut self.loads {
            if l.st.index >= at {
                l.st.index += 1;
            }
        }
        let token = format!("# aspect:{key} {value}");
        self.slots.insert(
            at,
            Slot::Other(Expr::CommentBlock(Box::new(starlark_cst::CommentBlock {
                comments: Comments::new(Vec::new(), Vec::new(), vec![Comment::new(token)]),
                start: Default::default(),
            }))),
        );
        self.directives.push(Directive {
            key: key.to_owned(),
            value: value.to_owned(),
            prefix: directive::Prefix::Aspect,
        });
    }

    /// Writes every rule's and load's changes back into the statements, as
    /// Gazelle's `File.Sync`: deleted statements go, inserted ones go before
    /// the statement at their index, and every remaining rule and load learns
    /// its new index. The directive comments before and after a deleted
    /// statement, which still apply to the file, stay in its place as a
    /// comment block, unless [`File::keep_deleted_directives`] is off; its
    /// other comments go with it.
    pub fn sync(&mut self) {
        #[derive(Clone, Copy)]
        struct Entry {
            index: usize,
            id: u64,
            load: bool,
        }
        let mut inserts = Vec::new();
        let mut deletes = Vec::new();
        let mut stmts = Vec::new();
        let mut deleted: BTreeMap<(bool, u64), Comments> = BTreeMap::new();
        let mut loads = Vec::with_capacity(self.loads.len());
        for mut l in std::mem::take(&mut self.loads) {
            l.sync();
            let e = Entry {
                index: l.st.index,
                id: l.id,
                load: true,
            };
            if l.st.deleted {
                deletes.push(e);
                deleted.insert((true, l.id), l.stmt.comments);
                continue;
            }
            if l.st.inserted {
                inserts.push(e);
                l.st.inserted = false;
            } else {
                stmts.push(e);
            }
            loads.push(l);
        }
        let mut rules = Vec::with_capacity(self.rules.len());
        for mut r in std::mem::take(&mut self.rules) {
            r.sync();
            let e = Entry {
                index: r.st.index,
                id: r.id,
                load: false,
            };
            if r.st.deleted {
                deletes.push(e);
                deleted.insert((false, r.id), r.call.comments);
                continue;
            }
            if r.st.inserted {
                inserts.push(e);
                r.st.inserted = false;
            } else {
                stmts.push(e);
            }
            rules.push(r);
        }
        deletes.sort_by_key(|e| e.index);
        inserts.sort_by_key(|e| e.index);
        stmts.sort_by_key(|e| e.index);

        let mut new_index: BTreeMap<(bool, u64), usize> = BTreeMap::new();
        let mut out = Vec::with_capacity(self.slots.len() + inserts.len());
        let (mut ii, mut di, mut si) = (0, 0, 0);
        let slot_of = |e: &Entry| {
            if e.load {
                Slot::Load(e.id)
            } else {
                Slot::Rule(e.id)
            }
        };
        for (i, slot) in std::mem::take(&mut self.slots).into_iter().enumerate() {
            while ii < inserts.len() && inserts[ii].index == i {
                new_index.insert((inserts[ii].load, inserts[ii].id), out.len());
                out.push(slot_of(&inserts[ii]));
                ii += 1;
            }
            if di < deletes.len() && deletes[di].index == i {
                let comments = match &slot {
                    Slot::Other(e) => Some(e.comments()),
                    Slot::Load(id) => deleted.get(&(true, *id)),
                    Slot::Rule(id) => deleted.get(&(false, *id)),
                };
                if self.keep_deleted_directives
                    && let Some(block) = comments.and_then(directive_block)
                {
                    out.push(Slot::Other(block));
                }
                di += 1;
                continue;
            }
            if si < stmts.len() {
                let e = stmts[si];
                let same = match &slot {
                    Slot::Load(id) => e.load && *id == e.id,
                    Slot::Rule(id) => !e.load && *id == e.id,
                    Slot::Other(_) => false,
                };
                if same {
                    new_index.insert((e.load, e.id), out.len());
                    si += 1;
                }
            }
            out.push(slot);
        }
        while ii < inserts.len() {
            new_index.insert((inserts[ii].load, inserts[ii].id), out.len());
            out.push(slot_of(&inserts[ii]));
            ii += 1;
        }
        for l in &mut loads {
            if let Some(i) = new_index.get(&(true, l.id)) {
                l.st.index = *i;
            }
        }
        for r in &mut rules {
            if let Some(i) = new_index.get(&(false, r.id)) {
                r.st.index = *i;
            }
        }
        self.slots = out;
        self.loads = loads;
        self.rules = rules;
    }

    /// The file's statements as a syntax tree. Call [`File::sync`] first for
    /// pending edits to show.
    pub fn to_cst(&self) -> starlark_cst::File {
        let stmts = self
            .slots
            .iter()
            .filter_map(|s| match s {
                Slot::Other(e) => Some(e.clone()),
                Slot::Rule(id) => self.rules.iter().find(|r| r.id == *id).map(Rule::to_expr),
                Slot::Load(id) => self
                    .loads
                    .iter()
                    .find(|l| l.id == *id)
                    .map(|l| Expr::Load(Box::new(l.stmt.clone()))),
            })
            .collect();
        starlark_cst::File {
            path: self.path.to_string_lossy().into_owned(),
            comments: self.comments.clone(),
            stmts,
        }
    }

    /// Syncs the file and formats it as `build.Format` formats a BUILD file.
    pub fn format(&mut self) -> Vec<u8> {
        self.sync();
        let mut f = BazelFile {
            file: self.to_cst(),
            ty: FileType::Build,
            profile: self.profile.clone(),
        };
        bazel_starlark::format_file(&mut f).into_bytes()
    }

    /// Calls `f` on every top-level statement, in order, after a sync.
    pub(crate) fn for_each_stmt(&self, mut f: impl FnMut(&Expr)) {
        for s in &self.slots {
            match s {
                Slot::Other(e) => f(e),
                Slot::Rule(id) => {
                    if let Some(r) = self.rules.iter().find(|r| r.id == *id) {
                        r.with_expr(&mut f);
                    }
                }
                Slot::Load(id) => {
                    if let Some(l) = self.loads.iter().find(|l| l.id == *id) {
                        f(&Expr::Load(Box::new(l.stmt.clone())));
                    }
                }
            }
        }
    }
}

/// Whether `x` is a name or a chain of dotted names.
fn is_dotted_name(x: &Expr) -> bool {
    match x {
        Expr::Ident(_) => true,
        Expr::Dot(d) => is_dotted_name(&d.x),
        _ => false,
    }
}

/// The path of the first of `names` that is a file in `dir`, given its
/// entries, as Gazelle's `MatchBuildFile`.
pub fn match_build_file(
    dir: &Path,
    names: &[String],
    entries: &[(String, bool)],
) -> Option<PathBuf> {
    names.iter().find_map(|name| {
        entries
            .iter()
            .any(|(n, is_dir)| n == name && !is_dir)
            .then(|| dir.join(name))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(src: &str) -> File {
        File::from_data(Path::new("BUILD.bazel"), "", src.as_bytes().to_vec()).unwrap()
    }

    fn fmt(f: &mut File) -> String {
        String::from_utf8(f.format()).unwrap()
    }

    #[test]
    fn selects_concatenations_and_globs_print_as_gazelle_prints_them() {
        let strs = |v: &[&str]| {
            AttrValue::List(v.iter().map(|x| AttrValue::String((*x).into())).collect())
        };
        let select = AttrValue::Select(vec![
            ("//conditions:default".into(), strs(&[])),
            ("@r//go/platform:linux".into(), strs(&["l.go"])),
            ("@r//go/platform:darwin".into(), strs(&["d.go"])),
        ]);
        let mut f = File::empty(PathBuf::from("BUILD.bazel"), "");
        let mut r = Rule::new("go_library", "x");
        r.set_attr(
            "srcs",
            expr_from_value(&AttrValue::Concat(vec![strs(&["a.go"]), select])).unwrap(),
        );
        let glob = AttrValue::Glob(Box::new(orion_axl::GlobAttr {
            patterns: vec!["t/**".into()],
            exclude: Vec::new(),
            allow_empty: false,
        }));
        r.set_attr("data", expr_from_value(&glob).unwrap());
        f.insert_rule(r);
        assert_eq!(
            fmt(&mut f),
            "go_library(\n    name = \"x\",\n    srcs = [\n        \"a.go\",\n    ] + select({\n        \"@r//go/platform:darwin\": [\n            \"d.go\",\n        ],\n        \"@r//go/platform:linux\": [\n            \"l.go\",\n        ],\n        \"//conditions:default\": [],\n    }),\n    data = glob([\"t/**\"]),\n)\n"
        );
    }

    #[test]
    fn scans_rules_loads_and_directives() {
        let f = load(
            "load(\"//:a.bzl\", \"a\", b = \"c\")\n# gazelle:prefix x\n\na(name = \"x\")\nselects.config_setting_group(name = \"y\")\nX = 1\n",
        );
        assert_eq!(f.loads.len(), 1);
        assert_eq!(f.loads[0].symbols(), vec!["a", "b"]);
        let kinds: Vec<_> = f.rules.iter().map(|r| r.kind().to_owned()).collect();
        assert_eq!(kinds, vec!["a", "selects.config_setting_group"]);
        assert_eq!(f.rules[1].index(), 2);
        assert_eq!(f.directives[0].key, "prefix");
        assert_eq!(f.stmt_count(), 4);
    }

    #[test]
    fn an_untouched_file_formats_as_buildifier_would() {
        let mut f = load("rule( name= \"x\",\n\nvisibility=[\n\n\"test\"\n]\n)\n");
        assert_eq!(
            fmt(&mut f),
            "rule(\n    name = \"x\",\n    visibility = [\n        \"test\",\n    ],\n)\n"
        );
    }

    #[test]
    fn a_changed_rule_sorts_attributes_and_labels() {
        let mut f = load("x(srcs = [\"b\", \"a\"], name = \"n\", deps = [\"//z\", \":y\"])\n");
        f.rules[0].set_attr("testonly", Expr::ident("True"));
        assert_eq!(
            fmt(&mut f),
            "x(\n    name = \"n\",\n    testonly = True,\n    srcs = [\n        \"a\",\n        \"b\",\n    ],\n    deps = [\n        \":y\",\n        \"//z\",\n    ],\n)\n"
        );
    }

    #[test]
    fn inserts_and_deletes_by_statement_index() {
        let mut f = load("a(name = \"1\")\nb(name = \"2\")\nc(name = \"3\")\n");
        f.rules[1].delete();
        let mut r = Rule::new("package", "");
        r.set_attr(
            "default_visibility",
            Expr::string_list(["//visibility:public"]),
        );
        f.insert_rule_at(r, 1);
        f.insert_rule(Rule::new("d", "4"));
        assert_eq!(
            fmt(&mut f),
            "a(name = \"1\")\n\npackage(default_visibility = [\"//visibility:public\"])\n\nc(name = \"3\")\n\nd(name = \"4\")\n"
        );
        let indices: Vec<_> = f
            .rules
            .iter()
            .map(|r| (r.kind().to_owned(), r.index()))
            .collect();
        assert_eq!(
            indices,
            vec![
                ("a".into(), 0),
                ("c".into(), 2),
                ("package".into(), 1),
                ("d".into(), 3)
            ]
        );
    }

    /// Gazelle's `TestDeletePreservesDirectives`: a deleted statement's
    /// directive comments stay in its place and still read as directives;
    /// its other comments go with it.
    #[test]
    fn a_deleted_statement_keeps_its_directives() {
        type Delete = fn(&mut File);
        let cases: [(&str, Delete, &str, &[&str]); 4] = [
            (
                "# gazelle:exclude generated\nload(\"//tools:defs.bzl\", \"unused_macro\")\nload(\"//tools:other.bzl\", \"used_macro\")\n\nused_macro(name = \"x\")\n",
                |f| f.loads[0].delete(),
                "# gazelle:exclude generated\n\nload(\"//tools:other.bzl\", \"used_macro\")\n\nused_macro(name = \"x\")\n",
                &["exclude"],
            ),
            (
                "# Library for foo.\n# gazelle:resolve go example.com/foo //foo\nx_library(name = \"foo\")\n\nx_library(name = \"bar\")\n",
                |f| f.rules[0].delete(),
                "# gazelle:resolve go example.com/foo //foo\n\nx_library(name = \"bar\")\n",
                &["resolve"],
            ),
            (
                "x_library(name = \"foo\")\n# gazelle:exclude generated\n",
                |f| f.rules[0].delete(),
                "# gazelle:exclude generated\n",
                &["exclude"],
            ),
            (
                "# aspect:exclude gen\nx_library(name = \"foo\")\n",
                |f| f.rules[0].delete(),
                "# aspect:exclude gen\n",
                &["exclude"],
            ),
        ];
        for (old, delete, want, directives) in cases {
            let mut f = load(old);
            delete(&mut f);
            let got = fmt(&mut f);
            assert_eq!(got, want, "{old}");
            let keys: Vec<String> = load(&got).directives.into_iter().map(|d| d.key).collect();
            assert_eq!(keys, directives, "{old}");

            let mut f = load(old);
            f.keep_deleted_directives = false;
            delete(&mut f);
            assert!(load(&fmt(&mut f)).directives.is_empty(), "{old}");
        }
    }

    #[test]
    fn loads_sync_symbols_plain_then_aliased() {
        let mut f = load("load(\"//:a.bzl\", \"z\")\n");
        f.loads[0].add("a");
        let mut l = Load::new("@x//:y.bzl");
        l.add("k");
        f.insert_load(l, 0);
        assert_eq!(
            fmt(&mut f),
            "load(\"@x//:y.bzl\", \"k\")\nload(\"//:a.bzl\", \"a\", \"z\")\n"
        );
    }

    #[test]
    fn keep_comments() {
        let f =
            load("x(\n    name = \"n\",  # keep\n    srcs = [\"a\"],  # keep: reason\n) # keep\n");
        assert!(f.rules[0].should_keep());
        assert!(is_kept(&f.rules[0].attr_assign("srcs").unwrap().comments));
    }

    #[test]
    fn duplicate_names_are_an_error() {
        let err = File::from_data(
            Path::new("B"),
            "",
            b"a(name = \"x\")\nb(name = \"x\")\n".to_vec(),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "B: multiple rules have the name \"x\"");
    }

    #[test]
    fn label_sort_order() {
        let mut e = Expr::string_list(["@a//x", "//b", ":c", "d.go", "d_test.go", "d"]);
        sort_labels(&mut e);
        let Expr::List(l) = e else { unreachable!() };
        let got: Vec<_> = l.list.iter().filter_map(string_value).collect();
        assert_eq!(got, vec!["d", "d.go", "d_test.go", ":c", "//b", "@a//x"]);
    }
}
