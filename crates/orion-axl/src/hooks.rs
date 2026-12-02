//! The `configure`, `imports` and `resolve` callbacks, called on a [`Worker`]
//! with the calling convention of [`crate::generate`].
//!
//! - `configure(ctx)` runs once per directory, parents first. It reads
//!   `ctx.rel`, `ctx.config`, `ctx.directives` (this directory's directives
//!   that the language declares, each with `.key` and `.value`, in file order),
//!   `ctx.build_file` and `ctx.should_fix` (whether destructive fixes are
//!   allowed), and writes `ctx.data`, which starts as the parent directory's.
//!   What `ctx.data` holds when the callback returns is what the directory's
//!   other callbacks and its subdirectories see.
//! - `imports(ctx, rule)` reports how other rules may import `rule`, a rule of
//!   one of the language's kinds, with an `orion.Indexed`, or None when it
//!   cannot be imported.
//! - `resolve(ctx, rule)` sets the resolve attributes of a generated rule with
//!   `rule.set_attr(key, value)`. `rule` holds the attributes `generate`
//!   gave it, `orion.Import` placeholders included, and its private data.
//!
//! The `imports` and `resolve` ctx has `ctx.rel`, `ctx.config`, `ctx.data`,
//! `ctx.label` (the rule's label) and `ctx.files` (the regular files of its
//! package), and the methods `ctx.override`,
//! `ctx.relative` and, in `resolve`, `ctx.find`; every ctx has
//! `ctx.apparent_name`, `ctx.extract` and `ctx.has_file`. The methods ask
//! the core (see [`crate::host`]).

use std::sync::{Arc, Mutex};

use allocative::Allocative;
use derive_more::Display;
use starlark::environment::{Methods, MethodsBuilder, MethodsStatic};
use starlark::starlark_module;
use starlark::values::none::NoneOr;
use starlark::values::structs::AllocStruct;
use starlark::values::{
    Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Trace, Value, ValueLike, starlark_value,
};

use crate::generate::{
    AttrValue, CallbackError, Worker, alloc_build_file, alloc_dict, alloc_struct, dict_entries,
};
use crate::host::HostRef;
use crate::language::{Hook, LanguageSpec};
use crate::values::{FindResult, Indexed};
use crate::view::{BuildFileView, Rule, RuleView};

/// The input of one `configure` call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigureRequest {
    pub rel: String,
    /// The language's typed directive values in this directory.
    pub config: Vec<(String, AttrValue)>,
    /// This directory's directives the language declares, in file order.
    pub directives: Vec<(String, String)>,
    /// The parent directory's `ctx.data`.
    pub data: Vec<(String, AttrValue)>,
    pub build_file: Option<Arc<BuildFileView>>,
    /// Whether the run allows destructive fixes, `ctx.should_fix`.
    pub should_fix: bool,
    pub host: HostRef,
}

/// What a `configure` call left in `ctx.data`, and what it printed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigureOutput {
    pub data: Vec<(String, AttrValue)>,
    pub prints: Vec<String>,
}

/// The input of one `imports` or `resolve` call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuleRequest {
    /// The directory of the rule's BUILD file.
    pub rel: String,
    pub config: Vec<(String, AttrValue)>,
    pub data: Vec<(String, AttrValue)>,
    pub rule: Arc<RuleView>,
    /// The rule's label, absolute, `ctx.label`.
    pub label: String,
    /// The regular files of the rule's package, `ctx.files`, each relative
    /// to it, those of subdirectories in the package included.
    pub files: Arc<Vec<String>>,
    pub host: HostRef,
}

/// What an `imports` call reported.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportsOutput {
    /// None when the rule cannot be imported.
    pub indexed: Option<Indexed>,
    pub prints: Vec<String>,
}

/// The attributes a `resolve` call set, in call order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolveOutput {
    pub attrs: Vec<(String, AttrValue)>,
    pub prints: Vec<String>,
}

/// The `ctx` of a `configure` call.
#[derive(Debug, Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("orion.ConfigureContext")]
pub struct ConfigureContext<'v> {
    rel: Value<'v>,
    config: Value<'v>,
    directives: Value<'v>,
    data: Value<'v>,
    build_file: Value<'v>,
    should_fix: bool,
    #[trace(static)]
    #[allocative(skip)]
    host: HostRef,
}

