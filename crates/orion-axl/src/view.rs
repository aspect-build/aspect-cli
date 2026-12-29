//! Read-only views of a directory's BUILD file and its rules, as callbacks see
//! them: `generate.BuildFile`, `generate.Rule` and `generate.Expr`, and the conversion
//! between plain [`AttrValue`]s and Starlark values.
//!
//! The core builds the views from its own syntax tree. An attribute read from
//! a file is an [`ExprValue`], its expression verbatim; `rule.attr(key)` hands
//! a callback the plain value when the expression is a literal (a string, an
//! int, `True`, `False`, `None`, or a list, tuple or string-keyed dict of
//! literals) and a `generate.Expr` otherwise, while `rule.expr(key)` always hands
//! back the expression; `rule.args` gives the positional arguments the same
//! way. A `generate.Expr` used as an attribute value of a
//! generated rule is copied into the BUILD file unchanged, comments included,
//! as Gazelle does when an extension copies an attribute of an existing rule.
//!
//! A rule's view answers the ownership query, `rule.ownership(key, phase)`
//! (see [`crate::ownership`]), with what the core computed for each phase
//! when it built the view, from the rule's kind info and the verdict its
//! merge acts on.
//!
//! A generated rule's view also carries its private data, which
//! `rule.private(key)` reads and which never reaches the BUILD file. A BUILD
//! file's view lists its `load` statements as `loads`, each with `name` and
//! `symbols`.
//!
//! Views are shared through [`Arc`]s, so building a ctx copies no rule data.
//! Two views are editable, and their edits are collected for the core to
//! apply: the rule a `resolve` callback gets (`set_attr`), and the BUILD file
//! a `fix` callback gets, whose rules (`delete`, `set_kind`, `set_attr`,
//! `del_attr`, and Gazelle's expression fixes `flatten_attr` and
//! `squash_into`) and loads (`generate.Load`: `delete`, `add`, `remove`) can change
//! and which can take new loads (`add_load`); see [`FileEdit`].
//! [`alloc_extracted`] turns an extraction result into Starlark: a record into
//! a struct, a map into a dict.

use std::sync::{Arc, Mutex};

use allocative::Allocative;
use derive_more::Display;
use starlark::environment::{Methods, MethodsBuilder, MethodsStatic};
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::dict::AllocDict;
use starlark::values::list::UnpackList;
use starlark::values::none::NoneType;
use starlark::values::structs::AllocStruct;
use starlark::values::{
    Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Value, ValueLike, starlark_value,
};
use starlark_cst::{Expr, PrintOptions, Style};

use crate::generate::{AttrValue, attr_value};
use crate::ownership::{Ownership, Phase, is_kept};

/// An expression read from a BUILD file, kept verbatim: `generate.Expr`.
#[derive(Debug, Clone, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.Expr({})", self.source())]
pub struct ExprValue(#[allocative(skip)] pub Arc<Expr>);

impl ExprValue {
    pub fn new(expr: Expr) -> Self {
        ExprValue(Arc::new(expr))
    }

    /// The expression.
    pub fn expr(&self) -> &Expr {
        &self.0
    }

    /// The expression as Starlark source, in the default layout.
    pub fn source(&self) -> String {
        starlark_cst::print_expr(&self.0, &PrintOptions::new(Style::Default))
    }
}

impl PartialEq for ExprValue {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.source() == other.source()
    }
}

impl Eq for ExprValue {}

starlark_simple_value!(ExprValue);

