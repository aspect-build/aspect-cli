//! Calling a language's `generate_rules` callback, from any thread.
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
//!   of calls (a few directories), not a whole run.
//! - `print()` and `ctx.report` are captured per call, in order, and returned
//!   with the result (see [`crate::report`]), so output never interleaves
//!   between threads and the core can order it.
//! - A `fail()`, or any other error, becomes a [`CallbackError`] carrying the
//!   Starlark traceback and what the call said; the worker stays usable.
//!
//! Workers exist because an [`Evaluator`] is costly to create: it allocates a
//! 1 MB scratch stack, and that allocation serialises threads, so with an
//! evaluator per call sixteen threads run a trivial callback no faster than
//! one. See `docs/orion/spikes/parallel-axl.md`.
//!
//! The `generate_rules` ctx carries `ctx.rel`, `ctx.repo_name` (the repository's
//! name, or `""`), `ctx.main_repo_names` (the names a label may give the
//! main repository after a single `@`), `ctx.dir_name` (the directory's base
//! name, the root directory's own name at the root), `ctx.config` (the language's typed
//! directive values), `ctx.data` (what its `configure` callbacks derived,
//! the directory's frozen layer, see [`crate::data`]), `ctx.files` (`regular`,
//! `subdirs` and `generated` file names, and `build_file_name`),
//! `ctx.build_file` (a `generate.BuildFile`, or None when the directory has no
//! BUILD file), `ctx.sources.<group>` (a list of
//! sources, each with `.path` and `.extracted`, a struct of the language's
//! extraction results by key, each None where the extraction did not run;
//! `.extracted` is computed when first read, through the host
//! ([`crate::host::Host::extract_source`]), so a source nobody reads is
//! never parsed),
//! `ctx.other_gen` and `ctx.other_empty` (the rules languages earlier in the
//! run generated and marked empty in this directory, as `generate.Rule`s with
//! their private data), `ctx.targets` (`add`, which may ask for an existing
//! rule's kind to change, `empty`, `remove`, and `provide`, which may name a
//! deferred provider), and the methods
//! `ctx.apparent_name`, `ctx.match`, `ctx.map_kind`, `ctx.alias_kind`,
//! `ctx.dir`, `ctx.extract`, `ctx.has_file`, `ctx.glob`, `ctx.list_dir` and
//! `ctx.read_build_file` (see [`crate::host`]),
//! `ctx.index_dirs(rels)` (directories whose rules resolution needs indexed,
//! visited when indexing is lazy), `ctx.report`, and
//! `ctx.contribute(ancestor_rel, key, value)` and `ctx.contributions(key)`,
//! which pass values from a directory up to the directories above it, and
//! `ctx.generates_rules(rel)`, whether a language generated a rule in a
//! directory below. The other callbacks are
//! in [`crate::hooks`].

use std::sync::{Arc, Mutex, OnceLock};

use allocative::Allocative;
use derive_more::Display;
use starlark::environment::{Methods, MethodsBuilder, MethodsStatic, Module};
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::dict::{DictRef, UnpackDictEntries};
use starlark::values::list::{ListRef, UnpackList};
use starlark::values::none::NoneOr;
use starlark::values::structs::AllocStruct;
use starlark::values::tuple::TupleRef;
use starlark::values::{
    Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Trace, UnpackValue, Value, ValueLike,
    starlark_value,
};

use crate::data::Data;
use crate::host::HostRef;
use crate::language::{Hook, LanguageSpec};
use crate::report::{Log, Message};
use crate::values::{Import, Symbol};
use crate::view::{
    BuildFile, BuildFileView, ExprValue, Rule, RuleView, alloc_extracted, alloc_value,
};

/// A source file's extraction results, by the language's extract keys, in
/// declaration order: `None` where the filter or prefilter left the file out
/// or the extraction failed.
pub type Extracted = Vec<(String, Option<Arc<orion_extract::Value>>)>;

/// The directories of a subtree of the walk in which a language generated a
/// rule, `ctx.generates_rules`, as generation passes them up. Each directory
/// generation runs in has a node, holding the nodes of the nearest
/// directories below it that generation ran in, sorted by path, less those
/// with no rule generated in their subtree. A node shares its children's
/// nodes, so building one costs its children's count, not the directories
/// below it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GeneratedDirs {
    rel: String,
    generated: bool,
    children: Vec<Arc<GeneratedDirs>>,
}

impl GeneratedDirs {
    /// The directories below directory `rel` in which a language generated
    /// a rule: those of `children`, the nodes of the nearest directories
    /// below it that generation ran in.
    pub fn below<'a>(
        rel: &str,
        children: impl IntoIterator<Item = &'a Arc<GeneratedDirs>>,
    ) -> Arc<GeneratedDirs> {
        let mut children: Vec<_> = children
            .into_iter()
            .filter(|c| c.generated || !c.children.is_empty())
            .cloned()
            .collect();
        children.sort_by(|a, b| a.rel.cmp(&b.rel));
        Arc::new(GeneratedDirs {
            rel: rel.to_owned(),
            generated: false,
            children,
        })
    }

    /// These directories, with the node's own directory when `generated`.
    pub fn with_own(self: &Arc<Self>, generated: bool) -> Arc<GeneratedDirs> {
        if !generated || self.generated {
            return self.clone();
        }
        Arc::new(GeneratedDirs {
            rel: self.rel.clone(),
            generated: true,
            children: self.children.clone(),
        })
    }

    /// Whether directory `rel`, the node's own or one below it, is one of
    /// them: down from the node, each step to the child whose directory is
    /// `rel` or above it, found by looking up each such directory of `rel`.
    pub fn contains(&self, rel: &str) -> bool {
        let mut node = self;
        'down: loop {
            if node.rel == rel {
                return node.generated;
            }
            let ends = rel.match_indices('/').map(|(i, _)| i);
            for end in ends.chain(std::iter::once(rel.len())) {
                if end <= node.rel.len() {
                    continue;
                }
                let dir = &rel[..end];
                if let Ok(k) = node.children.binary_search_by(|c| c.rel.as_str().cmp(dir)) {
                    node = &node.children[k];
                    continue 'down;
                }
            }
            return false;
        }
    }
}