#[starlark_value(type = "orion.ConfigureContext")]
impl<'v> StarlarkValue<'v> for ConfigureContext<'v> {
    fn get_attr(&self, attr: &str, _heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "rel" => Some(self.rel),
            "config" => Some(self.config),
            "directives" => Some(self.directives),
            "data" => Some(self.data),
            "build_file" => Some(self.build_file),
            "should_fix" => Some(Value::new_bool(self.should_fix)),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        ["rel", "config", "directives", "data", "build_file", "should_fix"]
            .map(str::to_owned)
            .to_vec()
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("orion_configure_context", configure_context_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn configure_context_methods(registry: &mut MethodsBuilder) {
    /// The apparent name `MODULE.bazel` gives module `module`, or `""` when
    /// it does not depend on it.
    fn apparent_name<'v>(this: Value<'v>, #[starlark(require = pos)] module: &str) -> anyhow::Result<String> {
        let this = this
            .downcast_ref::<ConfigureContext>()
            .expect("orion.ConfigureContext methods are called on one");
        Ok(this.host.0.apparent_name(module))
    }

    /// The result of the language's extraction `key` on the file `path`,
    /// relative to the repository root, or None when it does not exist.
    fn extract<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] key: &str,
        #[starlark(require = pos)] path: &str,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        let this = this
            .downcast_ref::<ConfigureContext>()
            .expect("orion.ConfigureContext methods are called on one");
        crate::host::ctx_extract(&this.host, key, path, heap)
    }

    /// Whether the walk found the regular file `path`, relative to the
    /// repository root.
    fn has_file<'v>(this: Value<'v>, #[starlark(require = pos)] path: &str) -> anyhow::Result<bool> {
        let this = this
            .downcast_ref::<ConfigureContext>()
            .expect("orion.ConfigureContext methods are called on one");
        this.host.0.has_file(path).map_err(anyhow::Error::msg)
    }
}

/// The `ctx` of an `imports` or `resolve` call.
#[derive(Debug, Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("orion.RuleContext")]
pub struct RuleContext<'v> {
    rel: Value<'v>,
    config: Value<'v>,
    data: Value<'v>,
    label: Value<'v>,
    files: Value<'v>,
    #[trace(static)]
    #[allocative(skip)]
    host: HostRef,
}

#[starlark_value(type = "orion.RuleContext")]
impl<'v> StarlarkValue<'v> for RuleContext<'v> {
    fn get_attr(&self, attr: &str, _heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "rel" => Some(self.rel),
            "config" => Some(self.config),
            "data" => Some(self.data),
            "label" => Some(self.label),
            "files" => Some(self.files),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        ["rel", "config", "data", "label", "files"].map(str::to_owned).to_vec()
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("orion_rule_context", rule_context_methods);
        Some(RES.methods())
    }
}

impl<'v> RuleContext<'v> {
    fn of(value: Value<'v>) -> &'v RuleContext<'v> {
        value
            .downcast_ref::<RuleContext>()
            .expect("orion.RuleContext methods are called on one")
    }
}

#[starlark_module]
fn rule_context_methods(registry: &mut MethodsBuilder) {
    /// The apparent name `MODULE.bazel` gives module `module`, or `""` when
    /// it does not depend on it.
    fn apparent_name<'v>(this: Value<'v>, #[starlark(require = pos)] module: &str) -> anyhow::Result<String> {
        Ok(RuleContext::of(this).host.0.apparent_name(module))
    }

    /// The label, absolute, that a `resolve` or `resolve_regexp` directive in
    /// effect gives import `imp` of language `lang` from this language's
    /// rules, or None.
    fn r#override<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] lang: &str,
        #[starlark(require = pos)] imp: &str,
    ) -> anyhow::Result<NoneOr<String>> {
        let found = RuleContext::of(this).host.0.override_label(lang, imp).map_err(anyhow::Error::msg)?;
        Ok(NoneOr::from_option(found))
    }

    /// The indexed rules of this language, or of language `provider`, that
    /// provide import `imp` of language `lang`, as `orion.FindResult`s with
    /// absolute labels, in index order. A result whose `self_import` is True is the rule being
    /// resolved, or one embedding it.
    fn find<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] lang: &str,
        #[starlark(require = pos)] imp: &str,
        #[starlark(require = named, default = NoneOr::None)] provider: NoneOr<String>,
    ) -> anyhow::Result<Vec<FindResult>> {
        let host = &RuleContext::of(this).host.0;
        let found = match provider.into_option() {
            None => host.find(lang, imp),
            Some(p) => host.find_provided(lang, imp, &p),
        }
        .map_err(anyhow::Error::msg)?;
        Ok(found
            .into_iter()
            .map(|f| FindResult {
                label: f.label,
                embeds: f.embeds,
                self_import: f.self_import,
            })
            .collect())
    }

    /// `label` as written in the rule's package: relative to its repository
    /// and, within the package, just `:name`.
    fn relative<'v>(this: Value<'v>, #[starlark(require = pos)] label: &str) -> anyhow::Result<String> {
        RuleContext::of(this).host.0.relative(label).map_err(anyhow::Error::msg)
    }

    /// The result of the language's extraction `key` on the file `path`,
    /// relative to the repository root, or None when it does not exist.
    fn extract<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] key: &str,
        #[starlark(require = pos)] path: &str,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        crate::host::ctx_extract(&RuleContext::of(this).host, key, path, heap)
    }

    /// Whether the walk found the regular file `path`, relative to the
    /// repository root.
    fn has_file<'v>(this: Value<'v>, #[starlark(require = pos)] path: &str) -> anyhow::Result<bool> {
        RuleContext::of(this).host.0.has_file(path).map_err(anyhow::Error::msg)
    }
}

