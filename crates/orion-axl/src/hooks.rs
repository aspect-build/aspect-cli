//! Every callback but `generate_rules`, called on a [`Worker`] with the calling
//! convention of [`crate::generate`].
//!
//! - `configure(ctx)` runs once per directory, parents first. It reads
//!   `ctx.rel`, `ctx.config`, `ctx.directives` (this directory's directives
//!   that the language declares, each with `.key` and `.value`, in file order),
//!   `ctx.build_file`, `ctx.should_fix` (whether destructive fixes are
//!   allowed) and `ctx.repos` (the repository rules of the run's repository
//!   configuration: Gazelle's `-repo_config` file, else the WORKSPACE file,
//!   with its `# gazelle:repository` directives, as `generate.Rule`s),
//!   `ctx.build_file_names` (the names a BUILD file may have here, the first
//!   naming new ones), `ctx.index` (which directories the run indexes:
//!   `all`, `lazy` or `none`) and `ctx.repo_root` (the repository root's
//!   absolute path), and writes `ctx.data`, which starts as the parent
//!   directory's. `ctx.other_config(lang)` reads another language's typed
//!   directive values and `ctx.set_other_config(lang, key, value)` sets one
//!   for this directory and those below, as a Gazelle language sets another's
//!   configuration (rules_buf's sets proto's `strip_import_prefix` at a buf
//!   module's root); see [`OtherConfigs`].
//!   What `ctx.data` holds when the callback returns is what the directory's
//!   other callbacks and its subdirectories see; values inherited from the
//!   parent are frozen ([`crate::data`]).
//! - `fix(ctx)` runs in each updated directory with a BUILD file, before any
//!   language generates there. `ctx.build_file` is editable (see
//!   [`crate::view::FileEdit`]); `ctx.should_fix` says whether destructive
//!   fixes are allowed. It also reads `ctx.rel`, `ctx.config` and `ctx.data`.
//! - `imports(ctx, rule)` reports how other rules may import `rule`, a rule of
//!   one of the language's kinds, with a `generate.Indexed`, or None when it
//!   cannot be imported.
//! - `resolve(ctx, rule)` sets the resolve attributes of a generated rule with
//!   `rule.set_attr(key, value)`. `rule` holds the attributes `generate_rules`
//!   gave it, `generate.Import` placeholders included, and its private data. A
//!   language without one gets `resolution.resolve_rule` of
//!   `@aspect//generate/resolve.axl`, and placeholders left in what a `resolve` sets are
//!   replaced by that library's `resolve_value`.
//! - `skip(ctx, imp)`, `fallback(ctx, imp)` and `find(ctx, lang, imp)` are
//!   steps of the resolution chain, called from AXL (`ctx.language.skip`,
//!   `ctx.language.fallback`, `ctx.finders`), never by the core directly.
//!   `find` gets the language asking and a `generate.ImportSpec`, and returns
//!   `generate.FindResult`s.
//! - `on_start(ctx)`, `on_resolve(ctx)` and `on_finish(ctx)` run once per
//!   run: before the walk, before resolution, and after the files are
//!   written. Their ctx has `ctx.config`, the language's root directive
//!   values, and `ctx.failing`, the messages of the errors of severity
//!   `failing` the language has reported so far in the run, in run order.
//!   The core holds those errors back and logs them after the language's
//!   `on_finish`, together, as a Gazelle language that collects errors logs
//!   them once it has resolved every rule; `on_finish` can put a line such
//!   as gazelle_cc's `Found N error(s):` before them.
//!
//! The `imports`, `resolve` and `find` ctx is a `generate.RuleContext`:
//! `ctx.rel`, `ctx.config`, `ctx.data`, `ctx.label` (the rule's label),
//! `ctx.files` (the regular files of its package) and `ctx.language` (the
//! language's `name` and its `skip` and `fallback` callbacks, or None), with
//! the primitives of resolution as methods: `ctx.override`, `ctx.find`
//! (the index is one for every language: a lookup reads the rules of every
//! language but another `gazelle_resolution` one's, or those of one
//! `provider` language; the core resolves the deferred providers it meets),
//! `ctx.finders`, `ctx.is_self`
//! and `ctx.relative`. Every ctx has `ctx.apparent_name` and `ctx.report`;
//! the `configure`, `generate_rules` and rule ctx have `ctx.extract` and
//! `ctx.has_file`, the `configure` ctx `ctx.list_dir` and
//! `ctx.read_build_file`, and the `generate_rules` and rule ctx `ctx.dir`. The
//! methods ask the core (see [`crate::host`]).

use std::cell::RefCell;
use std::sync::{Arc, Mutex, OnceLock};

use allocative::Allocative;
use derive_more::Display;
use starlark::environment::{Methods, MethodsBuilder, MethodsStatic};
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::values::list::{AllocList, ListRef, UnpackList};
use starlark::values::none::{NoneOr, NoneType};
use starlark::values::structs::AllocStruct;
use starlark::values::{
    Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Trace, Value, ValueLike, starlark_value,
};

use crate::data::Data;
use crate::generate::{
    AttrValue, CallbackError, Worker, alloc_build_file, alloc_files, alloc_struct, attr_value,
    frozen_data,
};
use crate::host::{FindQuery, HostRef};
use crate::language::{Callback, Hook, LanguageSpec};
use crate::report::{Message, UNRESOLVED_IMPORT};
use crate::values::{FindResult, ImportSpec, Indexed, lang_name};
use crate::view::{BuildFile, BuildFileView, FileEdit, Rule, RuleEdit, RuleView, alloc_value};