/// The input of one `generate_rules` call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GenerateRequest {
    /// The directory, relative to the repository root; empty for the root.
    pub rel: String,
    /// The repository's name, `ctx.repo_name`: the `module` name of
    /// `MODULE.bazel` or the `workspace` name of `WORKSPACE`, or empty.
    pub repo_name: String,
    /// The names a label may give the main repository after a single `@`,
    /// `ctx.main_repo_names`: the root module's apparent name and the
    /// `workspace` name of `WORKSPACE.bzlmod` when it exists, else of the
    /// WORKSPACE file, unless a repository of the `MODULE.bazel` files takes
    /// it.
    pub main_repo_names: Arc<Vec<String>>,
    /// The directory's base name, `ctx.dir_name`: the last element of `rel`,
    /// or the name of the repository root directory at the root.
    pub dir_name: String,
    /// The language's typed directive values, `ctx.config`.
    pub config: Vec<(String, AttrValue)>,
    /// What the language's `configure` callbacks derived, `ctx.data`.
    pub data: Data,
    /// The directory's files, `ctx.files`.
    pub files: Files,
    /// The directory's BUILD file, `ctx.build_file`.
    pub build_file: Option<Arc<BuildFileView>>,
    /// Source paths by group, for groups the language declares, relative
    /// to the directory. A declared group missing here is an empty list in
    /// `ctx.sources`. A source's extraction results come from the host when
    /// first read.
    pub sources: Vec<(String, Vec<String>)>,
    /// Rules languages earlier in the run generated in this directory.
    pub other_gen: Vec<Arc<RuleView>>,
    /// Rules languages earlier in the run marked empty in this directory.
    pub other_empty: Vec<Arc<RuleView>>,
    /// What directories below contributed to this one, `ctx.contributions`,
    /// ordered by contributing directory, then by call.
    pub contributions: Arc<Vec<Contribution>>,
    /// The directories below this one, relative to the repository root, in
    /// which a language generated a rule, `ctx.generates_rules`.
    pub generated_dirs: Arc<GeneratedDirs>,
    /// What the ctx methods ask the core.
    pub host: HostRef,
}

/// A value a directory below contributed with `ctx.contribute`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contribution {
    /// The contributing directory.
    pub rel: String,
    pub key: String,
    pub value: AttrValue,
}

/// The file names of a directory, `ctx.files`, each relative to it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Files {
    /// Regular files, including those of subdirectories that belong to the
    /// directory's package.
    pub regular: Vec<String>,
    /// Subdirectories.
    pub subdirs: Vec<String>,
    /// Files rules of the existing BUILD file generate (`out`, `outs`).
    pub generated: Vec<String>,
    /// The name of the directory's BUILD file as the walk found it, by the
    /// names the `build_file_name` directive in effect there allows, or
    /// `None` when it has none.
    pub build_file_name: Option<String>,
}

/// A value of a generated rule's attribute. `Import` and `Glob` are boxed,
/// keeping the type at 32 bytes: a run holds every generated rule's values
/// and private data, and few of the values are either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttrValue {
    None,
    Bool(bool),
    Int(i64),
    String(String),
    List(Vec<AttrValue>),
    Dict(Vec<(String, AttrValue)>),
    Import(Box<Import>),
    /// An expression read from a BUILD file, kept verbatim.
    Expr(ExprValue),
    /// `select({key: value, ...})`, from `generate.Select`.
    Select(Vec<(String, AttrValue)>),
    /// Lists and selects joined with `+`.
    Concat(Vec<AttrValue>),
    /// From `generate.Glob`, which is only ever a whole attribute value.
    Glob(Box<GlobAttr>),
}

const _: () = assert!(std::mem::size_of::<AttrValue>() == 32);

/// `glob(patterns, exclude = exclude, allow_empty = allow_empty)`: an
/// [`AttrValue::Glob`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobAttr {
    pub patterns: Vec<String>,
    pub exclude: Vec<String>,
    pub allow_empty: bool,
}

impl AttrValue {
    /// Whether the value holds a `generate.Import` placeholder.
    pub fn has_import(&self) -> bool {
        match self {
            AttrValue::Import(_) => true,
            AttrValue::List(items) => items.iter().any(AttrValue::has_import),
            AttrValue::Dict(entries) | AttrValue::Select(entries) => {
                entries.iter().any(|(_, v)| v.has_import())
            }
            AttrValue::Concat(parts) => parts.iter().any(AttrValue::has_import),
            _ => false,
        }
    }

    /// Whether the value holds a `generate.Glob` other than as itself: in a
    /// list, dict, select or concatenation.
    pub fn has_nested_glob(&self) -> bool {
        fn any_glob(v: &AttrValue) -> bool {
            match v {
                AttrValue::Glob(_) => true,
                other => other.has_nested_glob(),
            }
        }
        match self {
            AttrValue::List(items) | AttrValue::Concat(items) => items.iter().any(any_glob),
            AttrValue::Dict(entries) | AttrValue::Select(entries) => {
                entries.iter().any(|(_, v)| any_glob(v))
            }
            _ => false,
        }
    }
}

/// A rule a `generate_rules` call emitted with `ctx.targets.add`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub kind: String,
    /// The rule's name; empty for a rule without one, such as `package`.
    pub name: String,
    /// Attributes in the order the callback wrote them.
    pub attrs: Vec<(String, AttrValue)>,
    pub provides: Vec<Symbol>,
    /// The statement index to insert the rule at when it matches no existing
    /// rule, instead of the end of the file.
    pub insert_at: Option<usize>,
    /// Whether an existing rule of the same name and another kind takes this
    /// rule's kind (see `orion_core::kind_change`).
    pub change_kind: bool,
    /// Attributes this rule's kind lacks, whose values an existing rule of
    /// the same name loses before the merge (see `orion_core::kind_change`).
    pub lacks: Vec<String>,
    /// The `map_kind` key the core renames the rule by in place of its
    /// kind, such as `ts_project:{dirname}_tests`; `None` for its kind.
    pub map_kind_key: Option<String>,
    /// Private data, never written to the BUILD file: what the language's
    /// own `resolve` and later languages' `generate_rules` read with
    /// `rule.private(key)`.
    pub private: Vec<(String, AttrValue)>,
}

/// What `ctx.targets.provide` indexes as providing its symbols.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Provider {
    /// A file or target of the directory, by name, or a target of any
    /// package, by absolute label (`//pkg:name` or `@repo//pkg:name`).
    Label(String),
    /// A deferred provider: whatever the import resolves to in the
    /// directory.
    Import(Import),
}

