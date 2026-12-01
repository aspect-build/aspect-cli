//! Calling a language's `generate` callback, from any thread.
//!
//! The calling convention, which every callback follows:
//!
//! - Callbacks run on a [`Worker`]: one [`Module`] heap and one [`Evaluator`]
//!   on the current thread, reused for a batch of calls. Each thread runs its
//!   own workers. The callbacks are frozen functions of extension modules (see
//!   [`crate::loader`]), whose heaps every worker shares read-only, so any
//!   number of threads may call callbacks of one [`LanguageSpec`] at once.
//! - The `ctx` is built in the worker's heap from plain Rust input, and what
//!   the callback emits is converted to plain Rust as it is emitted. No Starlark
//!   value outlives its call, so nothing one call allocates is reachable from
//!   the next: calls on one worker cannot observe each other.
//! - A worker's heap keeps everything its calls allocated until the worker
//!   ends, since Starlark collects garbage only between module-level
//!   statements, never during a function call. Give a worker a bounded batch
//!   of calls (a few hundred directories), not a whole run.
//! - `print()` is captured per call and returned with the result, so output
//!   never interleaves between threads and the core can order it.
//! - A `fail()`, or any other error, becomes a [`CallbackError`] carrying the
//!   Starlark traceback and what the call printed; the worker stays usable.
//!
//! Workers exist because an [`Evaluator`] is costly to create: it allocates a
//! 1 MB scratch stack, and that allocation serialises threads, so with an
//! evaluator per call sixteen threads run a trivial callback no faster than
//! one. See `docs/orion/spikes/parallel-axl.md`.
//!
//! The `generate` ctx carries `ctx.rel`, `ctx.sources.<group>` (a list of
//! sources, each with `.path`) and `ctx.targets` (`add` and `empty`).

use std::sync::{Arc, Mutex};

use allocative::Allocative;
use derive_more::Display;
use starlark::environment::{Methods, MethodsBuilder, MethodsStatic, Module};
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::dict::{DictRef, UnpackDictEntries};
use starlark::values::list::{ListRef, UnpackList};
use starlark::values::structs::AllocStruct;
use starlark::values::tuple::TupleRef;
use starlark::values::{
    Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Trace, UnpackValue, Value, ValueLike,
    starlark_value,
};

use crate::language::{Hook, LanguageSpec};
use crate::loader::Prints;
use crate::values::{Import, Symbol};

/// The input of one `generate` call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GenerateRequest {
    /// The directory, relative to the repository root; empty for the root.
    pub rel: String,
    /// Source paths by group, for groups the language declares. A declared
    /// group missing here is an empty list in `ctx.sources`.
    pub sources: Vec<(String, Vec<String>)>,
}

/// A value of a generated rule's attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttrValue {
    None,
    Bool(bool),
    Int(i64),
    String(String),
    List(Vec<AttrValue>),
    Dict(Vec<(String, AttrValue)>),
    Import(Import),
}

/// A rule a `generate` call emitted with `ctx.targets.add`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub kind: String,
    pub name: String,
    /// Attributes in the order the callback wrote them.
    pub attrs: Vec<(String, AttrValue)>,
    pub provides: Vec<Symbol>,
}

/// What one `generate` call emitted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GenerateOutput {
    pub targets: Vec<Target>,
    /// `(kind, name)` of each rule `ctx.targets.empty` marked for deletion.
    pub empty: Vec<(String, String)>,
    /// What the callback printed, in order.
    pub prints: Vec<String>,
}

/// A callback failed: it raised an error, or emitted something invalid.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("language `{language}`: {hook} failed: {message}")]
pub struct CallbackError {
    pub language: String,
    pub hook: Hook,
    /// The error, with the Starlark traceback when there is one.
    pub message: String,
    /// What the callback printed before it failed, in order.
    pub prints: Vec<String>,
}

/// Runs callbacks on the current thread; see the module docs for the calling
/// convention. Made by [`with_worker`].
pub struct Worker<'v, 'a, 'e> {
    eval: Evaluator<'v, 'a, 'e>,
    prints: &'a Prints,
}

/// Run `f` with a worker on the current thread. Everything its calls
/// allocated is freed when `f` returns, and not before.
pub fn with_worker<R>(f: impl for<'v, 'a, 'e> FnOnce(&mut Worker<'v, 'a, 'e>) -> R) -> R {
    let prints = Prints::default();
    Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.set_print_handler(&prints);
        f(&mut Worker {
            eval,
            prints: &prints,
        })
    })
}