/// The input of one `configure` call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigureRequest {
    pub rel: String,
    /// The language's typed directive values in this directory.
    pub config: Vec<(String, AttrValue)>,
    /// This directory's directives the language declares, in file order.
    pub directives: Vec<(String, String)>,
    /// The parent directory's `ctx.data`.
    pub data: Data,
    pub build_file: Option<Arc<BuildFileView>>,
    /// Whether the run allows destructive fixes, `ctx.should_fix`.
    pub should_fix: bool,
    /// The repository rules of the run's repository configuration,
    /// `ctx.repos`.
    pub repos: Arc<Vec<Arc<RuleView>>>,
    /// Whether the repository builds with Bzlmod, `ctx.bzlmod`.
    pub bzlmod: bool,
    /// The file names a BUILD file may have in this directory, the first
    /// naming new files, `ctx.build_file_names`.
    pub build_file_names: Vec<String>,
    /// Which directories the run indexes: `all`, `lazy` or `none`,
    /// `ctx.index`.
    pub index: String,
    /// The repository root's absolute path, `ctx.repo_root`.
    pub repo_root: String,
    /// The other languages' typed directive values, `ctx.other_config`.
    pub others: OtherConfigs,
    pub host: HostRef,
}

/// The typed directive values of every language of the run as one
/// `configure` call sees them: this directory's for a language that
/// configured it earlier in run order, the values it starts from for one
/// that configures it later. Gazelle's languages see each other's
/// configuration the same way, as each language's `Configure` takes the
/// parent's and makes it this directory's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OtherConfigs {
    /// The languages' names, in run order; the calling language's included.
    pub names: Arc<Vec<String>>,
    /// Each language's values, in the order of `names`.
    pub values: Vec<Arc<Vec<(String, AttrValue)>>>,
}

/// A directive value one language's `configure` set for another, with
/// `ctx.set_other_config`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigWrite {
    pub lang: String,
    pub key: String,
    pub value: AttrValue,
}

/// What a `configure` call left in `ctx.data`, the values it set for other
/// languages, in call order, and what it said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigureOutput {
    pub data: Data,
    pub writes: Vec<ConfigWrite>,
    pub messages: Vec<Message>,
}

/// The input of one `fix` call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FixRequest {
    pub rel: String,
    pub config: Vec<(String, AttrValue)>,
    pub data: Data,
    /// The directory's BUILD file, which the callback may edit.
    pub build_file: Arc<BuildFileView>,
    pub should_fix: bool,
    pub host: HostRef,
}

/// The edits a `fix` call made, in call order, and what it said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FixOutput {
    pub edits: Vec<FileEdit>,
    pub messages: Vec<Message>,
}

/// The input of an `on_start`, `on_resolve` or `on_finish` call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LifecycleRequest {
    /// The language's directive values at the repository root, before the
    /// root's own directives apply.
    pub config: Vec<(String, AttrValue)>,
    /// The messages of the errors of severity `failing` the language has
    /// reported so far in the run, `ctx.failing`.
    pub failing: Vec<String>,
    pub host: HostRef,
}

/// What a lifecycle call said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LifecycleOutput {
    pub messages: Vec<Message>,
}

/// A language whose `find` callback `ctx.finders` calls, with its
/// configuration in the directory of the rule being resolved.
#[derive(Debug, Clone)]
pub struct Finder {
    pub language: LanguageSpec,
    pub config: Vec<(String, AttrValue)>,
    pub data: Data,
}

impl PartialEq for Finder {
    fn eq(&self, other: &Self) -> bool {
        self.language.name == other.language.name
            && self.config == other.config
            && self.data == other.data
    }
}

impl Eq for Finder {}

/// The input of one `imports` or `resolve` call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuleRequest {
    /// The directory of the rule's BUILD file.
    pub rel: String,
    pub config: Vec<(String, AttrValue)>,
    pub data: Data,
    pub rule: Arc<RuleView>,
    /// The rule's label, absolute, `ctx.label`.
    pub label: String,
    /// The regular files of the rule's package, `ctx.files`, each relative
    /// to it, those of subdirectories in the package included.
    pub files: Arc<Vec<String>>,
    /// The languages enabled in the directory that have a `find` callback,
    /// in run order; what `ctx.finders` asks. Shared by a directory's rules.
    pub finders: Arc<Vec<Finder>>,
    pub host: HostRef,
}

/// What an `imports` call reported.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportsOutput {
    /// None when the rule cannot be imported.
    pub indexed: Option<Indexed>,
    pub messages: Vec<Message>,
}

/// The attributes a `resolve` call set, in call order, placeholders
/// resolved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolveOutput {
    pub attrs: Vec<(String, AttrValue)>,
    pub messages: Vec<Message>,
}

/// `ctx.report` on any ctx; see [`crate::report`].
fn report_method<'v>(
    eval: &mut Evaluator<'v, '_, '_>,
    severity: &str,
    message: &str,
    path: NoneOr<String>,
    code: NoneOr<Value<'v>>,
    plain: bool,
) -> anyhow::Result<NoneType> {
    crate::report::report(
        eval,
        severity,
        message,
        path.into_option(),
        code.into_option(),
        plain,
    )?;
    Ok(NoneType)
}

