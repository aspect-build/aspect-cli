//! `generate.language(...)`: the value an extension module exports, and the
//! [`LanguageSpec`] the core reads from it once the module is frozen.
//!
//! A [`Language`] lives on the extension module's heap while the module
//! evaluates, holding its callbacks as Starlark values; freezing the module
//! turns it into a [`FrozenLanguage`]. The core only ever sees the frozen form:
//! [`LanguageSpec::from_value`] copies its plain data out and keeps each
//! callback as a [`Callback`], a frozen function handle that may be called from
//! any thread (see [`crate::generate`]).

use std::sync::Arc;

use allocative::Allocative;
use derive_more::Display;
use starlark::starlark_simple_value;
use starlark::values::{
    Freeze, FreezeResult, Freezer, FrozenValue, Heap, NoSerialize, OwnedFrozenValue,
    ProvidesStaticType, StarlarkValue, Trace, Tracer, Value, ValueLike, starlark_value,
};

use crate::values::{DirectiveSpec, ExtractSpec, KindSpec, SourceMatcher};

/// The optional callbacks a language may supply, in the order
/// `generate.language(...)` takes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Display, Allocative)]
pub enum Hook {
    #[display("configure")]
    Configure,
    #[display("fix")]
    Fix,
    #[display("generate_rules")]
    GenerateRules,
    #[display("imports")]
    Imports,
    #[display("resolve")]
    Resolve,
    #[display("skip")]
    Skip,
    #[display("find")]
    Find,
    #[display("fallback")]
    Fallback,
    #[display("on_start")]
    OnStart,
    #[display("on_resolve")]
    OnResolve,
    #[display("on_finish")]
    OnFinish,
}

impl Hook {
    /// Every hook, in declaration order.
    pub const ALL: [Hook; 11] = [
        Hook::Configure,
        Hook::Fix,
        Hook::GenerateRules,
        Hook::Imports,
        Hook::Resolve,
        Hook::Skip,
        Hook::Find,
        Hook::Fallback,
        Hook::OnStart,
        Hook::OnResolve,
        Hook::OnFinish,
    ];
}

/// A language's plain data, validated by `generate.language(...)`. Maps keep the
/// order the extension wrote them in.
#[derive(Debug, Clone, PartialEq, Eq, Allocative)]
pub struct LanguageData {
    pub name: String,
    pub api: i32,
    pub kinds: Vec<KindSpec>,
    pub directives: Vec<(String, DirectiveSpec)>,
    pub sources: Vec<(String, SourceMatcher)>,
    pub extract: Vec<(String, ExtractSpec)>,
    /// Whether the language generates `generate.Glob` values for attributes
    /// its kinds merge, which makes a run over the whole repository migrate
    /// it to generator-owned globs.
    pub generates_globs: bool,
    /// Whether the language resolves as a Gazelle language: its `resolve`
    /// and `resolve_regexp` directives match by its name alone, and only
    /// its own lookups, or one naming it as the provider, read the rules it
    /// indexes. Otherwise it resolves as aspect-gazelle's orion host
    /// resolved for its extensions.
    pub gazelle_resolution: bool,
    /// Whether a package the run indexes but does not update is indexed by
    /// calling the language's `generate_rules` there and keeping what it
    /// provides.
    pub index_with_generate_rules: bool,
}

/// `generate.language(...)` while its module evaluates.
#[derive(Debug, Clone, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.Language({:?})", data.name)]
pub struct Language<'v> {
    pub(crate) data: LanguageData,
    #[allocative(skip)]
    pub(crate) hooks: Vec<(Hook, Value<'v>)>,
}

unsafe impl<'v> Trace<'v> for Language<'v> {
    fn trace(&mut self, tracer: &Tracer<'v>) {
        for (_, callback) in &mut self.hooks {
            callback.trace(tracer);
        }
    }
}

impl<'v> starlark::values::AllocValue<'v> for Language<'v> {
    fn alloc_value(self, heap: Heap<'v>) -> Value<'v> {
        heap.alloc_complex(self)
    }
}

impl<'v> Freeze for Language<'v> {
    type Frozen = FrozenLanguage;
    fn freeze(self, freezer: &Freezer) -> FreezeResult<FrozenLanguage> {
        let hooks = self
            .hooks
            .into_iter()
            .map(|(hook, callback)| Ok((hook, callback.freeze(freezer)?)))
            .collect::<FreezeResult<_>>()?;
        Ok(FrozenLanguage {
            data: self.data,
            hooks,
        })
    }
}

#[starlark_value(type = "generate.Language")]
impl<'v> StarlarkValue<'v> for Language<'v> {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        language_attr(&self.data, attr, heap)
    }

    fn dir_attr(&self) -> Vec<String> {
        language_dir_attr()
    }
}

/// `generate.language(...)` once its module is frozen.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.Language({:?})", data.name)]
pub struct FrozenLanguage {
    pub(crate) data: LanguageData,
    #[allocative(skip)]
    pub(crate) hooks: Vec<(Hook, FrozenValue)>,
}

starlark_simple_value!(FrozenLanguage);

#[starlark_value(type = "generate.Language")]
impl<'v> StarlarkValue<'v> for FrozenLanguage {
    type Canonical = Language<'v>;

    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        language_attr(&self.data, attr, heap)
    }

    fn dir_attr(&self) -> Vec<String> {
        language_dir_attr()
    }
}

fn language_attr<'v>(data: &LanguageData, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
    match attr {
        "name" => Some(heap.alloc(data.name.as_str())),
        "api" => Some(heap.alloc(data.api)),
        _ => None,
    }
}