/// A rule a `generate_rules` call marked for deletion with `ctx.targets.empty`
/// or `ctx.targets.remove`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Empty {
    pub kind: String,
    pub name: String,
    /// The `map_kind` key the core renames the rule by in place of its
    /// kind; `None` for its kind.
    pub map_kind_key: Option<String>,
    /// Whether an existing rule of the same name and another kind takes this
    /// rule's kind first, so the merge can empty it (see
    /// `orion_core::kind_change`).
    pub change_kind: bool,
    /// Whether the merge knows the mark's kind from the run's declarations
    /// only, as for `ctx.targets.remove`: aspect-gazelle's merge, whose kind
    /// table held only the kinds its languages declared, gave a `map_kind`
    /// target the info of the kind last mapped to it, and a kind none
    /// declares none, a Gazelle generic kind (`alias`, `filegroup`)
    /// included, though the core knows both without a declaration.
    pub declared_only: bool,
}

/// What one `generate_rules` call emitted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GenerateOutput {
    pub targets: Vec<Target>,
    /// What `ctx.targets.provide` indexed: each provider and what it
    /// provides, in call order.
    pub provided: Vec<(Provider, Vec<Symbol>)>,
    /// Each rule `ctx.targets.empty` marked for deletion.
    pub empty: Vec<Empty>,
    /// The directories `ctx.index_dirs` asked to index, relative to the
    /// repository root, in call order.
    pub index_dirs: Vec<String>,
    /// What the callback printed and reported, in order.
    pub messages: Vec<Message>,
    /// `(ancestor_rel, key, value)` of each `ctx.contribute`, in call order.
    pub contributed: Vec<(String, String, AttrValue)>,
}

/// A callback failed: it raised an error, or emitted something invalid.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("language `{language}`: {hook} failed: {message}")]
pub struct CallbackError {
    pub language: String,
    pub hook: Hook,
    /// The error, with the Starlark traceback when there is one.
    pub message: String,
    /// What the callback printed and reported before it failed, in order.
    pub messages: Vec<Message>,
    /// The failure codes, unqualified, of what failed it: its `fail()`'s
    /// `code`, or a [`crate::report::CodedFailure`] a method raised for it,
    /// such as `ctx.find`'s `import-cycle`; none for any other error.
    pub codes: Vec<String>,
}

/// Runs callbacks on the current thread; see the module docs for the calling
/// convention. Made by [`with_worker`].
pub struct Worker<'v, 'a, 'e> {
    pub(crate) eval: Evaluator<'v, 'a, 'e>,
    pub(crate) log: &'a Log,
}

/// Run `f` with a worker on the current thread. Everything its calls
/// allocated is freed when `f` returns, and not before.
pub fn with_worker<R>(f: impl for<'v, 'a, 'e> FnOnce(&mut Worker<'v, 'a, 'e>) -> R) -> R {
    let log = Log::default();
    Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.set_print_handler(&log);
        eval.extra = Some(&log);
        f(&mut Worker { eval, log: &log })
    })
}

/// Call `language`'s `generate_rules` callback for `request` on a worker of its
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

    /// Call `language`'s `generate_rules` callback for `request`. A language
    /// without one generates nothing.
    pub fn generate(
        &mut self,
        language: &LanguageSpec,
        request: &GenerateRequest,
    ) -> Result<GenerateOutput, CallbackError> {
        let fail = |message: String, messages: Vec<Message>| CallbackError {
            language: language.name.clone(),
            hook: Hook::GenerateRules,
            message,
            messages,
            codes: Vec::new(),
        };
        let Some(callback) = language.callback(Hook::GenerateRules) else {
            return Ok(GenerateOutput::default());
        };
        let _timed = crate::timing::callback(Hook::GenerateRules, &language.name);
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
            qualified_kinds: language.qualified_kind_names(),
            build_file: request.build_file.clone(),
            emitted: emitted.clone(),
        });
        let rules = |views: &[Arc<RuleView>]| {
            heap.alloc(
                views
                    .iter()
                    .map(|v| Rule::read_only(v.clone()))
                    .collect::<Vec<_>>(),
            )
        };
        let ctx = heap.alloc_complex_no_freeze(GenerateRulesContext {
            rel: heap.alloc(request.rel.as_str()),
            repo_name: heap.alloc(request.repo_name.as_str()),
            main_repo_names: heap.alloc(
                request
                    .main_repo_names
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
            ),
            dir_name: heap.alloc(request.dir_name.as_str()),
            config: alloc_struct(heap, &request.config),
            data: frozen_data(heap, &request.data, &language.name),
            files: alloc_files(heap, &request.files),
            build_file: alloc_build_file(heap, &request.build_file),
            sources: alloc_sources(heap, language, request),
            other_gen: rules(&request.other_gen),
            other_empty: rules(&request.other_empty),
            targets,
            emitted: emitted.clone(),
            host: request.host.clone(),
            contributions: request.contributions.clone(),
            generated_dirs: request.generated_dirs.clone(),
            view: request.build_file.clone(),
        });
        let result = self.eval.eval_function(callback.on(heap), &[ctx], &[]);
        let messages = self.log.take();
        match result {
            Err(e) => {
                return Err(CallbackError {
                    codes: crate::report::failure_codes(&e),
                    ..fail(e.to_string(), messages)
                });
            }
            Ok(v) if !v.is_none() => {
                return Err(fail(
                    format!(
                        "generate_rules returned `{}`; emit rules with ctx.targets.add and return None",
                        v.get_type()
                    ),
                    messages,
                ));
            }
            Ok(_) => {}
        }
        let Emitted {
            targets,
            empty,
            provided,
            index_dirs,
            contributed,
        } = std::mem::take(&mut *emitted.lock().unwrap());
        Ok(GenerateOutput {
            targets,
            provided,
            empty,
            index_dirs,
            contributed,
            messages,
        })
    }
}

/// `entries` as a struct, for `ctx.config`.
pub(crate) fn alloc_struct<'v>(heap: Heap<'v>, entries: &[(String, AttrValue)]) -> Value<'v> {
    heap.alloc(AllocStruct(
        entries
            .iter()
            .map(|(k, v)| (k.as_str(), alloc_value(heap, v))),
    ))
}

/// `data` as the `ctx.data` of every callback but `configure`, the frozen
/// layer itself ([`Data::frozen`]), timed when timings are on.
pub(crate) fn frozen_data<'v>(heap: Heap<'v>, data: &Data, language: &str) -> Value<'v> {
    let _timed = crate::timing::data(language);
    data.frozen(heap)
}

