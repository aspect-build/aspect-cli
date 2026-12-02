//! The `configure`, `imports` and `resolve` callbacks, called on a [`Worker`]
//! with the calling convention of [`crate::generate`].
//!
//! - `configure(ctx)` runs once per directory, parents first. It reads
//!   `ctx.rel`, `ctx.config`, `ctx.directives` (this directory's directives
//!   that the language declares, each with `.key` and `.value`, in file order)
//!   and `ctx.build_file`, and writes `ctx.data`, which starts as the parent
//!   directory's. What `ctx.data` holds when the callback returns is what the
//!   directory's other callbacks and its subdirectories see.
//! - `imports(ctx, rule)` reports how other rules may import `rule`, a rule of
//!   one of the language's kinds, with an `orion.Indexed`, or None when it
//!   cannot be imported.
//! - `resolve(ctx, rule)` sets the resolve attributes of a generated rule with
//!   `rule.set_attr(key, value)`. `rule` holds the attributes `generate`
//!   gave it, `orion.Import` placeholders included.

use std::sync::{Arc, Mutex};

use allocative::Allocative;
use derive_more::Display;
use starlark::values::structs::AllocStruct;
use starlark::values::{
    Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Trace, Value, ValueLike, starlark_value,
};

use crate::generate::{
    AttrValue, CallbackError, Worker, alloc_build_file, alloc_dict, alloc_struct, dict_entries,
};
use crate::language::{Hook, LanguageSpec};
use crate::values::Indexed;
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
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        ["rel", "config", "directives", "data", "build_file"]
            .map(str::to_owned)
            .to_vec()
    }
}

/// The `ctx` of an `imports` or `resolve` call.
#[derive(Debug, Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("orion.RuleContext")]
pub struct RuleContext<'v> {
    rel: Value<'v>,
    config: Value<'v>,
    data: Value<'v>,
}

#[starlark_value(type = "orion.RuleContext")]
impl<'v> StarlarkValue<'v> for RuleContext<'v> {
    fn get_attr(&self, attr: &str, _heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "rel" => Some(self.rel),
            "config" => Some(self.config),
            "data" => Some(self.data),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        ["rel", "config", "data"].map(str::to_owned).to_vec()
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
    })
}