/// The strings of a list expression; other elements are skipped.
fn list_strings(e: &Expr) -> Vec<String> {
    match e {
        Expr::List(l) => l
            .list
            .iter()
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

impl ExprValue {
    /// The patterns and excludes of a `glob(...)` call, as Gazelle's
    /// `rule.ParseGlobExpr` reads them, or `None` for any other expression:
    /// a first and second positional list are the patterns and the
    /// excludes, until a keyword argument; `include` and `exclude` lists
    /// set them by keyword.
    pub fn glob(&self) -> Option<(Vec<String>, Vec<String>)> {
        let Expr::Call(call) = &*self.0 else {
            return None;
        };
        if call.x.as_ident() != Some("glob") {
            return None;
        }
        let (mut patterns, mut excludes) = (Vec::new(), Vec::new());
        let mut positional = true;
        for (i, arg) in call.list.iter().enumerate() {
            match arg {
                Expr::List(_) if positional => match i {
                    0 => patterns = list_strings(arg),
                    1 => {
                        excludes = list_strings(arg);
                        break;
                    }
                    _ => {}
                },
                Expr::Assign(kw) => {
                    positional = false;
                    if !matches!(kw.rhs, Expr::List(_)) {
                        continue;
                    }
                    match kw.lhs.as_ident() {
                        Some("include") => patterns = list_strings(&kw.rhs),
                        Some("exclude") => excludes = list_strings(&kw.rhs),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        Some((patterns, excludes))
    }
}

#[starlark_value(type = "generate.Expr")]
impl<'v> StarlarkValue<'v> for ExprValue {
    /// `source` is the expression as written; `literal` its plain value when
    /// it is a literal, else None; `list` the entries of a list expression,
    /// each a plain value or a `generate.Expr` as `rule.attr` gives them, else
    /// None; `glob` a struct of `patterns` and `excludes` when it is a
    /// `glob(...)` call, else None; `concat` the two operands of a `+`, as
    /// `generate.Expr`s, else None; `paren` the expression inside parentheses,
    /// as a `generate.Expr`, else None; `keep` whether the expression itself is
    /// marked `# keep` (see [`crate::ownership`]).
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "source" => Some(heap.alloc(self.source())),
            "literal" => {
                Some(literal(&self.0).map_or(Value::new_none(), |v| alloc_value(heap, &v)))
            }
            "list" => Some(match &*self.0 {
                Expr::List(l) => heap.alloc(
                    l.list
                        .iter()
                        .map(|e| alloc_value(heap, &AttrValue::Expr(ExprValue::new(e.clone()))))
                        .collect::<Vec<_>>(),
                ),
                _ => Value::new_none(),
            }),
            "keep" => Some(Value::new_bool(is_kept(self.0.comments()))),
            "glob" => Some(match self.glob() {
                None => Value::new_none(),
                Some((patterns, excludes)) => heap.alloc(AllocStruct([
                    ("patterns", heap.alloc(patterns)),
                    ("excludes", heap.alloc(excludes)),
                ])),
            }),
            "concat" => Some(match &*self.0 {
                Expr::Binary(b) if b.op == "+" => heap.alloc(vec![
                    heap.alloc(ExprValue::new(b.x.clone())),
                    heap.alloc(ExprValue::new(b.y.clone())),
                ]),
                _ => Value::new_none(),
            }),
            "paren" => Some(match &*self.0 {
                Expr::Paren(p) => heap.alloc(ExprValue::new(p.x.clone())),
                _ => Value::new_none(),
            }),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        [
            "source", "literal", "list", "glob", "concat", "paren", "keep",
        ]
        .map(str::to_owned)
        .to_vec()
    }
}

/// A rule as a callback sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuleView {
    pub kind: String,
    /// The `name` attribute, or empty when the rule has none.
    pub name: String,
    /// The rule's statement index in its file.
    pub index: usize,
    /// Attributes in the order the core lists them.
    pub attrs: Vec<(String, AttrValue)>,
    /// The positional arguments, such as `go_prefix("example.com/m")`'s.
    pub args: Vec<AttrValue>,
    /// The private data the rule was generated with.
    pub private: Arc<[(String, AttrValue)]>,
    /// The answer of the ownership query for each attribute; an attribute
    /// missing here is unmanaged in every phase, with no kept entries.
    pub ownership: Vec<(String, Ownership)>,
    /// Whether the rule itself is marked `# keep`.
    pub keep: bool,
}

impl RuleView {
    fn get(&self, key: &str) -> Option<&AttrValue> {
        self.attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// The ownership of attribute `key`, or `None` when the rule has none.
    pub fn ownership(&self, key: &str) -> Option<&Ownership> {
        static UNMANAGED: Ownership = Ownership::UNMANAGED;
        self.get(key)?;
        Some(
            self.ownership
                .iter()
                .find(|(k, _)| k == key)
                .map_or(&UNMANAGED, |(_, o)| o),
        )
    }
}

/// A `load` statement of a BUILD file as a callback sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadView {
    /// The file loaded, as written, such as `@rules_go//go:def.bzl`.
    pub name: String,
    /// The symbols it binds, sorted.
    pub symbols: Vec<String>,
    /// The load's statement index in its file.
    pub index: usize,
}

/// An edit a `fix` callback made to its directory's BUILD file, in call
/// order. A rule or load is named by its position in the view's `rules` or
/// `loads`. The core applies the edits as Gazelle's `rule.File` would: a
/// deleted statement goes and an inserted load goes before the statement at
/// its index when the file is synced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileEdit {
    DeleteRule(usize),
    SetKind(usize, String),
    SetAttr(usize, String, AttrValue),
    DelAttr(usize, String),
    /// Gazelle's `FlattenExpr` on an attribute.
    FlattenAttr(usize, String),
    /// Gazelle's `SquashRules` of rule `src` into rule `dst`, then `src`
    /// deleted.
    Squash {
        src: usize,
        dst: usize,
    },
    DeleteLoad(usize),
    AddSymbol(usize, String),
    RemoveSymbol(usize, String),
    InsertLoad {
        name: String,
        symbols: Vec<String>,
        index: usize,
    },
}

/// The edits of one `fix` call, shared by its file, rules and loads.
pub(crate) type FileEdits = Arc<Mutex<Vec<FileEdit>>>;

/// A directory's BUILD file as a callback sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildFileView {
    /// The file's path, relative to the repository root.
    pub path: String,
    /// The rules, in file order.
    pub rules: Vec<Arc<RuleView>>,
    /// How many top-level statements the file has; with a rule's `index`, it
    /// places a generated rule with `ctx.targets.add(..., insert_at = ...)`.
    pub stmt_count: usize,
    /// The `load` statements, in file order.
    pub loads: Vec<LoadView>,
}

/// `ctx.build_file`: read-only, except in `fix`.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.BuildFile({:?})", self.view.path)]
pub struct BuildFile {
    #[allocative(skip)]
    pub(crate) view: Arc<BuildFileView>,
    /// Present only on the file a `fix` callback gets.
    #[allocative(skip)]
    pub(crate) edits: Option<FileEdits>,
}

starlark_simple_value!(BuildFile);

#[starlark_value(type = "generate.BuildFile")]
impl<'v> StarlarkValue<'v> for BuildFile {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "path" => Some(heap.alloc(self.view.path.as_str())),
            "stmt_count" => Some(heap.alloc(self.view.stmt_count as i64)),
            "loads" => Some(
                heap.alloc(
                    self.view
                        .loads
                        .iter()
                        .enumerate()
                        .map(|(pos, l)| Load {
                            view: l.clone(),
                            pos,
                            edits: self.edits.clone(),
                        })
                        .collect::<Vec<_>>(),
                ),
            ),
            "rules" => Some(
                heap.alloc(
                    self.view
                        .rules
                        .iter()
                        .enumerate()
                        .map(|(pos, r)| Rule {
                            view: r.clone(),
                            edit: match &self.edits {
                                Some(e) => RuleEdit::Fix(e.clone(), pos),
                                None => RuleEdit::None,
                            },
                        })
                        .collect::<Vec<_>>(),
                ),
            ),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        ["path", "rules", "stmt_count", "loads"]
            .map(str::to_owned)
            .to_vec()
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("orion_build_file", build_file_methods);
        Some(RES.methods())
    }
}

impl BuildFile {
    fn of<'v>(value: Value<'v>) -> &'v BuildFile {
        value
            .downcast_ref::<BuildFile>()
            .expect("generate.BuildFile methods are called on a generate.BuildFile")
    }
}