/// `build_file` as `ctx.build_file`: a `generate.BuildFile`, or None.
pub(crate) fn alloc_build_file<'v>(
    heap: Heap<'v>,
    build_file: &Option<Arc<BuildFileView>>,
) -> Value<'v> {
    match build_file {
        Some(view) => heap.alloc(BuildFile {
            view: view.clone(),
            edits: None,
        }),
        None => Value::new_none(),
    }
}

pub(crate) fn alloc_files<'v>(heap: Heap<'v>, files: &Files) -> Value<'v> {
    let list = |names: &[String]| heap.alloc(names.iter().map(String::as_str).collect::<Vec<_>>());
    heap.alloc(AllocStruct([
        ("regular", list(&files.regular)),
        ("subdirs", list(&files.subdirs)),
        ("generated", list(&files.generated)),
        (
            "build_file_name",
            match &files.build_file_name {
                Some(n) => heap.alloc(n.as_str()),
                None => Value::new_none(),
            },
        ),
    ]))
}

/// The entries of `ctx.data` after a call, converted to plain values.
pub(crate) fn dict_entries(value: Value) -> anyhow::Result<Vec<(String, AttrValue)>> {
    let dict =
        DictRef::from_value(value).ok_or_else(|| anyhow::anyhow!("ctx.data must stay a dict"))?;
    dict.iter()
        .map(|(k, v)| {
            let key = k.unpack_str().ok_or_else(|| {
                anyhow::anyhow!("ctx.data keys must be strings, got `{}`", k.get_type())
            })?;
            let value = attr_value(v).map_err(|e| anyhow::anyhow!("ctx.data[{key:?}]: {e}"))?;
            Ok((key.to_owned(), value))
        })
        .collect()
}

fn alloc_sources<'v>(
    heap: Heap<'v>,
    language: &LanguageSpec,
    request: &GenerateRequest,
) -> Value<'v> {
    let keys: Arc<Vec<String>> =
        Arc::new(language.extract.iter().map(|(k, _)| k.clone()).collect());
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
                .map(|path| Source {
                    path: path.clone(),
                    keys: keys.clone(),
                    host: request.host.clone(),
                    extracted: OnceLock::new(),
                })
                .collect::<Vec<_>>(),
        );
        (group.as_str(), list)
    });
    heap.alloc(AllocStruct(groups))
}

/// The `ctx` of a `generate_rules` call.
#[derive(Debug, Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.GenerateRulesContext")]
pub struct GenerateRulesContext<'v> {
    rel: Value<'v>,
    repo_name: Value<'v>,
    main_repo_names: Value<'v>,
    dir_name: Value<'v>,
    config: Value<'v>,
    data: Value<'v>,
    files: Value<'v>,
    build_file: Value<'v>,
    sources: Value<'v>,
    other_gen: Value<'v>,
    other_empty: Value<'v>,
    targets: Value<'v>,
    /// Shared with `ctx.targets`; `ctx.index_dirs` and `ctx.contribute` add
    /// to it.
    #[trace(static)]
    #[allocative(skip)]
    emitted: Arc<Mutex<Emitted>>,
    #[trace(static)]
    #[allocative(skip)]
    host: HostRef,
    /// What directories below contributed.
    #[trace(static)]
    #[allocative(skip)]
    contributions: Arc<Vec<Contribution>>,
    /// The directories below in which a language generated a rule.
    #[trace(static)]
    #[allocative(skip)]
    generated_dirs: Arc<GeneratedDirs>,
    /// The BUILD file `ctx.match` returns rules of.
    #[trace(static)]
    #[allocative(skip)]
    view: Option<Arc<BuildFileView>>,
}

#[starlark_value(type = "generate.GenerateRulesContext")]
impl<'v> StarlarkValue<'v> for GenerateRulesContext<'v> {
    fn get_attr(&self, attr: &str, _heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "rel" => Some(self.rel),
            "repo_name" => Some(self.repo_name),
            "main_repo_names" => Some(self.main_repo_names),
            "dir_name" => Some(self.dir_name),
            "config" => Some(self.config),
            "data" => Some(self.data),
            "files" => Some(self.files),
            "build_file" => Some(self.build_file),
            "sources" => Some(self.sources),
            "other_gen" => Some(self.other_gen),
            "other_empty" => Some(self.other_empty),
            "targets" => Some(self.targets),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        [
            "rel",
            "repo_name",
            "main_repo_names",
            "dir_name",
            "config",
            "data",
            "files",
            "build_file",
            "sources",
            "other_gen",
            "other_empty",
            "targets",
        ]
        .map(str::to_owned)
        .to_vec()
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new(
            "orion_generate_rules_context",
            generate_rules_context_methods,
        );
        Some(RES.methods())
    }
}