/// Call `language`'s `generate` callback for `request` on a worker of its
/// own. A thread making many calls keeps one [`Worker`] instead.
pub fn generate(
    language: &LanguageSpec,
    request: &GenerateRequest,
) -> Result<GenerateOutput, CallbackError> {
    with_worker(|worker| worker.generate(language, request))
}

impl<'v, 'a, 'e> Worker<'v, 'a, 'e> {
    /// The bytes the worker's heap holds now.
    #[cfg(test)]
    pub(crate) fn allocated_bytes(&self) -> usize {
        self.eval.heap().allocated_bytes()
    }

    /// Call `language`'s `generate` callback for `request`. A language
    /// without one generates nothing.
    pub fn generate(
        &mut self,
        language: &LanguageSpec,
        request: &GenerateRequest,
    ) -> Result<GenerateOutput, CallbackError> {
        let fail = |message: String, prints: Vec<String>| CallbackError {
            language: language.name.clone(),
            hook: Hook::Generate,
            message,
            prints,
        };
        let Some(callback) = language.callback(Hook::Generate) else {
            return Ok(GenerateOutput::default());
        };
        for (group, _) in &request.sources {
            if !language.sources.iter().any(|(g, _)| g == group) {
                return Err(fail(
                    format!("no source group `{group}` is declared"),
                    Vec::new(),
                ));
            }
        }
        let heap = self.eval.heap();
        let emitted = Arc::new(Mutex::new(Emitted::default()));
        let targets = heap.alloc_complex_no_freeze(Targets {
            kinds: language.kind_names(),
            emitted: emitted.clone(),
        });
        let ctx = heap.alloc_complex_no_freeze(GenerateContext {
            rel: heap.alloc(request.rel.as_str()),
            sources: alloc_sources(heap, language, request),
            targets,
        });
        let result = self.eval.eval_function(callback.on(heap), &[ctx], &[]);
        let prints = self.prints.take();
        match result {
            Err(e) => return Err(fail(e.to_string(), prints)),
            Ok(v) if !v.is_none() => {
                return Err(fail(
                    format!(
                        "generate returned `{}`; emit rules with ctx.targets.add and return None",
                        v.get_type()
                    ),
                    prints,
                ));
            }
            Ok(_) => {}
        }
        let Emitted { targets, empty } = std::mem::take(&mut *emitted.lock().unwrap());
        Ok(GenerateOutput {
            targets,
            empty,
            prints,
        })
    }
}

fn alloc_sources<'v>(
    heap: Heap<'v>,
    language: &LanguageSpec,
    request: &GenerateRequest,
) -> Value<'v> {
    let groups = language.sources.iter().map(|(group, _)| {
        let paths = request
            .sources
            .iter()
            .find(|(g, _)| g == group)
            .map(|(_, paths)| paths.as_slice())
            .unwrap_or_default();
        let list = heap.alloc(
            paths
                .iter()
                .map(|path| Source { path: path.clone() })
                .collect::<Vec<_>>(),
        );
        (group.as_str(), list)
    });
    heap.alloc(AllocStruct(groups))
}

/// The `ctx` of a `generate` call.
#[derive(Debug, Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("orion.GenerateContext")]
pub struct GenerateContext<'v> {
    rel: Value<'v>,
    sources: Value<'v>,
    targets: Value<'v>,
}

#[starlark_value(type = "orion.GenerateContext")]
impl<'v> StarlarkValue<'v> for GenerateContext<'v> {
    fn get_attr(&self, attr: &str, _heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "rel" => Some(self.rel),
            "sources" => Some(self.sources),
            "targets" => Some(self.targets),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        ["rel", "sources", "targets"].map(str::to_owned).to_vec()
    }
}

/// One source file in `ctx.sources.<group>`.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("orion.Source({path:?})")]
pub struct Source {
    path: String,
}

starlark_simple_value!(Source);

#[starlark_value(type = "orion.Source")]
impl<'v> StarlarkValue<'v> for Source {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "path" => Some(heap.alloc(self.path.as_str())),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        vec!["path".to_owned()]
    }
}

/// `ctx.targets`: collects the rules a call emits, converted to Rust as they
/// arrive.
#[derive(Debug, Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("orion.Targets")]
pub struct Targets {
    /// The kinds the language declares; a rule of any other kind is refused.
    #[trace(static)]
    kinds: Arc<Vec<String>>,
    /// Shared with the worker, which reads it after the call.
    #[trace(static)]
    #[allocative(skip)]
    emitted: Arc<Mutex<Emitted>>,
}