/// The edits of a value that `fix` may change, or the error for one it may
/// not.
fn fix_edits<'a>(edits: &'a Option<FileEdits>, what: &str) -> anyhow::Result<&'a FileEdits> {
    edits.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "{what} is read-only; only the BUILD file a fix callback gets can be changed"
        )
    })
}

#[starlark_module]
fn build_file_methods(registry: &mut MethodsBuilder) {
    /// Insert `load(name, *symbols)` before statement `index` (a statement
    /// index, such as a rule's or a load's `index`; `stmt_count` appends).
    /// Only in `fix`.
    fn add_load<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] name: &str,
        #[starlark(require = pos)] symbols: UnpackList<String>,
        #[starlark(require = named)] index: i32,
    ) -> anyhow::Result<NoneType> {
        let this = BuildFile::of(this);
        let edits = fix_edits(&this.edits, "the BUILD file")?;
        if index < 0 {
            anyhow::bail!("add_load: index must not be negative, got {index}");
        }
        if symbols.items.is_empty() {
            anyhow::bail!("add_load({name:?}): load at least one symbol");
        }
        edits.lock().unwrap().push(FileEdit::InsertLoad {
            name: name.to_owned(),
            symbols: symbols.items,
            index: index as usize,
        });
        Ok(NoneType)
    }
}

