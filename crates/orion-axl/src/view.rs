//! Read-only views of a directory's BUILD file and its rules, as callbacks see
//! them: `orion.BuildFile`, `orion.Rule` and `orion.Expr`, and the conversion
//! between plain [`AttrValue`]s and Starlark values.
//!
//! The core builds the views from its own syntax tree. An attribute read from
//! a file is an [`ExprValue`], its expression verbatim; `rule.attr(key)` hands
//! a callback the plain value when the expression is a literal (a string, an
//! int, `True`, `False`, `None`, or a list, tuple or string-keyed dict of
//! literals) and an `orion.Expr` otherwise, while `rule.expr(key)` always hands
//! back the expression. An `orion.Expr` used as an attribute value of a
//! generated rule is copied into the BUILD file unchanged, comments included,
//! as Gazelle does when an extension copies an attribute of an existing rule.
//!
//! A generated rule's view also carries its private data, which
//! `rule.private(key)` reads and which never reaches the BUILD file. A BUILD
//! file's view lists its `load` statements as `loads`, each with `name` and
//! `symbols`.
//!
//! Views are shared through [`Arc`]s, so building a ctx copies no rule data.
//! The one editable view is the rule a `resolve` callback gets, whose
//! `set_attr` calls are collected for the core. [`alloc_extracted`] turns an
//! extraction result into Starlark: a record into a struct, a map into a
//! dict.

use std::sync::{Arc, Mutex};

use allocative::Allocative;
use derive_more::Display;
use starlark::environment::{Methods, MethodsBuilder, MethodsStatic};
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::dict::AllocDict;
use starlark::values::none::NoneType;
use starlark::values::structs::AllocStruct;
use starlark::values::{
    Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Value, ValueLike, starlark_value,
};
use starlark_cst::{Expr, PrintOptions, Style};

use crate::generate::{AttrValue, attr_value};

/// An expression read from a BUILD file, kept verbatim: `orion.Expr`.
#[derive(Debug, Clone, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("orion.Expr({})", self.source())]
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
        Expr::List(l) => l.list.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect(),
        _ => Vec::new(),
    }
}

impl ExprValue {
    /// The patterns and excludes of a `glob(...)` call, as Gazelle's
    /// `rule.ParseGlobExpr` reads them, or `None` for any other expression.
    pub fn glob(&self) -> Option<(Vec<String>, Vec<String>)> {
        let Expr::Call(call) = &*self.0 else { return None };
        if call.x.as_ident() != Some("glob") {
            return None;
        }
        let (mut patterns, mut excludes) = (Vec::new(), Vec::new());
        for arg in &call.list {
            match arg {
                Expr::Assign(kw) => match kw.lhs.as_ident() {
                    Some("include") => patterns = list_strings(&kw.rhs),
                    Some("exclude") => excludes = list_strings(&kw.rhs),
                    _ => {}
                },
                other => patterns = list_strings(other),
            }
        }
        Some((patterns, excludes))
    }
}

#[starlark_value(type = "orion.Expr")]
impl<'v> StarlarkValue<'v> for ExprValue {
    /// `source` is the expression as written; `literal` its plain value when
    /// it is a literal, else None; `glob` a struct of `patterns` and
    /// `excludes` when it is a `glob(...)` call, else None; `concat` the two
    /// operands of a `+`, as `orion.Expr`s, else None.
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "source" => Some(heap.alloc(self.source())),
            "literal" => Some(literal(&self.0).map_or(Value::new_none(), |v| alloc_value(heap, &v))),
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
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        ["source", "literal", "glob", "concat"].map(str::to_owned).to_vec()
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
    /// The private data the rule was generated with.
    pub private: Vec<(String, AttrValue)>,
    /// The attributes whose assignment is marked `# keep`.
    pub kept: Vec<String>,
}

impl RuleView {
    fn get(&self, key: &str) -> Option<&AttrValue> {
        self.attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }
}

/// A `load` statement of a BUILD file as a callback sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadView {
    /// The file loaded, as written, such as `@rules_go//go:def.bzl`.
    pub name: String,
    /// The symbols it binds, in order.
    pub symbols: Vec<String>,
}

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