fn language_dir_attr() -> Vec<String> {
    vec!["name".to_owned(), "api".to_owned()]
}

/// A callback of a loaded language: a frozen function and the heap that keeps
/// it alive. `Send` and `Sync`, so worker threads share one.
#[derive(Debug, Clone)]
pub struct Callback {
    pub(crate) function: OwnedFrozenValue,
}

impl Callback {
    /// The function on `heap`, which from then on keeps the function's own
    /// heap alive.
    pub(crate) fn on<'v>(&self, heap: Heap<'v>) -> Value<'v> {
        heap.access_owned_frozen_value(&self.function)
    }
}

/// A loaded language, as the core reads it: the validated data of its
/// `generate.language(...)` call and its callbacks.
#[derive(Debug, Clone)]
pub struct LanguageSpec {
    pub name: String,
    pub api: i32,
    pub kinds: Vec<KindSpec>,
    pub directives: Vec<(String, DirectiveSpec)>,
    pub sources: Vec<(String, SourceMatcher)>,
    pub extract: Vec<(String, ExtractSpec)>,
    /// See [`LanguageData::generates_globs`].
    pub generates_globs: bool,
    /// See [`LanguageData::gazelle_resolution`].
    pub gazelle_resolution: bool,
    /// See [`LanguageData::index_with_generate_rules`].
    pub index_with_generate_rules: bool,
    callbacks: Vec<(Hook, Callback)>,
    /// The names of `kinds`, shared by every call's `ctx.targets`.
    kind_names: Arc<Vec<String>>,
    /// The names of `kinds` declared with `qualified_map_kind`.
    qualified_kind_names: Arc<Vec<String>>,
}

impl LanguageSpec {
    /// The spec of `value`, an exported `generate.language(...)` of a frozen
    /// module. Refuses any other value, and an API version this CLI cannot
    /// run.
    pub fn from_value(value: &OwnedFrozenValue) -> anyhow::Result<Self> {
        let Some(language) = value.value().downcast_ref::<FrozenLanguage>() else {
            anyhow::bail!(
                "expected a generate.language(...) value, got `{}`",
                value.value().get_type()
            );
        };
        crate::api::check(&language.data.name, language.data.api)?;
        let callbacks = language
            .hooks
            .iter()
            .map(|(hook, function)| {
                let function = value.map(|_| *function);
                (*hook, Callback { function })
            })
            .collect();
        let LanguageData {
            name,
            api,
            kinds,
            directives,
            sources,
            extract,
            generates_globs,
            gazelle_resolution,
            index_with_generate_rules,
        } = language.data.clone();
        Ok(LanguageSpec {
            kind_names: Arc::new(kinds.iter().map(|k| k.name.clone()).collect()),
            qualified_kind_names: Arc::new(
                kinds
                    .iter()
                    .filter(|k| k.qualified_map_kind)
                    .map(|k| k.name.clone())
                    .collect(),
            ),
            name,
            api,
            kinds,
            directives,
            sources,
            extract,
            generates_globs,
            gazelle_resolution,
            index_with_generate_rules,
            callbacks,
        })
    }

    /// The callback for `hook`, when the language supplies one.
    pub fn callback(&self, hook: Hook) -> Option<&Callback> {
        self.callbacks
            .iter()
            .find_map(|(h, callback)| (*h == hook).then_some(callback))
    }

    /// The hooks the language supplies, in declaration order.
    pub fn hooks(&self) -> impl Iterator<Item = Hook> + '_ {
        self.callbacks.iter().map(|(hook, _)| *hook)
    }

    /// The names of the kinds the language declares.
    pub(crate) fn kind_names(&self) -> Arc<Vec<String>> {
        self.kind_names.clone()
    }

    /// The names of the kinds the language declares with
    /// `qualified_map_kind`.
    pub(crate) fn qualified_kind_names(&self) -> Arc<Vec<String>> {
        self.qualified_kind_names.clone()
    }

    /// The kind named `name`, when the language declares it.
    pub fn kind(&self, name: &str) -> Option<&KindSpec> {
        self.kinds.iter().find(|kind| kind.name == name)
    }
}

/// Whether `name` is a lower-case identifier, as language names, directive
/// names and group keys must be.
pub(crate) fn is_lower_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Validate and assemble a language from the arguments of
/// `generate.language(...)`.
pub(crate) fn new_language<'v>(
    data: LanguageData,
    hooks: Vec<(Hook, Value<'v>)>,
) -> anyhow::Result<Language<'v>> {
    let name = &data.name;
    if !is_lower_identifier(name) {
        anyhow::bail!(
            "generate.language: name {name:?} must start with a lower-case letter and \
             contain only lower-case letters, digits and `_`"
        );
    }
    crate::api::check(name, data.api)?;
    let mut seen = std::collections::BTreeSet::new();
    for kind in &data.kinds {
        if !seen.insert(kind.name.as_str()) {
            anyhow::bail!(
                "generate.language `{name}`: kind `{}` is declared twice",
                kind.name
            );
        }
    }
    for (what, keys) in [
        (
            "directive",
            data.directives.iter().map(|(k, _)| k).collect::<Vec<_>>(),
        ),
        (
            "source group",
            data.sources.iter().map(|(k, _)| k).collect(),
        ),
        ("extract key", data.extract.iter().map(|(k, _)| k).collect()),
    ] {
        for key in keys {
            if !is_lower_identifier(key) {
                anyhow::bail!(
                    "generate.language `{name}`: {what} {key:?} must start with a lower-case \
                     letter and contain only lower-case letters, digits and `_`"
                );
            }
        }
    }
    Ok(Language { data, hooks })
}