/// The `ctx` of a `configure` call.
#[derive(Debug, Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.ConfigureContext")]
pub struct ConfigureContext<'v> {
    rel: Value<'v>,
    config: Value<'v>,
    directives: Value<'v>,
    data: Value<'v>,
    build_file: Value<'v>,
    should_fix: bool,
    /// Allocated as `ctx.repos` only when read: most directories never read
    /// it, and a repository configuration can hold thousands of rules.
    #[trace(static)]
    #[allocative(skip)]
    repos: Arc<Vec<Arc<RuleView>>>,
    bzlmod: bool,
    build_file_names: Value<'v>,
    index: Value<'v>,
    repo_root: Value<'v>,
    /// The calling language's name.
    lang: String,
    #[trace(static)]
    #[allocative(skip)]
    others: OtherConfigs,
    #[trace(static)]
    #[allocative(skip)]
    writes: RefCell<Vec<ConfigWrite>>,
    #[trace(static)]
    #[allocative(skip)]
    host: HostRef,
}

impl ConfigureContext<'_> {
    /// The position of language `lang` in [`OtherConfigs`], or None.
    fn other_index(&self, lang: &str) -> Option<usize> {
        self.others.names.iter().position(|n| n == lang)
    }

    /// Language `i`'s values with this call's writes to it applied.
    fn other_values(&self, i: usize) -> Vec<(String, AttrValue)> {
        let lang = &self.others.names[i];
        let mut values = self.others.values[i].to_vec();
        for w in self.writes.borrow().iter().filter(|w| &w.lang == lang) {
            if let Some(v) = values.iter_mut().find(|(k, _)| *k == w.key) {
                v.1 = w.value.clone();
            }
        }
        values
    }
}

#[starlark_value(type = "generate.ConfigureContext")]
impl<'v> StarlarkValue<'v> for ConfigureContext<'v> {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "rel" => Some(self.rel),
            "config" => Some(self.config),
            "directives" => Some(self.directives),
            "data" => Some(self.data),
            "build_file" => Some(self.build_file),
            "should_fix" => Some(Value::new_bool(self.should_fix)),
            "repos" => Some(
                heap.alloc(
                    self.repos
                        .iter()
                        .map(|r| Rule::read_only(r.clone()))
                        .collect::<Vec<_>>(),
                ),
            ),
            "bzlmod" => Some(Value::new_bool(self.bzlmod)),
            "build_file_names" => Some(self.build_file_names),
            "index" => Some(self.index),
            "repo_root" => Some(self.repo_root),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        [
            "rel",
            "config",
            "directives",
            "data",
            "build_file",
            "should_fix",
            "repos",
            "bzlmod",
            "build_file_names",
            "index",
            "repo_root",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("orion_configure_context", configure_context_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn configure_context_methods(registry: &mut MethodsBuilder) {
    /// The apparent name `MODULE.bazel` gives module `module`, or `""` when
    /// it does not depend on it.
    fn apparent_name<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] module: &str,
    ) -> anyhow::Result<String> {
        let this = this
            .downcast_ref::<ConfigureContext>()
            .expect("generate.ConfigureContext methods are called on one");
        Ok(this.host.0.apparent_name(module))
    }

    /// The typed directive values of language `lang` as a struct, as
    /// `ctx.config` is the calling language's: this directory's when `lang`
    /// runs before the calling language, else the values it starts from here.
    /// None when the run has no language `lang`.
    fn other_config<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] lang: &str,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        let this = this
            .downcast_ref::<ConfigureContext>()
            .expect("generate.ConfigureContext methods are called on one");
        if lang == this.lang {
            anyhow::bail!("ctx.other_config({lang:?}) names the calling language; read ctx.config");
        }
        Ok(match this.other_index(lang) {
            Some(i) => alloc_struct(heap, &this.other_values(i)),
            None => Value::new_none(),
        })
    }

    /// Sets directive `key` of language `lang` to `value` in this directory,
    /// for it and the directories below, as if this directory's BUILD file set
    /// it before its own directives of `lang`; `ctx.other_config` sees it at
    /// once. The value has the directive's type: a string, a list of strings,
    /// a bool or an int.
    fn set_other_config<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] lang: &str,
        #[starlark(require = pos)] key: &str,
        #[starlark(require = pos)] value: Value<'v>,
    ) -> anyhow::Result<NoneType> {
        let this = this
            .downcast_ref::<ConfigureContext>()
            .expect("generate.ConfigureContext methods are called on one");
        if lang == this.lang {
            anyhow::bail!(
                "ctx.set_other_config({lang:?}, ...) names the calling language; write ctx.data"
            );
        }
        let Some(i) = this.other_index(lang) else {
            anyhow::bail!("ctx.set_other_config: the run has no language {lang:?}");
        };
        let Some(current) = this.others.values[i].iter().find(|(k, _)| k == key) else {
            anyhow::bail!("ctx.set_other_config: language {lang:?} declares no directive {key:?}");
        };
        let value = attr_value(value)?;
        let same_type = matches!(
            (&current.1, &value),
            (
                AttrValue::String(_) | AttrValue::None,
                AttrValue::String(_) | AttrValue::None
            ) | (AttrValue::Bool(_), AttrValue::Bool(_))
                | (AttrValue::Int(_), AttrValue::Int(_))
                | (AttrValue::List(_), AttrValue::List(_))
        );
        if !same_type {
            anyhow::bail!(
                "ctx.set_other_config: directive {key:?} of language {lang:?} does not take this value"
            );
        }
        this.writes.borrow_mut().push(ConfigWrite {
            lang: lang.to_owned(),
            key: key.to_owned(),
            value,
        });
        Ok(NoneType)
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
            .expect("generate.ConfigureContext methods are called on one");
        crate::host::ctx_extract(&this.host, key, path, heap)
    }

    /// Whether the walk found the regular file `path`, relative to the
    /// repository root.
    fn has_file<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] path: &str,
    ) -> anyhow::Result<bool> {
        let this = this
            .downcast_ref::<ConfigureContext>()
            .expect("generate.ConfigureContext methods are called on one");
        this.host.0.has_file(path).map_err(anyhow::Error::msg)
    }

    /// Report `message` with `severity` ("info", "warning", "error" or
    /// "failing"), about the file at `path` (relative to the repository
    /// root) when given; `code` names the message's cause with a failure
    /// code, or a list of them for a message that joins several. `plain`
    /// writes an "info" message alone, as `print()`: no log prefix, no path.
    fn report<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] severity: &str,
        #[starlark(require = pos)] message: &str,
        #[starlark(require = named, default = NoneOr::None)] path: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] code: NoneOr<Value<'v>>,
        #[starlark(require = named, default = false)] plain: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        report_method(eval, severity, message, path, code, plain)
    }

    /// The directory at `rel`, relative to the repository root, as the file
    /// system has it, without the walk's exclusions: a struct with `files`
    /// (entries that are not directories, symbolic links included) and
    /// `dirs`, each sorted; None when there is no such directory.
    fn list_dir<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] rel: &str,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        crate::fs::list_dir(&ConfigureContext::of(this).host, rel, heap)
    }

    /// The BUILD file at `path`, relative to the repository root, as a
    /// `generate.BuildFile`, or None when there is no such file or it does not
    /// parse.
    fn read_build_file<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] path: &str,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        crate::fs::read_build_file(&ConfigureContext::of(this).host, path, heap)
    }
}