/// `ctx.build_file`.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("orion.BuildFile({:?})", self.0.path)]
pub struct BuildFile(#[allocative(skip)] pub Arc<BuildFileView>);

starlark_simple_value!(BuildFile);

#[starlark_value(type = "orion.BuildFile")]
impl<'v> StarlarkValue<'v> for BuildFile {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "path" => Some(heap.alloc(self.0.path.as_str())),
            "stmt_count" => Some(heap.alloc(self.0.stmt_count as i64)),
            "loads" => Some(
                heap.alloc(
                    self.0
                        .loads
                        .iter()
                        .map(|l| {
                            heap.alloc(AllocStruct([
                                ("name", heap.alloc(l.name.as_str())),
                                (
                                    "symbols",
                                    heap.alloc(l.symbols.iter().map(String::as_str).collect::<Vec<_>>()),
                                ),
                            ]))
                        })
                        .collect::<Vec<_>>(),
                ),
            ),
            "rules" => Some(
                heap.alloc(
                    self.0
                        .rules
                        .iter()
                        .map(|r| Rule {
                            view: r.clone(),
                            edits: None,
                        })
                        .collect::<Vec<_>>(),
                ),
            ),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        ["path", "rules", "stmt_count", "loads"].map(str::to_owned).to_vec()
    }
}

/// Attribute values a `resolve` callback set, in call order.
pub(crate) type Edits = Arc<Mutex<Vec<(String, AttrValue)>>>;

/// `orion.Rule`: a rule of `ctx.build_file`, or the rule an `imports` or
/// `resolve` callback gets.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("orion.Rule({:?}, {:?})", view.kind, view.name)]
pub struct Rule {
    #[allocative(skip)]
    pub(crate) view: Arc<RuleView>,
    /// Present only on the rule a `resolve` callback gets.
    #[allocative(skip)]
    pub(crate) edits: Option<Edits>,
}

starlark_simple_value!(Rule);

#[starlark_value(type = "orion.Rule")]
impl<'v> StarlarkValue<'v> for Rule {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "kind" => Some(heap.alloc(self.view.kind.as_str())),
            "name" => Some(heap.alloc(self.view.name.as_str())),
            "index" => Some(heap.alloc(self.view.index as i64)),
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
        ["kind", "name", "index", "attrs"]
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
    /// The value of attribute `key`: a plain value when it is a literal, an
    /// `orion.Expr` otherwise, or `default` when the rule has no such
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

    /// The expression of attribute `key`, verbatim, as an `orion.Expr`, or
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

    /// Whether the assignment of attribute `key` is marked `# keep`, before
    /// it or at the end of its line.
    fn attr_keep<'v>(this: Value<'v>, #[starlark(require = pos)] key: &str) -> anyhow::Result<bool> {
        Ok(Rule::of(this).view.kept.iter().any(|k| k == key))
    }

    /// The strings of attribute `key`'s list that are marked `# keep`, in
    /// order; empty when the attribute is not a list expression.
    fn kept_items<'v>(this: Value<'v>, #[starlark(require = pos)] key: &str) -> anyhow::Result<Vec<String>> {
        let Some(AttrValue::Expr(e)) = Rule::of(this).view.get(key) else {
            return Ok(Vec::new());
        };
        let Expr::List(l) = e.expr() else { return Ok(Vec::new()) };
        Ok(l.list
            .iter()
            .filter(|x| {
                let c = x.comments();
                c.before.iter().chain(&c.suffix).any(|c| {
                    let text = c.token.strip_prefix('#').unwrap_or(&c.token).trim();
                    text == "keep" || text.starts_with("keep: ")
                })
            })
            .filter_map(|x| x.as_str().map(str::to_owned))
            .collect())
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

    /// Set attribute `key` of the rule a `resolve` callback resolves.
    fn set_attr<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] key: &str,
        #[starlark(require = pos)] value: Value<'v>,
    ) -> anyhow::Result<NoneType> {
        let this = Rule::of(this);
        let Some(edits) = &this.edits else {
            anyhow::bail!(
                "rule `{}` is read-only; only the rule a resolve callback gets can be changed",
                this.view.name
            );
        };
        let value =
            attr_value(value).map_err(|e| anyhow::anyhow!("attribute `{key}`: {e}"))?;
        edits.lock().unwrap().push((key.to_owned(), value));
        Ok(NoneType)
    }
}

impl Rule {
    fn of<'v>(value: Value<'v>) -> &'v Rule {
        value
            .downcast_ref::<Rule>()
            .expect("orion.Rule methods are called on an orion.Rule")
    }
}

/// `value` as a Starlark value on `heap`. An expression read from a file
/// becomes its plain value when it is a literal, and an `orion.Expr`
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
        AttrValue::Import(i) => heap.alloc(i.clone()),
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
        V::String(s) => heap.alloc(s.as_str()),
        V::List(items) => heap.alloc(items.iter().map(|v| alloc_extracted(heap, v)).collect::<Vec<_>>()),
        V::Record(fields) => heap.alloc(AllocStruct(
            fields.iter().map(|(k, v)| (k.as_str(), alloc_extracted(heap, v))),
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
        Expr::List(l) => l.list.iter().map(literal).collect::<Option<_>>().map(AttrValue::List),
        Expr::Tuple(t) => t.list.iter().map(literal).collect::<Option<_>>().map(AttrValue::List),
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