/// `generate.Load`: a `load` statement of `ctx.build_file`.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.Load({:?})", view.name)]
pub struct Load {
    #[allocative(skip)]
    view: LoadView,
    /// Its position in the file's `loads`.
    pos: usize,
    /// Present only on the loads of the file a `fix` callback gets.
    #[allocative(skip)]
    edits: Option<FileEdits>,
}

starlark_simple_value!(Load);

#[starlark_value(type = "generate.Load")]
impl<'v> StarlarkValue<'v> for Load {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "name" => Some(heap.alloc(self.view.name.as_str())),
            "symbols" => Some(
                heap.alloc(
                    self.view
                        .symbols
                        .iter()
                        .map(String::as_str)
                        .collect::<Vec<_>>(),
                ),
            ),
            "index" => Some(heap.alloc(self.view.index as i64)),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        ["name", "symbols", "index"].map(str::to_owned).to_vec()
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("orion_load", load_methods);
        Some(RES.methods())
    }
}

impl Load {
    fn edit(value: Value, f: impl FnOnce(usize) -> FileEdit) -> anyhow::Result<NoneType> {
        let this = value
            .downcast_ref::<Load>()
            .expect("generate.Load methods are called on a generate.Load");
        let edits = fix_edits(&this.edits, "the load")?;
        edits.lock().unwrap().push(f(this.pos));
        Ok(NoneType)
    }
}

#[starlark_module]
fn load_methods(registry: &mut MethodsBuilder) {
    /// Delete the load. Only in `fix`.
    fn delete<'v>(this: Value<'v>) -> anyhow::Result<NoneType> {
        Load::edit(this, FileEdit::DeleteLoad)
    }

    /// Load `symbol` too. Only in `fix`.
    fn add<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] symbol: &str,
    ) -> anyhow::Result<NoneType> {
        Load::edit(this, |pos| FileEdit::AddSymbol(pos, symbol.to_owned()))
    }

    /// Stop loading `symbol`. Only in `fix`.
    fn remove<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] symbol: &str,
    ) -> anyhow::Result<NoneType> {
        Load::edit(this, |pos| FileEdit::RemoveSymbol(pos, symbol.to_owned()))
    }
}

/// Attribute values a `resolve` callback set, in call order.
pub(crate) type Edits = Arc<Mutex<Vec<(String, AttrValue)>>>;

/// How a `generate.Rule` may change.
#[derive(Debug, Clone)]
pub(crate) enum RuleEdit {
    /// It may not.
    None,
    /// The rule a `resolve` callback gets: `set_attr` sets resolve
    /// attributes.
    Resolve(Edits),
    /// A rule of the BUILD file a `fix` callback gets, by its position in
    /// the file's `rules`.
    Fix(FileEdits, usize),
}

/// `generate.Rule`: a rule of `ctx.build_file`, or the rule an `imports` or
/// `resolve` callback gets.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.Rule({:?}, {:?})", view.kind, view.name)]
pub struct Rule {
    #[allocative(skip)]
    pub(crate) view: Arc<RuleView>,
    #[allocative(skip)]
    pub(crate) edit: RuleEdit,
}

impl Rule {
    /// A rule no callback may change.
    pub(crate) fn read_only(view: Arc<RuleView>) -> Rule {
        Rule {
            view,
            edit: RuleEdit::None,
        }
    }

    /// Record a `fix` edit of the rule, or refuse outside `fix`.
    fn fix_edit(&self, f: impl FnOnce(usize) -> FileEdit) -> anyhow::Result<NoneType> {
        let RuleEdit::Fix(edits, pos) = &self.edit else {
            anyhow::bail!(
                "rule `{}` is read-only here; only the rules of the BUILD file a fix callback gets can be changed this way",
                self.view.name
            );
        };
        edits.lock().unwrap().push(f(*pos));
        Ok(NoneType)
    }
}