impl<'v> ConfigureContext<'v> {
    fn of(value: Value<'v>) -> &'v ConfigureContext<'v> {
        value
            .downcast_ref::<ConfigureContext>()
            .expect("generate.ConfigureContext methods are called on one")
    }
}

/// The `ctx` of a `fix` call.
#[derive(Debug, Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.FixContext")]
pub struct FixContext<'v> {
    rel: Value<'v>,
    config: Value<'v>,
    data: Value<'v>,
    build_file: Value<'v>,
    should_fix: bool,
    #[trace(static)]
    #[allocative(skip)]
    host: HostRef,
}

#[starlark_value(type = "generate.FixContext")]
impl<'v> StarlarkValue<'v> for FixContext<'v> {
    fn get_attr(&self, attr: &str, _heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "rel" => Some(self.rel),
            "config" => Some(self.config),
            "data" => Some(self.data),
            "build_file" => Some(self.build_file),
            "should_fix" => Some(Value::new_bool(self.should_fix)),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        ["rel", "config", "data", "build_file", "should_fix"]
            .map(str::to_owned)
            .to_vec()
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("orion_fix_context", fix_context_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn fix_context_methods(registry: &mut MethodsBuilder) {
    /// The apparent name `MODULE.bazel` gives module `module`, or `""` when
    /// it does not depend on it.
    fn apparent_name<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] module: &str,
    ) -> anyhow::Result<String> {
        let this = this
            .downcast_ref::<FixContext>()
            .expect("generate.FixContext methods are called on one");
        Ok(this.host.0.apparent_name(module))
    }

    /// Report `message` with `severity` ("info", "warning", "error" or
    /// "failing"), about the file at `path` (relative to the repository
    /// root) when given; `code` names the message's cause with a failure
    /// code, or a list of them for a message that joins several. `plain`
    /// writes an "info" message alone, as `print()`: no log prefix, no path.
    fn report<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] severity: &str,
        #[starlark(require = pos)] message: &str,
        #[starlark(require = named, default = NoneOr::None)] path: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] code: NoneOr<Value<'v>>,
        #[starlark(require = named, default = false)] plain: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        report_method(eval, severity, message, path, code, plain)
    }
}

/// The `ctx` of an `on_start`, `on_resolve` or `on_finish` call.
#[derive(Debug, Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.LifecycleContext")]
pub struct LifecycleContext<'v> {
    config: Value<'v>,
    failing: Value<'v>,
    #[trace(static)]
    #[allocative(skip)]
    host: HostRef,
}

#[starlark_value(type = "generate.LifecycleContext")]
impl<'v> StarlarkValue<'v> for LifecycleContext<'v> {
    fn get_attr(&self, attr: &str, _heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "config" => Some(self.config),
            "failing" => Some(self.failing),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        vec!["config".to_owned(), "failing".to_owned()]
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("orion_lifecycle_context", lifecycle_context_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn lifecycle_context_methods(registry: &mut MethodsBuilder) {
    /// The apparent name `MODULE.bazel` gives module `module`, or `""` when
    /// it does not depend on it.
    fn apparent_name<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] module: &str,
    ) -> anyhow::Result<String> {
        let this = this
            .downcast_ref::<LifecycleContext>()
            .expect("generate.LifecycleContext methods are called on one");
        Ok(this.host.0.apparent_name(module))
    }

    /// Report `message` with `severity` ("info", "warning", "error" or
    /// "failing"), about the file at `path` (relative to the repository
    /// root) when given; `code` names the message's cause with a failure
    /// code, or a list of them for a message that joins several. `plain`
    /// writes an "info" message alone, as `print()`: no log prefix, no path.
    fn report<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] severity: &str,
        #[starlark(require = pos)] message: &str,
        #[starlark(require = named, default = NoneOr::None)] path: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] code: NoneOr<Value<'v>>,
        #[starlark(require = named, default = false)] plain: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        report_method(eval, severity, message, path, code, plain)
    }
}