/// What `ctx.targets` collected during one call.
#[derive(Debug, Default)]
struct Emitted {
    targets: Vec<Target>,
    empty: Vec<(String, String)>,
}

#[starlark_value(type = "orion.Targets")]
impl<'v> StarlarkValue<'v> for Targets {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("orion_targets", targets_methods);
        Some(RES.methods())
    }
}

impl Targets {
    /// The `Targets` behind a method's `this`.
    fn of<'v>(value: Value<'v>) -> &'v Targets {
        value
            .downcast_ref::<Targets>()
            .expect("orion.Targets methods are called on an orion.Targets")
    }

    fn check(&self, kind: &str, name: &str) -> anyhow::Result<()> {
        if !self.kinds.iter().any(|k| k == kind) {
            anyhow::bail!(
                "kind `{kind}` is not declared by the language; declared: {}",
                self.kinds.join(", ")
            );
        }
        if name.is_empty() {
            anyhow::bail!("a `{kind}` rule needs a name");
        }
        let emitted = self.emitted.lock().unwrap();
        if emitted.targets.iter().any(|t| t.name == name)
            || emitted.empty.iter().any(|(_, n)| n == name)
        {
            anyhow::bail!("rule `{name}` is emitted twice");
        }
        Ok(())
    }
}

#[starlark_module]
fn targets_methods(registry: &mut MethodsBuilder) {
    /// Emit a rule. Attribute values are None, bools, ints, strings, lists,
    /// string-keyed dicts and `orion.Import` placeholders.
    fn add<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] kind: &str,
        #[starlark(require = pos)] name: &str,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        attrs: UnpackDictEntries<String, Value<'v>>,
        #[starlark(require = named, default = UnpackList::default())] provides: UnpackList<
            &'v Symbol,
        >,
    ) -> anyhow::Result<starlark::values::none::NoneType> {
        let this = Targets::of(this);
        this.check(kind, name)?;
        let attrs = attrs
            .entries
            .into_iter()
            .map(|(attr, value)| {
                let converted = attr_value(value)
                    .map_err(|e| anyhow::anyhow!("rule `{name}`, attribute `{attr}`: {e}"))?;
                Ok((attr, converted))
            })
            .collect::<anyhow::Result<_>>()?;
        this.emitted.lock().unwrap().targets.push(Target {
            kind: kind.to_owned(),
            name: name.to_owned(),
            attrs,
            provides: provides.items.into_iter().cloned().collect(),
        });
        Ok(starlark::values::none::NoneType)
    }

    /// Mark an existing rule of `kind` named `name` for deletion when it has no
    /// sources left.
    fn empty<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] kind: &str,
        #[starlark(require = pos)] name: &str,
    ) -> anyhow::Result<starlark::values::none::NoneType> {
        let this = Targets::of(this);
        this.check(kind, name)?;
        this.emitted
            .lock()
            .unwrap()
            .empty
            .push((kind.to_owned(), name.to_owned()));
        Ok(starlark::values::none::NoneType)
    }
}

/// `value` as an attribute value, or why it cannot be one.
fn attr_value(value: Value) -> anyhow::Result<AttrValue> {
    if value.is_none() {
        return Ok(AttrValue::None);
    }
    if let Some(b) = value.unpack_bool() {
        return Ok(AttrValue::Bool(b));
    }
    if let Some(s) = value.unpack_str() {
        return Ok(AttrValue::String(s.to_owned()));
    }
    if let Ok(Some(i)) = i64::unpack_value(value) {
        return Ok(AttrValue::Int(i));
    }
    if let Some(import) = value.downcast_ref::<Import>() {
        return Ok(AttrValue::Import(import.clone()));
    }
    let items = ListRef::from_value(value)
        .map(|l| l.content())
        .or_else(|| TupleRef::from_value(value).map(|t| t.content()));
    if let Some(items) = items {
        return Ok(AttrValue::List(
            items
                .iter()
                .map(|v| attr_value(*v))
                .collect::<anyhow::Result<_>>()?,
        ));
    }
    if let Some(dict) = DictRef::from_value(value) {
        let entries = dict
            .iter()
            .map(|(k, v)| {
                let key = k.unpack_str().ok_or_else(|| {
                    anyhow::anyhow!("dict keys must be strings, got `{}`", k.get_type())
                })?;
                Ok((key.to_owned(), attr_value(v)?))
            })
            .collect::<anyhow::Result<_>>()?;
        return Ok(AttrValue::Dict(entries));
    }
    anyhow::bail!("a `{}` cannot be an attribute value", value.get_type())
}