starlark_simple_value!(Rule);

#[starlark_value(type = "generate.Rule")]
impl<'v> StarlarkValue<'v> for Rule {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "kind" => Some(heap.alloc(self.view.kind.as_str())),
            "name" => Some(heap.alloc(self.view.name.as_str())),
            "index" => Some(heap.alloc(self.view.index as i64)),
            "keep" => Some(Value::new_bool(self.view.keep)),
            "args" => Some(
                heap.alloc(
                    self.view
                        .args
                        .iter()
                        .map(|v| alloc_value(heap, v))
                        .collect::<Vec<_>>(),
                ),
            ),
            "attrs" => Some(
                heap.alloc(
                    self.view
                        .attrs
                        .iter()
                        .map(|(k, _)| k.as_str())
                        .collect::<Vec<_>>(),
                ),
            ),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        ["kind", "name", "index", "keep", "args", "attrs"]
            .map(str::to_owned)
            .to_vec()
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("orion_rule", rule_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn rule_methods(registry: &mut MethodsBuilder) {
    /// The value of attribute `key`: a plain value when it is a literal, a
    /// `generate.Expr` otherwise, or `default` when the rule has no such
    /// attribute.
    fn attr<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] key: &str,
        #[starlark(require = pos, default = NoneType)] default: Value<'v>,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        let this = Rule::of(this);
        Ok(match this.view.get(key) {
            Some(v) => alloc_value(heap, v),
            None => default,
        })
    }