#[starlark_module]
fn generate_rules_context_methods(registry: &mut MethodsBuilder) {
    /// The apparent name `MODULE.bazel` gives module `module`, or `""` when
    /// it does not depend on it.
    fn apparent_name<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] module: &str,
    ) -> anyhow::Result<String> {
        Ok(GenerateRulesContext::of(this).host.0.apparent_name(module))
    }

    /// The result of the language's extraction `key` on the file `path`,
    /// relative to the repository root, or None when it does not exist.
    fn extract<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] key: &str,
        #[starlark(require = pos)] path: &str,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        crate::host::ctx_extract(&GenerateRulesContext::of(this).host, key, path, heap)
    }

    /// Whether the walk found the regular file `path`, relative to the
    /// repository root.
    fn has_file<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] path: &str,
    ) -> anyhow::Result<bool> {
        GenerateRulesContext::of(this)
            .host
            .0
            .has_file(path)
            .map_err(anyhow::Error::msg)
    }

    /// The kind an `alias_kind` directive in effect in the directory
    /// declares `kind` a wrapper of, or None.
    fn alias_kind<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] kind: &str,
    ) -> anyhow::Result<NoneOr<String>> {
        let found = GenerateRulesContext::of(this)
            .host
            .0
            .alias_kind(kind)
            .map_err(anyhow::Error::msg)?;
        Ok(NoneOr::from_option(found))
    }

    /// The files of directory `rel`, relative to the repository root, as
    /// the walk lists them, listing the directories on the way when it has
    /// not: a struct with `regular`, `subdirs`, `generated` and
    /// `build_file_name`, as `ctx.files` has, or None for a directory the
    /// walk leaves out or that does not exist. `build_file_name` honours
    /// the `build_file_name` directives in effect in `rel`, not here, so
    /// `ctx.read_build_file` of it reads the file the walk found there.
    /// Listing it or a directory above it hitting an error, such as a BUILD
    /// file that does not parse, makes it None too, as Gazelle's
    /// `GetDirInfo` fails, unless `ignore_errors`: a port of a plugin that
    /// walks the file system itself lists it anyway.
    fn dir<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] rel: &str,
        #[starlark(require = named, default = false)] ignore_errors: bool,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        let found = GenerateRulesContext::of(this)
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
    /// this directory's package, by path from it, sorted: below the
    /// directory, as the file system has them, not entering a subpackage (a
    /// directory holding a `BUILD` or `BUILD.bazel` file) or a directory
    /// `.bazelignore` leaves out. None when a pattern is one Bazel rejects.
    fn glob<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] include: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] exclude: UnpackList<String>,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        crate::fs::glob(&GenerateRulesContext::of(this).host, include, exclude, heap)
    }

    /// The directory at `rel`, relative to the repository root, as the file
    /// system has it, without the walk's exclusions (unlike `ctx.dir`): a
    /// struct with `files` (entries that are not directories, symbolic links
    /// included) and `dirs`, each sorted; None when there is no such
    /// directory.
    fn list_dir<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] rel: &str,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        crate::fs::list_dir(&GenerateRulesContext::of(this).host, rel, heap)
    }

    /// The kind a `map_kind` directive in effect in the directory maps
    /// `kind` to, or None when none maps it, so a kind mapped to itself is
    /// told from one not mapped. `kind` may be a qualified key, such as
    /// `ts_project:{dirname}_tests`, as a language passes it to
    /// `ctx.targets.add` as `map_kind_key`.
    fn map_kind<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] kind: &str,
    ) -> anyhow::Result<NoneOr<String>> {
        let mapped = GenerateRulesContext::of(this)
            .host
            .0
            .map_kind(kind)
            .map_err(anyhow::Error::msg)?;
        Ok(NoneOr::from_option(mapped))
    }

    /// The BUILD file at `path`, relative to the repository root, as a
    /// `generate.BuildFile`, or None when there is no such file or it does not
    /// parse.
    fn read_build_file<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] path: &str,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        crate::fs::read_build_file(&GenerateRulesContext::of(this).host, path, heap)
    }

    /// Contribute `value` under `key` to the directory `ancestor_rel`, which
    /// must be above this one (`""` for the root). Its `generate_rules` sees it in
    /// `ctx.contributions(key)`, since a directory generates after every
    /// directory below it. Values are those of attributes.
    fn contribute<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] ancestor_rel: &str,
        #[starlark(require = pos)] key: &str,
        #[starlark(require = pos)] value: Value<'v>,
    ) -> anyhow::Result<starlark::values::none::NoneType> {
        let this = GenerateRulesContext::of(this);
        let rel = this.rel.unpack_str().unwrap_or_default();
        let above = if ancestor_rel.is_empty() {
            !rel.is_empty()
        } else {
            rel.strip_prefix(ancestor_rel)
                .is_some_and(|r| r.starts_with('/'))
        };
        if !above {
            anyhow::bail!("ctx.contribute: {ancestor_rel:?} is not a directory above {rel:?}");
        }
        let value = attr_value(value).map_err(|e| anyhow::anyhow!("ctx.contribute: {e}"))?;
        this.emitted.lock().unwrap().contributed.push((
            ancestor_rel.to_owned(),
            key.to_owned(),
            value,
        ));
        Ok(starlark::values::none::NoneType)
    }

    /// Whether a language generated a rule in directory `rel`, relative to
    /// the repository root, which must be below this one. A directory
    /// generates after every directory below it, so this is known for each
    /// of them. Such a directory is a package once the run writes, as is one
    /// with a BUILD file (`ctx.dir(rel).build_file_name`), since the run
    /// writes a BUILD file wherever it generates a rule.
    fn generates_rules<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] rel: &str,
    ) -> anyhow::Result<bool> {
        let this = GenerateRulesContext::of(this);
        let here = this.rel.unpack_str().unwrap_or_default();
        let below = if here.is_empty() {
            !rel.is_empty()
        } else {
            rel.strip_prefix(here).is_some_and(|r| r.starts_with('/'))
        };
        if !below {
            anyhow::bail!("ctx.generates_rules: {rel:?} is not a directory below {here:?}");
        }
        Ok(this.generated_dirs.contains(rel))
    }

    /// What directories below this one contributed under `key`: a list of
    /// structs with `rel` (the contributing directory) and `value`, ordered
    /// by `rel`, then by when each was contributed.
    fn contributions<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] key: &str,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        let this = GenerateRulesContext::of(this);
        Ok(heap.alloc(
            this.contributions
                .iter()
                .filter(|c| c.key == key)
                .map(|c| {
                    heap.alloc(AllocStruct([
                        ("rel", heap.alloc(c.rel.as_str())),
                        ("value", alloc_value(heap, &c.value)),
                    ]))
                })
                .collect::<Vec<_>>(),
        ))
    }

    /// The rule of `ctx.build_file` that a generated rule of `kind` named
    /// `name` with `attrs` would merge into, as the merge matches rules: by
    /// name and kind, then by the kind's `match_attrs`, then, for a
    /// `match_any` kind, the one rule of the kind. None when there is no such
    /// rule or the match is ambiguous.
    fn r#match<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] kind: &str,
        #[starlark(require = pos)] name: &str,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        attrs: UnpackDictEntries<String, Value<'v>>,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        let this = GenerateRulesContext::of(this);
        let attrs: Vec<(String, AttrValue)> = attrs
            .entries
            .into_iter()
            .map(|(k, v)| Ok((k, attr_value(v)?)))
            .collect::<anyhow::Result<_>>()?;
        let found = this
            .host
            .0
            .match_rule(kind, name, &attrs)
            .map_err(anyhow::Error::msg)?;
        Ok(match (found, &this.view) {
            (Some(i), Some(view)) if i < view.rules.len() => {
                heap.alloc(Rule::read_only(view.rules[i].clone()))
            }
            _ => Value::new_none(),
        })
    }

    /// Ask for the directories `rels` (relative to the repository root,
    /// `""` for the root) to be indexed before resolution, as Gazelle's
    /// `GenerateResult.RelsToIndex`. When indexing is lazy, the run visits
    /// each directory that was not visited, with its parents, and indexes its
    /// rules; its subdirectories are not visited. A directory that does not
    /// exist is skipped.
    fn index_dirs<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] rels: UnpackList<String>,
    ) -> anyhow::Result<starlark::values::none::NoneType> {
        let this = GenerateRulesContext::of(this);
        for rel in &rels.items {
            if rel.starts_with('/') {
                anyhow::bail!("ctx.index_dirs: {rel:?} must be relative to the repository root");
            }
        }
        this.emitted.lock().unwrap().index_dirs.extend(rels.items);
        Ok(starlark::values::none::NoneType)
    }

    /// Report `message` with `severity`: "info" (a logged line), "warning"
    /// (never fails the run), "error" (fails it under `--strict`) or
    /// "failing" (fails it once every file is written). `path`,
    /// relative to the repository root, names the file the message is
    /// about; `code` names the message's cause with a failure code, or a
    /// list of them for a message that joins several. `plain` writes an
    /// "info" message alone, as `print()`: no log prefix, no path. A
    /// critical error is `fail()`.
    fn report<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] severity: &str,
        #[starlark(require = pos)] message: &str,
        #[starlark(require = named, default = NoneOr::None)] path: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] code: NoneOr<Value<'v>>,
        #[starlark(require = named, default = false)] plain: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<starlark::values::none::NoneType> {
        crate::report::report(
            eval,
            severity,
            message,
            path.into_option(),
            code.into_option(),
            plain,
        )?;
        Ok(starlark::values::none::NoneType)
    }
}