/// The `ctx` of an `imports`, `resolve` or `find` call, and of the `skip`
/// and `fallback` callbacks the resolution chain calls with it.
#[derive(Debug, Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.RuleContext")]
pub struct RuleContext<'v> {
    rel: Value<'v>,
    config: Value<'v>,
    data: Value<'v>,
    label: Value<'v>,
    files: Value<'v>,
    language: Value<'v>,
    /// The name of the language the call is for.
    #[trace(static)]
    #[allocative(skip)]
    lang: String,
    #[trace(static)]
    #[allocative(skip)]
    finders: Arc<Vec<Finder>>,
    #[trace(static)]
    #[allocative(skip)]
    host: HostRef,
}

#[starlark_value(type = "generate.RuleContext")]
impl<'v> StarlarkValue<'v> for RuleContext<'v> {
    fn get_attr(&self, attr: &str, _heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "rel" => Some(self.rel),
            "config" => Some(self.config),
            "data" => Some(self.data),
            "label" => Some(self.label),
            "files" => Some(self.files),
            "language" => Some(self.language),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        ["rel", "config", "data", "label", "files", "language"]
            .map(str::to_owned)
            .to_vec()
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
            .expect("generate.RuleContext methods are called on one")
    }
}

#[starlark_module]
fn rule_context_methods(registry: &mut MethodsBuilder) {
    /// The apparent name `MODULE.bazel` gives module `module`, or `""` when
    /// it does not depend on it.
    fn apparent_name<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] module: &str,
    ) -> anyhow::Result<String> {
        Ok(RuleContext::of(this).host.0.apparent_name(module))
    }

    /// The label, absolute, that a `resolve` or `resolve_regexp` directive in
    /// effect gives import `imp` of language `lang` from this language's
    /// rules, or None. A directive naming this language as the resolving
    /// one matches; unless the language declares `gazelle_resolution`, so
    /// does one naming `orion`, and after those, one naming `lang` (the
    /// three-argument form).
    fn r#override<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] lang: &str,
        #[starlark(require = pos)] imp: &str,
    ) -> anyhow::Result<NoneOr<String>> {
        let this = RuleContext::of(this);
        let found = this
            .host
            .0
            .override_label(lang, imp, &this.lang)
            .map_err(anyhow::Error::msg)?;
        Ok(NoneOr::from_option(found))
    }

    /// The indexed rules that provide import `imp` of import language
    /// `lang`, as `generate.FindResult`s with absolute labels, in index
    /// order: those of every language but another language declaring
    /// `gazelle_resolution`, which keeps its rules to itself as a Gazelle
    /// language does, or with `provider`, those language `provider`
    /// indexed. A result whose `self_import` is True
    /// is the rule being resolved, or one embedding it.
    ///
    /// A deferred provider (`ctx.targets.provide` with a `generate.Import`)
    /// is replaced by the rules its import resolves to in the directory
    /// that declared it. With `multiple`, every provider counts, each label
    /// once. Without, for an import of one rule, the rules that provide it
    /// win; when there are none, the providers `ctx.targets.provide`
    /// declared, by label or deferred, rank nearest first (those in the
    /// rule's package or above it, deepest first), and the first that gives
    /// any rule gives the result. A deferred provider's import that nothing
    /// provides is reported with severity `unresolved` (`"ignore"`,
    /// `"info"`, `"warning"`, `"error"`, `"failing"` or `"critical"`, which
    /// fails the call) and the failure code `unresolved-import`; an import
    /// cycle through deferred providers fails the call with the code
    /// `import-cycle`, and a deferred provider's import of one rule that
    /// several rules provide with `ambiguous-import`.
    fn find<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] lang: &str,
        #[starlark(require = pos)] imp: &str,
        #[starlark(require = named, default = NoneOr::None)] provider: NoneOr<String>,
        #[starlark(require = named, default = true)] multiple: bool,
        #[starlark(require = named, default = "ignore")] unresolved: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Vec<FindResult>> {
        if !matches!(unresolved, "ignore" | "critical") {
            crate::report::Severity::parse(unresolved)?;
        }
        let this = RuleContext::of(this);
        let host = &this.host.0;
        let provider = provider.into_option();
        let answer = host
            .find(&FindQuery {
                lang,
                imp,
                provider: provider.as_deref(),
                from_lang: &this.lang,
                multiple,
                lacking: false,
            })
            .map_err(anyhow::Error::new)?;
        match unresolved {
            "ignore" => {}
            "critical" if !answer.unresolved.is_empty() => {
                return Err(anyhow::Error::new(crate::report::CodedFailure {
                    message: answer.unresolved.join("\n"),
                    codes: vec![UNRESOLVED_IMPORT.to_owned()],
                }));
            }
            _ => {
                for message in &answer.unresolved {
                    crate::report::report(
                        eval,
                        unresolved,
                        message,
                        None,
                        Some(eval.heap().alloc(UNRESOLVED_IMPORT)),
                        false,
                    )?;
                }
            }
        }
        Ok(answer.found.into_iter().map(found_result).collect())
    }

    /// The generated rules, of the languages `ctx.find` reads or of language
    /// `provider`, whose language declared they provide import `imp` of
    /// language `lang` through a file (`generate.Symbol(..., file = ...)`)
    /// that the rule, as merged, lacks in every attribute the generated rule
    /// lists it in, so that the index leaves the import out of the rule's. They are
    /// `generate.FindResult`s with absolute labels, in index order, each with
    /// `lacks`, the file, relative to the rule's package, and `lacks_in`,
    /// those attributes, each a struct of `attr`, its name, `kept_by`, why
    /// the merge left its value as it is (`"attr"` or `"rule"` for a
    /// `# keep`, `"value"` for a value it cannot merge, as
    /// `rule.ownership` says, or None when the kind does not merge the
    /// attribute), and `value`, the value as merged, a `generate.Expr`;
    /// `self_import` is set as `ctx.find` sets it. An import another symbol
    /// of the rule keeps is not lacking.
    fn find_lacking<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] lang: &str,
        #[starlark(require = pos)] imp: &str,
        #[starlark(require = named, default = NoneOr::None)] provider: NoneOr<String>,
    ) -> anyhow::Result<Vec<FindResult>> {
        let this = RuleContext::of(this);
        let host = &this.host.0;
        let provider = provider.into_option();
        let answer = host
            .find(&FindQuery {
                lang,
                imp,
                provider: provider.as_deref(),
                from_lang: &this.lang,
                multiple: true,
                lacking: true,
            })
            .map_err(anyhow::Error::new)?;
        Ok(answer.found.into_iter().map(found_result).collect())
    }

    /// What the `find` callbacks of the languages enabled in this directory
    /// report for import `imp` of language `lang`, in run order, each called
    /// as `find(ctx, <asking language>, generate.ImportSpec(lang, imp))` with its
    /// own configuration. The asking language is this one, or `provider`, as
    /// Gazelle's `FindRulesByImportWithConfig` asks the finders on behalf of
    /// the language whose rules it looks for. `self_import` is set as
    /// `ctx.find` sets it.
    fn finders<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] lang: &str,
        #[starlark(require = pos)] imp: &str,
        #[starlark(require = named, default = NoneOr::None)] provider: NoneOr<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Vec<FindResult>> {
        let this = RuleContext::of(this);
        let asking = provider.into_option().unwrap_or_else(|| this.lang.clone());
        let heap = eval.heap();
        let mut out = Vec::new();
        for finder in this.finders.iter() {
            let Some(callback) = finder.language.callback(Hook::Find) else {
                continue;
            };
            let ctx = heap.alloc_complex_no_freeze(RuleContext {
                rel: this.rel,
                config: alloc_struct(heap, &finder.config),
                data: frozen_data(heap, &finder.data, &finder.language.name),
                label: this.label,
                files: this.files,
                language: alloc_language(heap, &finder.language),
                lang: finder.language.name.clone(),
                finders: Arc::default(),
                host: this.host.clone(),
            });
            let spec = heap.alloc(ImportSpec {
                lang: lang_name(lang),
                imp: imp.to_owned(),
            });
            let result = eval
                .eval_function(
                    callback.on(heap),
                    &[ctx, heap.alloc(asking.as_str()), spec],
                    &[],
                )
                .map_err(|e| {
                    anyhow::anyhow!("language `{}`: find failed: {e}", finder.language.name)
                })?;
            if result.is_none() {
                continue;
            }
            let items = ListRef::from_value(result).ok_or_else(|| {
                anyhow::anyhow!(
                    "language `{}`: find returned `{}`; return a list of generate.FindResult",
                    finder.language.name,
                    result.get_type()
                )
            })?;
            for item in items.iter() {
                let found = item.downcast_ref::<FindResult>().ok_or_else(|| {
                    anyhow::anyhow!(
                        "language `{}`: find returned a `{}` in its list; return generate.FindResult values",
                        finder.language.name,
                        item.get_type()
                    )
                })?;
                let mut found = found.clone();
                found.self_import = this
                    .host
                    .0
                    .is_self(&found.label)
                    .map_err(anyhow::Error::msg)?
                    || found
                        .embeds
                        .iter()
                        .map(|e| this.host.0.is_self(e))
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(anyhow::Error::msg)?
                        .into_iter()
                        .any(|b| b);
                out.push(found);
            }
        }
        Ok(out)
    }

    /// Whether `label` names the rule being resolved.
    fn is_self<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] label: &str,
    ) -> anyhow::Result<bool> {
        RuleContext::of(this)
            .host
            .0
            .is_self(label)
            .map_err(anyhow::Error::msg)
    }

    /// `label` as written in the rule's package: relative to its repository
    /// and, within the package, just `:name`.
    fn relative<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] label: &str,
    ) -> anyhow::Result<String> {
        RuleContext::of(this)
            .host
            .0
            .relative(label)
            .map_err(anyhow::Error::msg)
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
    fn has_file<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] path: &str,
    ) -> anyhow::Result<bool> {
        RuleContext::of(this)
            .host
            .0
            .has_file(path)
            .map_err(anyhow::Error::msg)
    }

    /// The files of directory `rel`, relative to the repository root, as
    /// `generate_rules`'s `ctx.dir` lists them, `ignore_errors` included: a struct
    /// with `regular`, `subdirs`, `generated` and `build_file_name`, or None
    /// for a directory the walk leaves out, that does not exist or whose
    /// listing failed. gazelle_cc expands a `glob()` in `hdrs` over the
    /// package's subdirectories this way.
    fn dir<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] rel: &str,
        #[starlark(require = named, default = false)] ignore_errors: bool,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        let found = RuleContext::of(this)
            .host
            .0
            .dir(rel, ignore_errors)
            .map_err(anyhow::Error::msg)?;
        Ok(match found {
            Some(files) => alloc_files(heap, &files),
            None => Value::new_none(),
        })
    }

    /// The files Bazel's `glob(include, exclude = exclude)` expands to in
    /// the rule's package, by path from it, as `generate_rules`'s `ctx.glob`
    /// expands them: what a hand-written rule's `glob()` holds. None when a
    /// pattern is one Bazel rejects.
    fn glob<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] include: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] exclude: UnpackList<String>,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        crate::fs::glob(&RuleContext::of(this).host, include, exclude, heap)
    }

    /// Report `message` with `severity` ("info", "warning", "error" or
    /// "failing"), about the file at `path` (relative to the repository
    /// root) when given; `code` names the message's cause with a failure
    /// code, or a list of them for a message that joins several. `plain`
    /// writes an "info" message alone, as `print()`: no log prefix, no path.
    fn report<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] severity: &str,
        #[starlark(require = pos)] message: &str,
        #[starlark(require = named, default = NoneOr::None)] path: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] code: NoneOr<Value<'v>>,
        #[starlark(require = named, default = false)] plain: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        report_method(eval, severity, message, path, code, plain)
    }
}