    /// The expression of attribute `key`, verbatim, as a `generate.Expr`, or
    /// None when the rule has no such attribute. A value a callback set has no
    /// expression and comes back plain.
    fn expr<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] key: &str,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        let this = Rule::of(this);
        Ok(match this.view.get(key) {
            Some(AttrValue::Expr(e)) => heap.alloc(e.clone()),
            Some(v) => alloc_value(heap, v),
            None => Value::new_none(),
        })
    }

    /// What `phase`'s merge (`"generate"`, before resolution, the default,
    /// `"resolve"`, after it, or `"kind_change"`, the kind-change step's
    /// merge of an attribute the new kind lacks) does with attribute `key`,
    /// or None when the rule has no such attribute: a struct of `state` (`"owned"`,
    /// `"partial"`, `"kept"` or `"unmanaged"`), `kept_by` (why a kept value is
    /// kept: `"attr"`, `"rule"` or `"value"`, else None) and `kept_entries`
    /// (the entries marked `# keep`, each a plain value or a `generate.Expr`).
    /// See [`crate::ownership`].
    fn ownership<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] key: &str,
        #[starlark(require = named, default = "generate")] phase: &str,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        let phase = Phase::parse(phase).ok_or_else(|| {
            anyhow::anyhow!(
                "ownership: phase must be \"generate\", \"resolve\" or \"kind_change\", got {phase:?}"
            )
        })?;
        let Some(o) = Rule::of(this).view.ownership(key) else {
            return Ok(Value::new_none());
        };
        let state = o.state(phase);
        let kept_entries: Vec<Value<'v>> = o
            .kept_entries
            .iter()
            .map(|e| alloc_value(heap, &AttrValue::Expr(e.clone())))
            .collect();
        Ok(heap.alloc(AllocStruct([
            ("state", heap.alloc(state.name())),
            (
                "kept_by",
                state
                    .kept_by_name()
                    .map_or(Value::new_none(), |k| heap.alloc(k)),
            ),
            ("kept_entries", heap.alloc(kept_entries)),
        ])))
    }

    /// The private data `key` the rule was generated with, or `default`.
    fn private<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] key: &str,
        #[starlark(require = pos, default = NoneType)] default: Value<'v>,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        let this = Rule::of(this);
        Ok(match this.view.private.iter().find(|(k, _)| k == key) {
            Some((_, v)) => alloc_value(heap, v),
            None => default,
        })
    }

    /// Set attribute `key`: a resolve attribute of the rule a `resolve`
    /// callback resolves (None or `[]` removes it), or an attribute of a rule
    /// of the BUILD file a `fix` callback gets.
    fn set_attr<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] key: &str,
        #[starlark(require = pos)] value: Value<'v>,
    ) -> anyhow::Result<NoneType> {
        let this = Rule::of(this);
        let value = attr_value(value).map_err(|e| anyhow::anyhow!("attribute `{key}`: {e}"))?;
        match &this.edit {
            RuleEdit::Resolve(edits) => {
                edits.lock().unwrap().push((key.to_owned(), value));
                Ok(NoneType)
            }
            RuleEdit::Fix(..) => this.fix_edit(|pos| FileEdit::SetAttr(pos, key.to_owned(), value)),
            RuleEdit::None => anyhow::bail!(
                "rule `{}` is read-only; only the rule a resolve callback gets and the rules of the BUILD file a fix callback gets can be changed",
                this.view.name
            ),
        }
    }

    /// Delete attribute `key`. Only in `fix`.
    fn del_attr<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] key: &str,
    ) -> anyhow::Result<NoneType> {
        Rule::of(this).fix_edit(|pos| FileEdit::DelAttr(pos, key.to_owned()))
    }

    /// Change the rule's kind. Only in `fix`.
    fn set_kind<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] kind: &str,
    ) -> anyhow::Result<NoneType> {
        if kind.is_empty() {
            anyhow::bail!("set_kind: the kind is empty");
        }
        Rule::of(this).fix_edit(|pos| FileEdit::SetKind(pos, kind.to_owned()))
    }

    /// Delete the rule. Only in `fix`.
    fn delete<'v>(this: Value<'v>) -> anyhow::Result<NoneType> {
        Rule::of(this).fix_edit(FileEdit::DeleteRule)
    }

    /// Make attribute `key` one sorted list of its distinct strings, as
    /// Gazelle's `FlattenExpr`: a list plus platform `select()`s of strings
    /// becomes a list holding every string once, with the comments of all
    /// its copies. A value of another shape stays. Only in `fix`.
    fn flatten_attr<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] key: &str,
    ) -> anyhow::Result<NoneType> {
        Rule::of(this).fix_edit(|pos| FileEdit::FlattenAttr(pos, key.to_owned()))
    }

    /// Merge this rule into `dst`, another rule of the same file, and delete
    /// it, as Gazelle's `SquashRules`: an attribute `dst` lacks is copied; of
    /// one both have, `dst`'s value stays when it is a scalar or either it or
    /// its assignment is marked `# keep`, and lists and platform `select()`s
    /// of strings combine into sorted lists of distinct strings. The rule's
    /// comments join `dst`'s. When `dst` is marked `# keep`, its attributes
    /// stay as they are. When a value cannot be squashed, the run logs its
    /// position and neither rule changes. Only in `fix`.
    fn squash_into<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] dst: Value<'v>,
    ) -> anyhow::Result<NoneType> {
        let this = Rule::of(this);
        let dst = dst
            .downcast_ref::<Rule>()
            .ok_or_else(|| anyhow::anyhow!("squash_into: `dst` is not a generate.Rule"))?;
        let (RuleEdit::Fix(edits, src), RuleEdit::Fix(dst_edits, dst)) = (&this.edit, &dst.edit)
        else {
            anyhow::bail!(
                "squash_into: only rules of the BUILD file a fix callback gets can be squashed"
            );
        };
        if !Arc::ptr_eq(edits, dst_edits) {
            anyhow::bail!("squash_into: `dst` is a rule of another file");
        }
        if src == dst {
            anyhow::bail!("squash_into: a rule cannot be squashed into itself");
        }
        edits.lock().unwrap().push(FileEdit::Squash {
            src: *src,
            dst: *dst,
        });
        Ok(NoneType)
    }
}

impl Rule {
    fn of<'v>(value: Value<'v>) -> &'v Rule {
        value
            .downcast_ref::<Rule>()
            .expect("generate.Rule methods are called on a generate.Rule")
    }
}