impl<'v> GenerateRulesContext<'v> {
    fn of(value: Value<'v>) -> &'v GenerateRulesContext<'v> {
        value
            .downcast_ref::<GenerateRulesContext>()
            .expect("generate.GenerateRulesContext methods are called on one")
    }
}

/// One source file in `ctx.sources.<group>`. Its extraction results are
/// asked of the host the first time `.extracted` is read, and kept.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.Source({path:?})")]
pub struct Source {
    path: String,
    /// The language's extract keys, in declaration order.
    #[allocative(skip)]
    keys: Arc<Vec<String>>,
    #[allocative(skip)]
    host: HostRef,
    #[allocative(skip)]
    extracted: OnceLock<Extracted>,
}

impl Source {
    fn extracted(&self) -> &Extracted {
        self.extracted.get_or_init(|| {
            let got = self.host.0.extract_source(&self.path);
            self.keys
                .iter()
                .map(|k| {
                    let v = got
                        .iter()
                        .find(|(gk, _)| gk == k)
                        .and_then(|(_, v)| v.clone());
                    (k.clone(), v)
                })
                .collect()
        })
    }
}

starlark_simple_value!(Source);

#[starlark_value(type = "generate.Source")]
impl<'v> StarlarkValue<'v> for Source {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "path" => Some(heap.alloc(self.path.as_str())),
            "extracted" => Some(
                heap.alloc(AllocStruct(self.extracted().iter().map(|(k, v)| {
                    (
                        k.as_str(),
                        v.as_ref()
                            .map_or(Value::new_none(), |v| alloc_extracted(heap, v)),
                    )
                }))),
            ),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        vec!["path".to_owned(), "extracted".to_owned()]
    }
}

/// `ctx.targets`: collects the rules a call emits, converted to Rust as they
/// arrive.
#[derive(Debug, Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.Targets")]
pub struct Targets {
    /// The language's kinds a `map_kind_key` may qualify, those declared
    /// with `qualified_map_kind`.
    #[trace(static)]
    qualified_kinds: Arc<Vec<String>>,
    /// The directory's BUILD file, whose rules `remove` looks up.
    #[trace(static)]
    #[allocative(skip)]
    build_file: Option<Arc<BuildFileView>>,
    /// Shared with the worker, which reads it after the call.
    #[trace(static)]
    #[allocative(skip)]
    emitted: Arc<Mutex<Emitted>>,
}

/// What `ctx.targets` and `ctx.index_dirs` collected during one call.
#[derive(Debug, Default)]
struct Emitted {
    targets: Vec<Target>,
    empty: Vec<Empty>,
    provided: Vec<(Provider, Vec<Symbol>)>,
    index_dirs: Vec<String>,
    contributed: Vec<(String, String, AttrValue)>,
}

#[starlark_value(type = "generate.Targets")]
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
            .expect("generate.Targets methods are called on a generate.Targets")
    }

    /// Marks `entry` empty, once however often it is marked.
    fn mark_empty(&self, entry: Empty) {
        let mut emitted = self.emitted.lock().unwrap();
        if !emitted.empty.contains(&entry) {
            emitted.empty.push(entry);
        }
    }

    /// `key` as a rule's `map_kind_key`: `<kind>:<qualifier>`, where `<kind>`
    /// is one of [`Self::qualified_kinds`].
    fn map_kind_key(&self, key: NoneOr<String>) -> anyhow::Result<Option<String>> {
        let Some(key) = key.into_option() else {
            return Ok(None);
        };
        match key.split_once(':') {
            Some((kind, qualifier))
                if !qualifier.is_empty() && self.qualified_kinds.iter().any(|k| k == kind) =>
            {
                Ok(Some(key))
            }
            _ => anyhow::bail!(
                "map_kind_key {key:?} must be `<kind>:<qualifier>` for a kind the language \
                 declares with qualified_map_kind = True (declared so: {})",
                if self.qualified_kinds.is_empty() {
                    "none".to_owned()
                } else {
                    self.qualified_kinds.join(", ")
                }
            ),
        }
    }
}