/// The `generate.FindResult` of a rule the index found.
fn found_result(f: crate::host::Found) -> FindResult {
    FindResult {
        label: f.label,
        embeds: f.embeds,
        self_import: f.self_import,
        lacks: f.lacks,
        lacks_in: f.lacks_in,
    }
}

/// `ctx.language`: the language's name and the resolution steps it
/// supplies, each a function or None.
fn alloc_language<'v>(heap: Heap<'v>, language: &LanguageSpec) -> Value<'v> {
    let hook = |h: Hook| {
        language
            .callback(h)
            .map_or(Value::new_none(), |c| c.on(heap))
    };
    heap.alloc(AllocStruct([
        ("name", heap.alloc(language.name.as_str())),
        ("skip", hook(Hook::Skip)),
        ("fallback", hook(Hook::Fallback)),
    ]))
}

fn rule_context<'v>(heap: Heap<'v>, request: &RuleRequest, language: &LanguageSpec) -> Value<'v> {
    heap.alloc_complex_no_freeze(RuleContext {
        rel: heap.alloc(request.rel.as_str()),
        config: alloc_struct(heap, &request.config),
        data: frozen_data(heap, &request.data, &language.name),
        label: heap.alloc(request.label.as_str()),
        files: heap.alloc(request.files.iter().map(String::as_str).collect::<Vec<_>>()),
        language: alloc_language(heap, language),
        lang: language.name.clone(),
        finders: request.finders.clone(),
        host: request.host.clone(),
    })
}