/// `value` as a Starlark value on `heap`. An expression read from a file
/// becomes its plain value when it is a literal, and a `generate.Expr`
/// otherwise.
pub fn alloc_value<'v>(heap: Heap<'v>, value: &AttrValue) -> Value<'v> {
    match value {
        AttrValue::None => Value::new_none(),
        AttrValue::Bool(b) => Value::new_bool(*b),
        AttrValue::Int(i) => heap.alloc(*i),
        AttrValue::String(s) => heap.alloc(s.as_str()),
        AttrValue::List(items) => heap.alloc(
            items
                .iter()
                .map(|v| alloc_value(heap, v))
                .collect::<Vec<_>>(),
        ),
        AttrValue::Dict(entries) => heap.alloc(AllocDict(
            entries
                .iter()
                .map(|(k, v)| (k.as_str(), alloc_value(heap, v)))
                .collect::<Vec<_>>(),
        )),
        AttrValue::Import(i) => heap.alloc((**i).clone()),
        AttrValue::Select(_) | AttrValue::Concat(_) => {
            heap.alloc(crate::select::SelectValue(value.clone()))
        }
        AttrValue::Glob(_) => heap.alloc(crate::select::GlobValue(value.clone())),
        AttrValue::Expr(e) => match literal(e.expr()) {
            Some(plain) => alloc_value(heap, &plain),
            None => heap.alloc(e.clone()),
        },
    }
}

/// An extraction result as a Starlark value on `heap`.
pub fn alloc_extracted<'v>(heap: Heap<'v>, value: &orion_extract::Value) -> Value<'v> {
    use orion_extract::Value as V;
    match value {
        V::None => Value::new_none(),
        V::Bool(b) => Value::new_bool(*b),
        V::Int(i) => heap.alloc(*i),
        V::Float(f) => heap.alloc(f.get()),
        V::String(s) => heap.alloc(s.as_str()),
        V::List(items) => heap.alloc(
            items
                .iter()
                .map(|v| alloc_extracted(heap, v))
                .collect::<Vec<_>>(),
        ),
        V::Record(fields) => heap.alloc(AllocStruct(
            fields
                .iter()
                .map(|(k, v)| (k.as_str(), alloc_extracted(heap, v))),
        )),
        V::Map(entries) => heap.alloc(AllocDict(
            entries
                .iter()
                .map(|(k, v)| (k.as_str(), alloc_extracted(heap, v)))
                .collect::<Vec<_>>(),
        )),
    }
}

/// The plain value of a literal expression, or `None` for anything else.
pub fn literal(expr: &Expr) -> Option<AttrValue> {
    match expr {
        Expr::String(s) => String::from_utf8(s.value.clone())
            .ok()
            .map(AttrValue::String),
        Expr::Literal(l) => l.token.parse::<i64>().ok().map(AttrValue::Int),
        Expr::Ident(i) => match i.name.as_str() {
            "True" => Some(AttrValue::Bool(true)),
            "False" => Some(AttrValue::Bool(false)),
            "None" => Some(AttrValue::None),
            _ => None,
        },
        Expr::List(l) => l
            .list
            .iter()
            .map(literal)
            .collect::<Option<_>>()
            .map(AttrValue::List),
        Expr::Tuple(t) => t
            .list
            .iter()
            .map(literal)
            .collect::<Option<_>>()
            .map(AttrValue::List),
        Expr::Dict(d) => d
            .list
            .iter()
            .map(|kv| match kv {
                Expr::KeyValue(kv) => {
                    let key = kv.key.as_str()?.to_owned();
                    Some((key, literal(&kv.value)?))
                }
                _ => None,
            })
            .collect::<Option<_>>()
            .map(AttrValue::Dict),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glob(src: &str) -> Option<(Vec<String>, Vec<String>)> {
        let file = starlark_cst::parse("BUILD", &format!("x = {src}\n")).unwrap();
        let Expr::Assign(a) = &file.stmts[0] else {
            panic!()
        };
        ExprValue::new(a.rhs.clone()).glob()
    }

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn globs_read_as_gazelle_parses_them() {
        assert_eq!(
            glob(r#"glob(["a/**"], ["a/b"])"#),
            Some((strs(&["a/**"]), strs(&["a/b"])))
        );
        assert_eq!(
            glob(r#"glob(["a"], exclude = ["b"])"#),
            Some((strs(&["a"]), strs(&["b"])))
        );
        assert_eq!(
            glob(r#"glob(include = ["a"], exclude = ["b"])"#),
            Some((strs(&["a"]), strs(&["b"])))
        );
        assert_eq!(
            glob(r#"glob(["a"], ["b"], ["c"])"#),
            Some((strs(&["a"]), strs(&["b"])))
        );
        assert_eq!(
            glob(r#"glob(allow_empty = True, ["a"])"#),
            Some((vec![], vec![]))
        );
        assert_eq!(glob(r#"select({})"#), None);
    }
}