#[starlark_module]
fn targets_methods(registry: &mut MethodsBuilder) {
    /// Emit a rule of `kind`, which may be any kind: one of the language's
    /// kinds, a kind another language of the run declares, merged and loaded
    /// as the run declares it, or a kind no language declares, as Gazelle
    /// merges a rule of a kind it has no info for (an existing rule's values
    /// stay, attributes it lacks are added, and no load is added; `alias`
    /// and `filegroup` merge as Gazelle's generic kinds). `name` may be empty
    /// for a rule without one,
    /// such as `package`. A name may be emitted more than once, as a Gazelle
    /// language may generate two rules of one name: each matches an existing
    /// rule on its own (by name, kind or `match_attrs`), and those that match
    /// none are all appended, which fails the run with `duplicate-rule` at
    /// severity failing once it has written the file. Attribute values are bools, ints, strings, lists,
    /// string-keyed dicts, `generate.Import` placeholders, `generate.Expr`
    /// expressions and `generate.Select` and `generate.Glob` values, and
    /// `generate.Source`s, written as their paths; an attribute
    /// set to None is left out. `insert_at` places
    /// a rule that matches no existing rule before that statement of the
    /// BUILD file rather than at its end. `private` is data that travels with
    /// the rule but never reaches the BUILD file: the language's `resolve`
    /// and later languages' `generate_rules` (through `ctx.other_gen`) read it with
    /// `rule.private(key)`. Its values are those of attributes.
    ///
    /// `provides` is what the index finds the rule by. A symbol naming a
    /// `file` counts only while the rule, as merged into the BUILD file,
    /// holds that file in an attribute this call lists it in (see
    /// `orion_core::provides`).
    ///
    /// With `change_kind`, an existing rule of the same name that merges as
    /// another kind (through `map_kind` and `alias_kind`) takes `kind`
    /// before the merge, instead of the merge refusing it. `lacks` names
    /// attributes `kind` does not have. Before the merge the core removes
    /// the existing rule's values of the attributes `kind` lacks: those in
    /// `lacks`, and on a kind change those the old kind merges and `kind`
    /// does not. A value the merge would keep (`rule.ownership(key, phase =
    /// "kind_change")` is not `"owned"`) fails the run instead, naming the
    /// rule and attribute; a rule marked `# keep` is left as it is. See
    /// `orion_core::kind_change`.
    ///
    /// `map_kind_key` is the `map_kind` key the core renames the rule by in
    /// place of its kind: with `# aspect:map_kind ts_project:{dirname}_tests
    /// jest_ts_project //tools:jest.bzl` in effect, a `ts_project` emitted
    /// with `map_kind_key = "ts_project:{dirname}_tests"` becomes a
    /// `jest_ts_project`, loaded from `//tools:jest.bzl`, its chain followed
    /// as for a kind, while other `ts_project` rules follow `ts_project`'s
    /// mapping. The key must qualify a kind the language declares with
    /// `qualified_map_kind`. A key no directive in effect maps leaves the
    /// rule to its kind's. The kind-change step compares kinds with the rule
    /// renamed so, and an existing rule whose kind it changes takes the key
    /// too.
    fn add<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] kind: &str,
        #[starlark(require = pos)] name: &str,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        attrs: UnpackDictEntries<String, Value<'v>>,
        #[starlark(require = named, default = UnpackList::default())] provides: UnpackList<
            &'v Symbol,
        >,
        #[starlark(require = named, default = NoneOr::None)] insert_at: NoneOr<i32>,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        private: UnpackDictEntries<String, Value<'v>>,
        #[starlark(require = named, default = false)] change_kind: bool,
        #[starlark(require = named, default = UnpackList::default())] lacks: UnpackList<String>,
        #[starlark(require = named, default = NoneOr::None)] map_kind_key: NoneOr<String>,
    ) -> anyhow::Result<starlark::values::none::NoneType> {
        let this = Targets::of(this);
        let map_kind_key = this.map_kind_key(map_kind_key)?;
        let convert = |what: &str, entries: Vec<(String, Value<'v>)>| {
            entries
                .into_iter()
                .map(|(key, value)| {
                    let converted = rule_attr_value(value)
                        .map_err(|e| anyhow::anyhow!("rule `{name}`, {what} `{key}`: {e}"))?;
                    if what == "attribute" && converted.has_nested_glob() {
                        anyhow::bail!(
                            "rule `{name}`, attribute `{key}`: a generate.Glob must be the whole value"
                        );
                    }
                    Ok((key, converted))
                })
                .collect::<anyhow::Result<Vec<_>>>()
        };
        let attrs = convert("attribute", attrs.entries)?;
        let private = convert("private key", private.entries)?;
        this.emitted.lock().unwrap().targets.push(Target {
            kind: kind.to_owned(),
            name: name.to_owned(),
            attrs,
            provides: provides.items.into_iter().cloned().collect(),
            insert_at: match insert_at.into_option() {
                None => None,
                Some(i) if i >= 0 => Some(i as usize),
                Some(i) => anyhow::bail!("rule `{name}`: insert_at must not be negative, got {i}"),
            },
            change_kind,
            lacks: lacks.items,
            map_kind_key,
            private,
        });
        Ok(starlark::values::none::NoneType)
    }

    /// Index `provider` as providing `provides`, the way a generated rule's
    /// `provides` are indexed; nothing reaches the BUILD file. `provider`
    /// is the name of a file or target of the directory (a name starting
    /// with `@` but holding no `//`, such as `@icons/logo.svg`, is a file),
    /// an absolute label (`//pkg:name` or `@repo//pkg:name`) of a target of
    /// any package, or a `generate.Import`: a deferred provider, which
    /// provides whatever the import resolves to, resolved once for every
    /// importer in this directory's scope, its `resolve` directives
    /// applying, through the index of this language (see `ctx.find`). An
    /// import of one rule takes the rules that provide it before any
    /// provider declared so. A provider named twice is indexed with both
    /// lists. A symbol here names no `file`, which only a rule can hold.
    fn provide<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] provider: Value<'v>,
        #[starlark(require = pos)] provides: UnpackList<&'v Symbol>,
    ) -> anyhow::Result<starlark::values::none::NoneType> {
        let provider = if let Some(name) = provider.unpack_str() {
            if name.is_empty() {
                anyhow::bail!("ctx.targets.provide: the provider name is empty");
            }
            Provider::Label(name.to_owned())
        } else if let Some(imp) = provider.downcast_ref::<Import>() {
            Provider::Import(imp.clone())
        } else {
            anyhow::bail!(
                "ctx.targets.provide: the provider is a `{}`, not a name, a label or a `generate.Import`",
                provider.get_type()
            );
        };
        if let Some(s) = provides.items.iter().find(|s| s.file.is_some()) {
            anyhow::bail!(
                "ctx.targets.provide: {s} names a file, which only `ctx.targets.add` takes: a symbol's file counts while its rule holds the file, and a provider declared here is no rule"
            );
        }
        let this = Targets::of(this);
        this.emitted
            .lock()
            .unwrap()
            .provided
            .push((provider, provides.items.into_iter().cloned().collect()));
        Ok(starlark::values::none::NoneType)
    }

    /// Mark an existing rule of `kind`, any kind, named `name` for deletion
    /// when it has no sources left. A rule may be both marked empty and
    /// emitted: the existing rule is then emptied first and the emitted one
    /// merges into what is left, as Gazelle merges. Marking a rule twice is
    /// marking it once. `map_kind_key` renames the rule as for `add`, so it
    /// matches the rules `add` emits with the key. With `change_kind`, an
    /// existing rule of the same name that merges as another kind takes
    /// `kind` (and the key) first, through the kind-change step, so the
    /// merge can empty it. A rule marked with `change_kind`, or with a key a
    /// directive maps, follows its whole `map_kind` chain, as `add`'s rules
    /// do; any other takes one step, as in Gazelle. A mark of an
    /// `alias_kind` wrapper's kind decides whether the rule of that kind it
    /// empties is left empty by the info of the kind the wrapper wraps, as
    /// Gazelle's merge does.
    fn empty<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] kind: &str,
        #[starlark(require = pos)] name: &str,
        #[starlark(require = named, default = NoneOr::None)] map_kind_key: NoneOr<String>,
        #[starlark(require = named, default = false)] change_kind: bool,
    ) -> anyhow::Result<starlark::values::none::NoneType> {
        let this = Targets::of(this);
        let map_kind_key = this.map_kind_key(map_kind_key)?;
        this.mark_empty(Empty {
            kind: kind.to_owned(),
            name: name.to_owned(),
            map_kind_key,
            change_kind,
            declared_only: false,
        });
        Ok(starlark::values::none::NoneType)
    }

    /// Remove the rule named `name` of the directory's BUILD file, as
    /// aspect-gazelle's `ctx.targets.remove`: mark the file's first rule of
    /// that name empty (see `empty`) as a rule of `kind`, or of its own kind
    /// as the file spells it when `kind` is None. Nothing happens when the
    /// directory has no BUILD file or the file no rule of that name.
    ///
    /// The mark takes one `map_kind` step and matches the file's rule of the
    /// name when that rule's kind, its whole chain applied, or the kind its
    /// `alias_kind` wrapper wraps, is the mark's. It merges with the kind
    /// info aspect-gazelle's merge used, whose kind table held only the kinds
    /// its languages declared (see [`Empty::declared_only`]): that of the
    /// kind the directory last mapped to the mark's kind, by a generated,
    /// existing or marked rule, when it mapped one there, else that of the
    /// mark's kind; none for a kind no language declares. The rule then goes
    /// unless `# keep` keeps it or, once the merge has cleared the info's
    /// `mergeable` attributes, and after resolution its `resolve` ones, it
    /// keeps one of the info's `non_empty` attributes. Without info nothing
    /// is cleared. Without info, or with info that leaves `non_empty` unset,
    /// the rule stays, but for a `filegroup` without `srcs` or an `alias`
    /// without `actual`, which goes, as for Gazelle's generic kinds. Whether
    /// a rule of an `alias_kind` wrapper is left empty is decided by the info
    /// of the kind it wraps, as Gazelle's merge decides it.
    fn remove<'v>(
        this: Value<'v>,
        name: &str,
        #[starlark(default = NoneOr::None)] kind: NoneOr<String>,
    ) -> anyhow::Result<starlark::values::none::NoneType> {
        if name.is_empty() {
            anyhow::bail!("ctx.targets.remove: the name is empty");
        }
        let this = Targets::of(this);
        let existing = this
            .build_file
            .as_ref()
            .and_then(|f| f.rules.iter().find(|r| r.name == name));
        if let Some(existing) = existing {
            this.mark_empty(Empty {
                kind: kind.into_option().unwrap_or_else(|| existing.kind.clone()),
                name: name.to_owned(),
                map_kind_key: None,
                change_kind: false,
                declared_only: true,
            });
        }
        Ok(starlark::values::none::NoneType)
    }
}