/// The default `resolve` and the placeholder pass after a language's own,
/// from `@aspect//generate/resolve.axl`.
fn library_resolve() -> &'static (Callback, Callback) {
    static CALLBACKS: OnceLock<(Callback, Callback)> = OnceLock::new();
    CALLBACKS.get_or_init(|| {
        (
            crate::stdlib::callback("resolve.axl", "resolution", "resolve_rule"),
            crate::stdlib::callback("resolve.axl", "resolution", "resolve_value"),
        )
    })
}

impl<'v, 'a, 'e> Worker<'v, 'a, 'e> {
    fn error(&self, language: &LanguageSpec, hook: Hook, message: String) -> CallbackError {
        CallbackError {
            language: language.name.clone(),
            hook,
            message,
            messages: self.log.take(),
            codes: Vec::new(),
        }
    }

    /// The error of a callback that raised `e`, with the failure codes it
    /// carries.
    fn failed(&self, language: &LanguageSpec, hook: Hook, e: &starlark::Error) -> CallbackError {
        CallbackError {
            codes: crate::report::failure_codes(e),
            ..self.error(language, hook, e.to_string())
        }
    }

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
                writes: Vec::new(),
                messages: Vec::new(),
            });
        };
        let _timed = crate::timing::callback(Hook::Configure, &language.name);
        let heap = self.eval.heap();
        let data = {
            let _timed = crate::timing::data(&language.name);
            request.data.thaw(heap)
        };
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
            repos: request.repos.clone(),
            bzlmod: request.bzlmod,
            build_file_names: heap.alloc(
                request
                    .build_file_names
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
            ),
            index: heap.alloc(request.index.as_str()),
            repo_root: heap.alloc(request.repo_root.as_str()),
            lang: language.name.clone(),
            others: request.others.clone(),
            writes: RefCell::default(),
            host: request.host.clone(),
        });
        match self.eval.eval_function(callback.on(heap), &[ctx], &[]) {
            Err(e) => Err(self.failed(language, Hook::Configure, &e)),
            Ok(v) if !v.is_none() => Err(self.error(
                language,
                Hook::Configure,
                format!(
                    "configure returned `{}`; write ctx.data and return None",
                    v.get_type()
                ),
            )),
            Ok(_) => match {
                let _timed = crate::timing::data(&language.name);
                request.data.after_configure(data)
            } {
                Ok(data) => Ok(ConfigureOutput {
                    data,
                    writes: ctx
                        .downcast_ref::<ConfigureContext>()
                        .map(|c| c.writes.take())
                        .unwrap_or_default(),
                    messages: self.log.take(),
                }),
                Err(e) => Err(self.error(language, Hook::Configure, e.to_string())),
            },
        }
    }

    /// Call `language`'s `fix` callback. A language without one changes
    /// nothing.
    pub fn fix(
        &mut self,
        language: &LanguageSpec,
        request: &FixRequest,
    ) -> Result<FixOutput, CallbackError> {
        let Some(callback) = language.callback(Hook::Fix) else {
            return Ok(FixOutput::default());
        };
        let _timed = crate::timing::callback(Hook::Fix, &language.name);
        let heap = self.eval.heap();
        let edits = Arc::new(Mutex::new(Vec::new()));
        let ctx = heap.alloc_complex_no_freeze(FixContext {
            rel: heap.alloc(request.rel.as_str()),
            config: alloc_struct(heap, &request.config),
            data: frozen_data(heap, &request.data, &language.name),
            build_file: heap.alloc(BuildFile {
                view: request.build_file.clone(),
                edits: Some(edits.clone()),
            }),
            should_fix: request.should_fix,
            host: request.host.clone(),
        });
        match self.eval.eval_function(callback.on(heap), &[ctx], &[]) {
            Err(e) => Err(self.failed(language, Hook::Fix, &e)),
            Ok(v) if !v.is_none() => Err(self.error(
                language,
                Hook::Fix,
                format!(
                    "fix returned `{}`; edit ctx.build_file and return None",
                    v.get_type()
                ),
            )),
            Ok(_) => Ok(FixOutput {
                edits: std::mem::take(&mut *edits.lock().unwrap()),
                messages: self.log.take(),
            }),
        }
    }

    /// Call `language`'s `hook`, one of `on_start`, `on_resolve` and
    /// `on_finish`. A language without it does nothing.
    pub fn lifecycle(
        &mut self,
        language: &LanguageSpec,
        hook: Hook,
        request: &LifecycleRequest,
    ) -> Result<LifecycleOutput, CallbackError> {
        assert!(matches!(
            hook,
            Hook::OnStart | Hook::OnResolve | Hook::OnFinish
        ));
        let Some(callback) = language.callback(hook) else {
            return Ok(LifecycleOutput::default());
        };
        let _timed = crate::timing::callback(hook, &language.name);
        let heap = self.eval.heap();
        let ctx = heap.alloc_complex_no_freeze(LifecycleContext {
            config: alloc_struct(heap, &request.config),
            failing: heap.alloc(AllocList(request.failing.iter().map(String::as_str))),
            host: request.host.clone(),
        });
        match self.eval.eval_function(callback.on(heap), &[ctx], &[]) {
            Err(e) => Err(self.failed(language, hook, &e)),
            Ok(v) if !v.is_none() => Err(self.error(
                language,
                hook,
                format!("{hook} returned `{}`; return None", v.get_type()),
            )),
            Ok(_) => Ok(LifecycleOutput {
                messages: self.log.take(),
            }),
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
        let _timed = crate::timing::callback(Hook::Imports, &language.name);
        let heap = self.eval.heap();
        let ctx = rule_context(heap, request, language);
        let rule = heap.alloc(Rule::read_only(request.rule.clone()));
        match self
            .eval
            .eval_function(callback.on(heap), &[ctx, rule], &[])
        {
            Err(e) => Err(self.failed(language, Hook::Imports, &e)),
            Ok(v) if v.is_none() => Ok(ImportsOutput {
                indexed: None,
                messages: self.log.take(),
            }),
            Ok(v) => match v.downcast_ref::<Indexed>() {
                Some(indexed) => Ok(ImportsOutput {
                    indexed: Some(indexed.clone()),
                    messages: self.log.take(),
                }),
                None => Err(self.error(
                    language,
                    Hook::Imports,
                    format!(
                        "imports returned `{}`; return a generate.Indexed or None",
                        v.get_type()
                    ),
                )),
            },
        }
    }

    /// Call `language`'s `resolve` callback, or the library's
    /// `resolution.resolve_rule` for a language without one; then replace the
    /// placeholders left in what it set with `resolution.resolve_value`.
    pub fn resolve(
        &mut self,
        language: &LanguageSpec,
        request: &RuleRequest,
    ) -> Result<ResolveOutput, CallbackError> {
        let (resolve_rule, resolve_value) = library_resolve();
        let callback = language.callback(Hook::Resolve).unwrap_or(resolve_rule);
        let _timed = crate::timing::callback(Hook::Resolve, &language.name);
        let heap = self.eval.heap();
        let ctx = rule_context(heap, request, language);
        let edits = Arc::new(Mutex::new(Vec::new()));
        let rule = heap.alloc(Rule {
            view: request.rule.clone(),
            edit: RuleEdit::Resolve(edits.clone()),
        });
        match self
            .eval
            .eval_function(callback.on(heap), &[ctx, rule], &[])
        {
            Err(e) => return Err(self.failed(language, Hook::Resolve, &e)),
            Ok(v) if !v.is_none() => {
                return Err(self.error(
                    language,
                    Hook::Resolve,
                    format!(
                        "resolve returned `{}`; set attributes with rule.set_attr and return None",
                        v.get_type()
                    ),
                ));
            }
            Ok(_) => {}
        }
        let mut attrs = std::mem::take(&mut *edits.lock().unwrap());
        for (key, value) in &mut attrs {
            if !value.has_import() {
                continue;
            }
            let resolved = self
                .eval
                .eval_function(
                    resolve_value.on(heap),
                    &[ctx, alloc_value(heap, value)],
                    &[],
                )
                .map_err(|e| e.to_string())
                .and_then(|v| attr_value(v).map_err(|e| format!("attribute `{key}`: {e}")));
            match resolved {
                Ok(v) => *value = v,
                Err(e) => return Err(self.error(language, Hook::Resolve, e)),
            }
        }
        Ok(ResolveOutput {
            attrs,
            messages: self.log.take(),
        })
    }
}