impl<'v, 'a, 'e> Worker<'v, 'a, 'e> {
    /// Call `language`'s `configure` callback. A language without one passes
    /// the parent's data on unchanged.
    pub fn configure(
        &mut self,
        language: &LanguageSpec,
        request: &ConfigureRequest,
    ) -> Result<ConfigureOutput, CallbackError> {
        let Some(callback) = language.callback(Hook::Configure) else {
            return Ok(ConfigureOutput {
                data: request.data.clone(),
                prints: Vec::new(),
            });
        };
        let heap = self.eval.heap();
        let data = alloc_dict(heap, &request.data);
        let directives = heap.alloc(
            request
                .directives
                .iter()
                .map(|(key, value)| {
                    heap.alloc(AllocStruct([
                        ("key", heap.alloc(key.as_str())),
                        ("value", heap.alloc(value.as_str())),
                    ]))
                })
                .collect::<Vec<_>>(),
        );
        let ctx = heap.alloc_complex_no_freeze(ConfigureContext {
            rel: heap.alloc(request.rel.as_str()),
            config: alloc_struct(heap, &request.config),
            directives,
            data,
            build_file: alloc_build_file(heap, &request.build_file),
            should_fix: request.should_fix,
            host: request.host.clone(),
        });
        let result = self.eval.eval_function(callback.on(heap), &[ctx], &[]);
        let prints = self.prints.take();
        let fail = |message: String, prints: Vec<String>| CallbackError {
            language: language.name.clone(),
            hook: Hook::Configure,
            message,
            prints,
        };
        match result {
            Err(e) => Err(fail(e.to_string(), prints)),
            Ok(v) if !v.is_none() => Err(fail(
                format!(
                    "configure returned `{}`; write ctx.data and return None",
                    v.get_type()
                ),
                prints,
            )),
            Ok(_) => match dict_entries(data) {
                Ok(data) => Ok(ConfigureOutput { data, prints }),
                Err(e) => Err(fail(e.to_string(), prints)),
            },
        }
    }

    /// Call `language`'s `imports` callback. A language without one indexes
    /// nothing.
    pub fn imports(
        &mut self,
        language: &LanguageSpec,
        request: &RuleRequest,
    ) -> Result<ImportsOutput, CallbackError> {
        let Some(callback) = language.callback(Hook::Imports) else {
            return Ok(ImportsOutput::default());
        };
        let heap = self.eval.heap();
        let ctx = rule_context(heap, request);
        let rule = heap.alloc(Rule {
            view: request.rule.clone(),
            edits: None,
        });
        let result = self.eval.eval_function(callback.on(heap), &[ctx, rule], &[]);
        let prints = self.prints.take();
        let fail = |message: String, prints: Vec<String>| CallbackError {
            language: language.name.clone(),
            hook: Hook::Imports,
            message,
            prints,
        };
        match result {
            Err(e) => Err(fail(e.to_string(), prints)),
            Ok(v) if v.is_none() => Ok(ImportsOutput {
                indexed: None,
                prints,
            }),
            Ok(v) => match v.downcast_ref::<Indexed>() {
                Some(indexed) => Ok(ImportsOutput {
                    indexed: Some(indexed.clone()),
                    prints,
                }),
                None => Err(fail(
                    format!(
                        "imports returned `{}`; return an orion.Indexed or None",
                        v.get_type()
                    ),
                    prints,
                )),
            },
        }
    }

    /// Call `language`'s `resolve` callback. A language without one sets
    /// nothing.
    pub fn resolve(
        &mut self,
        language: &LanguageSpec,
        request: &RuleRequest,
    ) -> Result<ResolveOutput, CallbackError> {
        let Some(callback) = language.callback(Hook::Resolve) else {
            return Ok(ResolveOutput::default());
        };
        let heap = self.eval.heap();
        let ctx = rule_context(heap, request);
        let edits = Arc::new(Mutex::new(Vec::new()));
        let rule = heap.alloc(Rule {
            view: request.rule.clone(),
            edits: Some(edits.clone()),
        });
        let result = self.eval.eval_function(callback.on(heap), &[ctx, rule], &[]);
        let prints = self.prints.take();
        let fail = |message: String, prints: Vec<String>| CallbackError {
            language: language.name.clone(),
            hook: Hook::Resolve,
            message,
            prints,
        };
        match result {
            Err(e) => Err(fail(e.to_string(), prints)),
            Ok(v) if !v.is_none() => Err(fail(
                format!(
                    "resolve returned `{}`; set attributes with rule.set_attr and return None",
                    v.get_type()
                ),
                prints,
            )),
            Ok(_) => Ok(ResolveOutput {
                attrs: std::mem::take(&mut *edits.lock().unwrap()),
                prints,
            }),
        }
    }
}

fn rule_context<'v>(heap: Heap<'v>, request: &RuleRequest) -> Value<'v> {
    heap.alloc_complex_no_freeze(RuleContext {
        rel: heap.alloc(request.rel.as_str()),
        config: alloc_struct(heap, &request.config),
        data: alloc_dict(heap, &request.data),
        label: heap.alloc(request.label.as_str()),
        files: heap.alloc(request.files.iter().map(String::as_str).collect::<Vec<_>>()),
        host: request.host.clone(),
    })
}