/// A float literal as Gazelle writes a float attribute value
/// ([`orion_extract::go_float`]), or an error for an infinite or NaN one,
/// which has no literal.
fn float_literal(f: f64) -> anyhow::Result<starlark_cst::Expr> {
    if !f.is_finite() {
        anyhow::bail!("the float {f} cannot be an attribute value");
    }
    Ok(starlark_cst::Expr::Literal(Box::new(
        starlark_cst::LiteralExpr {
            token: orion_extract::go_float(f),
            ..Default::default()
        },
    )))
}

/// `value` as an attribute value, or why it cannot be one. A float is a
/// literal expression, written as [`float_literal`] writes it.
pub(crate) fn attr_value(value: Value) -> anyhow::Result<AttrValue> {
    convert_value(value, false)
}

/// `value` as the value of a rule's attribute or private key: as
/// [`attr_value`], but a `generate.Source`, anywhere in it, is its path, as
/// aspect-gazelle wrote a source in an attribute.
fn rule_attr_value(value: Value) -> anyhow::Result<AttrValue> {
    convert_value(value, true)
}

/// `value` as an attribute value, a `generate.Source` as its path when
/// `sources`.
fn convert_value(value: Value, sources: bool) -> anyhow::Result<AttrValue> {
    if sources && let Some(source) = value.downcast_ref::<Source>() {
        return Ok(AttrValue::String(source.path.clone()));
    }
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
    if let Some(f) = value.downcast_ref::<starlark::values::float::StarlarkFloat>() {
        return float_literal(f.0).map(|e| AttrValue::Expr(ExprValue::new(e)));
    }
    if let Some(import) = value.downcast_ref::<Import>() {
        return Ok(AttrValue::Import(Box::new(import.clone())));
    }
    if let Some(expr) = value.downcast_ref::<ExprValue>() {
        return Ok(AttrValue::Expr(expr.clone()));
    }
    if let Some(s) = value.downcast_ref::<crate::select::SelectValue>() {
        return Ok(s.0.clone());
    }
    if let Some(g) = value.downcast_ref::<crate::select::GlobValue>() {
        return Ok(g.0.clone());
    }
    let items = ListRef::from_value(value)
        .map(|l| l.content())
        .or_else(|| TupleRef::from_value(value).map(|t| t.content()));
    if let Some(items) = items {
        return Ok(AttrValue::List(
            items
                .iter()
                .map(|v| convert_value(*v, sources))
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
                Ok((key.to_owned(), convert_value(v, sources)?))
            })
            .collect::<anyhow::Result<_>>()?;
        return Ok(AttrValue::Dict(entries));
    }
    anyhow::bail!("a `{}` cannot be an attribute value", value.get_type())
}
