//! Evaluating extension modules into [`LanguageSpec`]s.
//!
//! Extensions do not run through the task runtime's loader. Each file is
//! evaluated here, once, on one thread, with AXL's dialect and base globals
//! ([`axl_types::base`], the ones task files get too), and nothing that
//! reaches outside the process: no `ctx`, no `std`, no tasks or traits. Its
//! loads resolve to:
//!
//! - `@aspect//generate/api.axl`, a module whose one export is the `generate`
//!   namespace;
//! - the other `@aspect//generate/` files, the generate engine's AXL library
//!   ([`crate::stdlib`]);
//! - `./x.axl` and `../x.axl`, against the loading file;
//! - `x/y.axl`, against the root of the extension's own module;
//! - `.bzl` files in those two forms, evaluated as AXL like a `.axl` file, so
//!   a constants file the repository's Bazel code loads can be shared. In a
//!   `.bzl` file each of Bazel's own globals AXL lacks ([`BAZEL_GLOBALS`]:
//!   `rule`, `native`, `select`, ...) is a stand-in ([`bzl_globals`]) that
//!   fails when it is used, naming the file, the line and the global, so a
//!   file whose macros use `native` still loads for its constants. A `.bzl`
//!   file may also be named by a label of the module's repository, as
//!   Bazel code names it ([`bzl_label`]).
//!
//! Nothing else: the rest of `@aspect//` is task code, as are `@std//` and
//! `@bazel//`, and a language reaches no other module's files
//! ([`library_target`] says which). Nothing may leave the module root. The
//! frozen modules are then shared by every worker thread that calls a
//! callback (see [`crate::generate`]), which is
//! why extension code can hold no state of its own: what a module computes at
//! load time is frozen, and a callback that tries to change it fails.
//!
//! [`load`] parses the files on several threads, following each file's `load`
//! statements, and evaluates each file as soon as the files it loads are
//! frozen, while the first thread builds the globals. Evaluation has no effect
//! beyond the frozen module but what it prints, so when a file fails, prints,
//! or the loads form a cycle, the files are evaluated again one at a time, in
//! load order, by [`Loader`], whose errors and prints are those of the run.
//!
//! [`load`] returns the languages in the order of the files it is given,
//! declaration order; [`Declarations::load`] puts them in the root module's
//! `generate_language_order` when it has one ([`in_order`]), which is the run
//! order.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};

use allocative::Allocative;
use derive_more::Display;
use starlark::any::ProvidesStaticType;
use starlark::codemap::FileSpan;
use starlark::environment::{FrozenModule, Globals, GlobalsBuilder, Module};
use starlark::eval::{Arguments, Evaluator, FileLoader};
use starlark::starlark_simple_value;
use starlark::syntax::{AstModule, Dialect};
use starlark::values::{Heap, NoSerialize, StarlarkValue, Value, starlark_value};

use crate::data_file::Loading;
use crate::language::LanguageSpec;
use crate::report::{Log, printed};

/// The load path of the module that exports the `generate` namespace.
pub const API_MODULE: &str = "@aspect//generate/api.axl";

/// The prefix of the load paths of the generate engine's AXL: the API module
/// and the library.
pub const LIBRARY_PREFIX: &str = "@aspect//generate/";

/// One file of an extension module and the languages it exports, as a
/// module's `MODULE.aspect` declares them with `use_generate_language`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionRef {
    /// The name of the AXL module the file belongs to.
    pub module: String,
    /// The module's root directory, which loads may not leave.
    pub root: PathBuf,
    /// The file, relative to `root`.
    pub file: PathBuf,
    /// The names of the `generate.language(...)` values the file exports.
    pub symbols: Vec<String>,
}

/// A language and the file that declared it.
#[derive(Debug, Clone)]
pub struct LoadedLanguage {
    pub spec: LanguageSpec,
    pub module: String,
    pub file: PathBuf,
}

/// The languages of every configured extension, what their modules printed
/// while loading, and the files they come from.
#[derive(Debug, Clone, Default)]
pub struct Extensions {
    pub languages: Vec<LoadedLanguage>,
    pub prints: Vec<String>,
    /// Every extension file evaluated and every data file they declared
    /// (`generate.data_file`), by absolute path, sorted.
    pub files: Vec<PathBuf>,
}

/// The Starlark dialect of extension files: AXL's
/// ([`axl_types::base::dialect`]).
pub fn dialect() -> Dialect {
    axl_types::base::dialect()
}

/// The globals of extension files: AXL's base globals
/// ([`axl_types::base::globals`]), with a `fail` that takes failure codes
/// ([`crate::report`]). The `generate` namespace is not among them; a file
/// loads it. Built once per process.
pub fn globals() -> Globals {
    static GLOBALS: OnceLock<Globals> = OnceLock::new();
    GLOBALS
        .get_or_init(|| {
            axl_types::base::globals()
                .with(crate::report::register_fail)
                .build()
        })
        .clone()
}

/// The globals of `.bzl` files: those of extension files ([`globals`]) and,
/// for each of [`BAZEL_GLOBALS`] they lack, a [`BazelGlobal`] stand-in.
/// Built once per process.
pub fn bzl_globals() -> Globals {
    static GLOBALS: OnceLock<Globals> = OnceLock::new();
    GLOBALS
        .get_or_init(|| {
            let base = globals();
            let defined: HashSet<String> = base.names().map(|n| n.as_str().to_owned()).collect();
            let mut builder = axl_types::base::globals().with(crate::report::register_fail);
            for name in BAZEL_GLOBALS.iter().filter(|n| !defined.contains(**n)) {
                builder.set(
                    name,
                    BazelGlobal {
                        name: (*name).to_owned(),
                    },
                );
            }
            builder.build()
        })
        .clone()
}

/// The globals a file of an extension module is evaluated with:
/// [`bzl_globals`] for a `.bzl` file, else [`globals`].
fn globals_for(path: &Path) -> Globals {
    if is_bzl(path) {
        bzl_globals()
    } else {
        globals()
    }
}

fn is_bzl(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "bzl")
}

/// A Bazel global a `.bzl` file names, or an attribute of one
/// (`native.glob`), which AXL does not have. Calling it fails, naming where
/// the call is and the global; reading an attribute gives the stand-in of
/// that attribute, which fails the same way when it is called. Anything
/// else, such as passing it along, is allowed, so a `.bzl` file loads for
/// its constants whatever its macros use.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("{name}")]
pub struct BazelGlobal {
    name: String,
}

starlark_simple_value!(BazelGlobal);

#[starlark_value(type = "bazel_global")]
impl<'v> StarlarkValue<'v> for BazelGlobal {
    fn invoke(
        &self,
        _me: Value<'v>,
        _args: &Arguments<'v, '_>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> starlark::Result<Value<'v>> {
        Err(starlark::Error::new_other(bazel_global_used(
            &self.name,
            eval.call_stack_top_location(),
        )))
    }

    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        Some(heap.alloc_simple(BazelGlobal {
            name: format!("{}.{attribute}", self.name),
        }))
    }
}

/// The error of a call of Bazel global `name` at `at` (file, line and
/// column) in a `.bzl` file.
fn bazel_global_used(name: &str, at: Option<FileSpan>) -> anyhow::Error {
    let at = at
        .map(|span| {
            let begin = span.resolve_span().begin;
            format!(
                "{}:{}:{}: ",
                span.filename(),
                begin.line + 1,
                begin.column + 1
            )
        })
        .unwrap_or_default();
    anyhow::anyhow!(
        "{at}`{name}` is one of Bazel's globals: a .bzl file a generate language loads is evaluated as AXL, without Bazel's globals, so only what needs none of them can be used. Move what uses `{name}` to a file the language does not load."
    )
}

/// The module `@aspect//generate/api.axl` resolves to, built once per process.
pub(crate) fn api_module() -> anyhow::Result<FrozenModule> {
    static MODULE: OnceLock<Result<FrozenModule, String>> = OnceLock::new();
    MODULE
        .get_or_init(|| {
            let globals = GlobalsBuilder::new()
                .with(crate::namespace::register)
                .build();
            FrozenModule::from_globals(&globals).map_err(|e| format!("{e:?}"))
        })
        .clone()
        .map_err(anyhow::Error::msg)
}

/// Evaluate every file `refs` names and return the languages they export, in
/// the order of `refs` and then of each entry's `symbols`. Fails on the first
/// file that does not load, an exported name that is missing or is not a
/// `generate.language(...)`, two languages with one name, and two languages
/// that declare one kind in ways that conflict (`check_shared_kinds`).
pub fn load(refs: &[ExtensionRef]) -> anyhow::Result<Extensions> {
    if let Some((modules, data_files)) = load_parallel(refs) {
        let mut files: Vec<PathBuf> = modules.keys().cloned().chain(data_files).collect();
        files.sort();
        files.dedup();
        return Ok(Extensions {
            languages: languages(refs, |_, path| Ok(modules[path].clone()))?,
            prints: Vec::new(),
            files,
        });
    }
    let loader = Loader::new();
    let languages = languages(refs, |r, path| loader.eval(&r.root, path))?;
    let mut files: Vec<PathBuf> = loader.modules.borrow().keys().cloned().collect();
    files.extend(loader.data_files.take());
    files.sort();
    files.dedup();
    Ok(Extensions {
        languages,
        prints: loader.prints(),
        files,
    })
}

/// The generate languages a run's modules declare: the files in declaration
/// order, and the order the root module's `generate_language_order` gives, which
/// replaces declaration order when present.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Declarations {
    pub refs: Vec<ExtensionRef>,
    pub order: Option<Vec<String>>,
    /// The root's dependencies whose languages it does not use (they do not
    /// set `auto_use_generate_languages`), in declaration order, which an
    /// error about a language no used module declares looks in to say how
    /// to use it, and `aspect setup generate` to use one.
    pub unused_deps: Vec<UnusedDep>,
}

/// A root dependency whose generate languages the root does not use: the
/// AXL module's name and root directory, and how many of
/// [`Declarations::refs`] come before the place its languages would take in
/// declaration order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnusedDep {
    pub module: String,
    pub root: PathBuf,
    pub refs_before: usize,
}

impl Declarations {
    /// [`load`] the files, then put their languages in `order` when there is
    /// one ([`in_order`]).
    pub fn load(&self) -> anyhow::Result<Extensions> {
        let mut extensions = load(&self.refs)?;
        if let Some(order) = &self.order {
            extensions.languages = in_order(extensions.languages, order)?;
        }
        Ok(extensions)
    }
}

/// `languages` in the order `order`, the root module's
/// `generate_language_order`, names them. Fails, naming each culprit, when
/// `order` leaves out one of `languages`, names a language none of them is,
/// or names one more than once: the order must list every language exactly
/// once, so the engine never has to guess where one runs.
pub fn in_order(
    languages: Vec<LoadedLanguage>,
    order: &[String],
) -> anyhow::Result<Vec<LoadedLanguage>> {
    let mut problems = Vec::new();
    let missing: Vec<String> = languages
        .iter()
        .filter(|l| !order.contains(&l.spec.name))
        .map(|l| {
            format!(
                "{} (from {} of module {})",
                l.spec.name,
                l.file.display(),
                l.module
            )
        })
        .collect();
    if !missing.is_empty() {
        problems.push(format!("it leaves out {}", missing.join(", ")));
    }
    let mut unknown: Vec<&str> = Vec::new();
    let mut repeated: Vec<&str> = Vec::new();
    for (i, name) in order.iter().enumerate() {
        if !languages.iter().any(|l| &l.spec.name == name) {
            if !unknown.contains(&name.as_str()) {
                unknown.push(name);
            }
        } else if order[..i].contains(name) && !repeated.contains(&name.as_str()) {
            repeated.push(name);
        }
    }
    if !unknown.is_empty() {
        problems.push(format!(
            "it names {}, which no module in use declares",
            unknown.join(", ")
        ));
    }
    if !repeated.is_empty() {
        problems.push(format!("it names {} more than once", repeated.join(", ")));
    }
    if !problems.is_empty() {
        anyhow::bail!(
            "generate_language_order in the root MODULE.aspect must name every generate language the modules in use declare, each once: {}. Fix the call in the root MODULE.aspect.",
            problems.join("; ")
        );
    }
    let mut by_name: HashMap<String, LoadedLanguage> = languages
        .into_iter()
        .map(|l| (l.spec.name.clone(), l))
        .collect();
    Ok(order
        .iter()
        .map(|name| by_name.remove(name).expect("checked above"))
        .collect())
}

/// The languages `refs` export, for [`load`], each file's frozen module from
/// `module`.
fn languages(
    refs: &[ExtensionRef],
    module: impl Fn(&ExtensionRef, &Path) -> anyhow::Result<FrozenModule>,
) -> anyhow::Result<Vec<LoadedLanguage>> {
    let mut languages: Vec<LoadedLanguage> = Vec::new();
    let mut names = BTreeSet::new();
    for r in refs {
        let path = confine(&r.root, &r.file)
            .map_err(|e| anyhow::anyhow!("module `{}`: {}: {e}", r.module, r.file.display()))?;
        let module = module(r, &path)?;
        for symbol in &r.symbols {
            let value = module.get(symbol).map_err(|_| {
                anyhow::anyhow!(
                    "{}: no public `{symbol}` to use as a generate language",
                    path.display()
                )
            })?;
            let spec = LanguageSpec::from_value(&value)
                .map_err(|e| anyhow::anyhow!("{}: `{symbol}`: {e}", path.display()))?;
            if !names.insert(spec.name.clone()) {
                let first = languages.iter().find(|l| l.spec.name == spec.name).unwrap();
                anyhow::bail!(
                    "two generate languages are named `{}`: one in {} and one in {}",
                    spec.name,
                    first.file.display(),
                    path.display()
                );
            }
            languages.push(LoadedLanguage {
                spec,
                module: r.module.clone(),
                file: r.file.clone(),
            });
        }
    }
    check_shared_kinds(&languages)?;
    Ok(languages)
}

/// Fails, naming both languages with the file and module of each, when two
/// of `languages` declare one kind in ways no combination of the two
/// honours ([`crate::values::KindSpec::combine`]). Declarations that combine
/// make one kind of the run.
fn check_shared_kinds(languages: &[LoadedLanguage]) -> anyhow::Result<()> {
    for (i, a) in languages.iter().enumerate() {
        for b in &languages[i + 1..] {
            for ka in &a.spec.kinds {
                let Some(kb) = b.spec.kind(&ka.name) else {
                    continue;
                };
                if let Err(e) = ka.combine(kb) {
                    anyhow::bail!(
                        "kind `{}` is declared by language `{}` ({} of module {}) and language `{}` ({} of module {}) with {e}; declare it alike in both, or in one of them only",
                        ka.name,
                        a.spec.name,
                        a.file.display(),
                        a.module,
                        b.spec.name,
                        b.file.display(),
                        b.module
                    );
                }
            }
        }
    }
    Ok(())
}

/// Evaluates the files of extension modules, each once, one at a time.
pub(crate) struct Loader {
    dialect: Dialect,
    globals: Globals,
    /// Every file evaluated so far, by absolute path.
    modules: RefCell<HashMap<PathBuf, FrozenModule>>,
    /// The data files the evaluated files declared (`generate.data_file`).
    data_files: RefCell<Vec<PathBuf>>,
    /// The module root and path of each file being evaluated, innermost last.
    stack: RefCell<Vec<(PathBuf, PathBuf)>>,
    prints: Log,
}

/// Where a load path leads.
#[derive(Clone)]
pub(crate) enum Target {
    /// `@aspect//generate/api.axl`.
    Api,
    /// A file of the standard library, by index.
    Library(usize),
    /// A file of an extension module: its root and the file.
    File(PathBuf, PathBuf),
}

impl Loader {
    pub(crate) fn new() -> Loader {
        Loader {
            dialect: dialect(),
            globals: globals(),
            modules: RefCell::new(HashMap::new()),
            data_files: RefCell::new(Vec::new()),
            stack: RefCell::new(Vec::new()),
            prints: Log::default(),
        }
    }

    /// What the module-level code of the files evaluated so far printed.
    pub(crate) fn prints(&self) -> Vec<String> {
        printed(&self.prints.take())
    }

    /// The frozen module of `path`, a file of the module rooted at `root`.
    pub(crate) fn eval(&self, root: &Path, path: &Path) -> anyhow::Result<FrozenModule> {
        if let Some(module) = self.modules.borrow().get(path) {
            return Ok(module.clone());
        }
        if self.stack.borrow().iter().any(|(_, p)| p == path) {
            let chain = self
                .stack
                .borrow()
                .iter()
                .map(|(_, p)| format!("- {}", p.display()))
                .collect::<Vec<_>>()
                .join("\n");
            anyhow::bail!("load cycle:\n{chain}\n(back to {})", path.display());
        }
        let source = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        let ast = AstModule::parse(&path.to_string_lossy(), source, &self.dialect)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let globals = if is_bzl(path) {
            bzl_globals()
        } else {
            self.globals.clone()
        };
        self.stack
            .borrow_mut()
            .push((root.to_path_buf(), path.to_path_buf()));
        let loading = Loading::new(root, path);
        let result = Module::with_temp_heap(|module| {
            let mut eval = Evaluator::new(&module);
            eval.set_loader(self);
            eval.set_print_handler(&self.prints);
            eval.extra = Some(&loading);
            eval.eval_module(ast, &globals)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            drop(eval);
            module.freeze().map_err(|e| anyhow::anyhow!("{e:?}"))
        });
        self.stack.borrow_mut().pop();
        self.data_files.borrow_mut().extend(loading.data_files());
        let module = result?;
        self.modules
            .borrow_mut()
            .insert(path.to_path_buf(), module.clone());
        Ok(module)
    }

    fn resolve(&self, load: &str) -> anyhow::Result<Target> {
        let stack = self.stack.borrow();
        let (root, parent) = stack
            .last()
            .ok_or_else(|| anyhow::anyhow!("load {load:?} outside an extension file"))?;
        resolve(load, root, parent)
    }
}

/// The globals Bazel gives `.bzl` files that AXL does not have. In a `.bzl`
/// file a language loads, each is a [`BazelGlobal`] stand-in.
pub const BAZEL_GLOBALS: &[&str] = &[
    "AnalysisTestResultInfo",
    "CcInfo",
    "CcToolchainConfigInfo",
    "DefaultInfo",
    "InstrumentedFilesInfo",
    "JavaInfo",
    "JavaPluginInfo",
    "Label",
    "OutputGroupInfo",
    "PackageSpecificationInfo",
    "ProtoInfo",
    "PyInfo",
    "PyRuntimeInfo",
    "RunEnvironmentInfo",
    "analysis_test_transition",
    "apple_common",
    "aspect",
    "attr",
    "cc_common",
    "config",
    "config_common",
    "configuration_field",
    "coverage_common",
    "depset",
    "exec_group",
    "java_common",
    "macro",
    "materializer_rule",
    "module_extension",
    "native",
    "platform_common",
    "proto_common",
    "provider",
    "repository_rule",
    "rule",
    "select",
    "subrule",
    "tag_class",
    "testing",
    "toolchain_type",
    "transition",
    "visibility",
];

/// Where `load`, a load path in file `parent` of the module rooted at `root`,
/// leads. A `.bzl` file, or any file loading a `.bzl` file, may also name
/// it by a label of the module's repository ([`bzl_label`]).
fn resolve(load: &str, root: &Path, parent: &Path) -> anyhow::Result<Target> {
    if (is_bzl(parent) || load.ends_with(".bzl"))
        && let Some(file) = bzl_label(load, root, parent)?
    {
        return Ok(Target::File(root.to_path_buf(), confine(root, &file)?));
    }
    if let Some(target) = library_target(load)? {
        return Ok(target);
    }
    if load.starts_with("//") || load.starts_with(':') {
        anyhow::bail!(
            "load path {load:?} is a Bazel label; a generate language's files load a file of their module by its path from the module root (`x/y.bzl`) or from the loading file (`./y.bzl`)"
        );
    }
    if !load.ends_with(".axl") && !load.ends_with(".bzl") {
        anyhow::bail!("load path {load:?} must name a .axl or .bzl file");
    }
    Ok(Target::File(
        root.to_path_buf(),
        module_file(load, root, parent)?,
    ))
}

/// The files a Bazel repository's root holds, one of which marks it.
const REPOSITORY_MARKERS: &[&str] = &["MODULE.bazel", "REPO.bazel", "WORKSPACE", "WORKSPACE.bazel"];

/// The file, relative to `root`, that `load`, a load of a `.bzl` file or a
/// load in one, in file `parent` of the module rooted at `root`, names by a
/// Bazel label, as Bazel loads it;
/// `None` when `load` is no label. `//pkg:x.bzl` is `pkg/x.bzl` of the
/// repository, which the module's root must be (it holds one of
/// [`REPOSITORY_MARKERS`]), and `:x.bzl` is `x.bzl` of `parent`'s package,
/// the nearest directory up to the module root with a BUILD file. A label of
/// another repository (`@repo//...`, `@//...`) fails, as does a label of a
/// file that is not a `.bzl` file and a label whose repository or package
/// the module does not hold, saying why.
fn bzl_label(load: &str, root: &Path, parent: &Path) -> anyhow::Result<Option<PathBuf>> {
    if load.starts_with('@') && !load.starts_with(LIBRARY_PREFIX) && load.ends_with(".bzl") {
        anyhow::bail!(
            "load path {load:?} names a file of another Bazel repository; a generate language loads only files of its own module, by a label of the module's repository (`//pkg:x.bzl`) or by path"
        );
    }
    if (load.starts_with("//") || load.starts_with(':')) && !load.ends_with(".bzl") {
        anyhow::bail!(
            "load path {load:?} is a Bazel label that names no .bzl file; a label loads only a .bzl file, so load a .axl file by its path from the module root (`x/y.axl`) or from the loading file (`./y.axl`)"
        );
    }
    if let Some(label) = load.strip_prefix("//") {
        let Some((pkg, name)) = label.split_once(':') else {
            anyhow::bail!("load path {load:?} names no file; write the label as `//pkg:x.bzl`");
        };
        if !REPOSITORY_MARKERS.iter().any(|m| root.join(m).is_file()) {
            anyhow::bail!(
                "load path {load:?} is a label of the Bazel repository, but the module's root {} is not the repository's root (it holds none of {}), so the label names no file of the module; load the file by its path from the module root or from the loading file",
                root.display(),
                REPOSITORY_MARKERS.join(", ")
            );
        }
        return Ok(Some(Path::new(pkg).join(name)));
    }
    if let Some(name) = load.strip_prefix(':') {
        let mut dir = parent.parent().unwrap_or(root);
        loop {
            if ["BUILD.bazel", "BUILD"]
                .iter()
                .any(|b| dir.join(b).is_file())
            {
                let pkg = dir.strip_prefix(root).unwrap_or(Path::new(""));
                return Ok(Some(pkg.join(name)));
            }
            match dir.parent() {
                Some(up) if dir != root && up.starts_with(root) => dir = up,
                _ => break,
            }
        }
        anyhow::bail!(
            "load path {load:?} is relative to the Bazel package of {}, but no directory from there up to the module root holds a BUILD or BUILD.bazel file; load the file by its path",
            parent.display()
        );
    }
    Ok(None)
}

/// Where `load` leads when it names a module (`@<module>//...`): the API
/// module or a file of the library; `None` for a path of the loading file's
/// own module. Fails for any other module's file, saying what a language
/// can load: the rest of `@aspect//`, `@std//` and `@bazel//` are task code,
/// which the generate engine does not run, and other modules' files are out
/// of a language's reach.
pub(crate) fn library_target(load: &str) -> anyhow::Result<Option<Target>> {
    if !load.starts_with('@') {
        return Ok(None);
    }
    if load == API_MODULE {
        return Ok(Some(Target::Api));
    }
    if let Some(i) = crate::stdlib::find(load) {
        return Ok(Some(Target::Library(i)));
    }
    const CAN_LOAD: &str =
        "a generate language can load only `@aspect//generate/...` and its own module's files";
    if let Some(name) = load.strip_prefix(LIBRARY_PREFIX) {
        let files: Vec<&str> = std::iter::once("api.axl")
            .chain(crate::stdlib::FILES.iter().map(|(n, _)| *n))
            .collect();
        anyhow::bail!(
            "`{LIBRARY_PREFIX}` has no `{name}`; its files are {}",
            files.join(", ")
        );
    }
    let module = load
        .strip_prefix('@')
        .and_then(|l| l.split_once("//"))
        .map_or("", |(m, _)| m);
    if matches!(module, "aspect" | "std" | "bazel") {
        anyhow::bail!("{CAN_LOAD}; `{load}` is task code");
    }
    anyhow::bail!("{CAN_LOAD}; `{load}` is a file of module `{module}`")
}

/// The file `path` names in file `parent` of the module rooted at `root`:
/// `./x` and `../x` from `parent`'s directory, anything else from the root;
/// fails when it leaves the root.
pub(crate) fn module_file(path: &str, root: &Path, parent: &Path) -> anyhow::Result<PathBuf> {
    let rel = if path.starts_with("./") || path.starts_with("../") {
        let dir = parent
            .parent()
            .and_then(|d| d.strip_prefix(root).ok())
            .unwrap_or(Path::new(""));
        dir.join(path)
    } else {
        PathBuf::from(path)
    };
    confine(root, &rel)
}

impl FileLoader for Loader {
    fn load(&self, path: &str) -> starlark::Result<FrozenModule> {
        let module = match self.resolve(path).map_err(starlark::Error::new_other)? {
            Target::Api => api_module(),
            Target::Library(i) => crate::stdlib::module(i),
            Target::File(root, file) => self.eval(&root, &file),
        };
        module.map_err(starlark::Error::new_other)
    }
}

/// The most threads [`load_parallel`] runs on, its own included.
const LOAD_THREADS: usize = 4;

/// A file of the load graph, for [`load_parallel`].
struct GraphFile {
    /// The parsed file, until it is evaluated.
    ast: Option<AstModule>,
    /// Each load path the file names and where it leads.
    loads: Vec<(String, Target)>,
    /// The files it loads that are not frozen yet.
    waiting: usize,
    frozen: Option<FrozenModule>,
}

/// What a thread of [`load_parallel`] does next.
enum Job {
    Parse { root: PathBuf, path: PathBuf },
    Library(usize),
    Eval(PathBuf),
}

/// The shared state of [`load_parallel`].
#[derive(Default)]
struct Graph {
    files: HashMap<PathBuf, GraphFile>,
    /// The files found so far, parsed or not, by path, with their root.
    found: HashMap<PathBuf, PathBuf>,
    libraries: HashSet<usize>,
    /// The files that wait for each file to be frozen.
    dependents: HashMap<PathBuf, Vec<PathBuf>>,
    jobs: VecDeque<Job>,
    /// The data files the evaluated files declared.
    data_files: Vec<PathBuf>,
    /// Jobs queued or running.
    open: usize,
    failed: bool,
}

impl Graph {
    fn push(&mut self, job: Job) {
        self.open += 1;
        self.jobs.push_back(job);
    }

    /// Queues the parse of `path`, of the module rooted at `root`, unless it
    /// was found before; fails when it was found under another root.
    fn find(&mut self, root: &Path, path: &Path) {
        match self.found.get(path) {
            Some(r) if r != root => self.failed = true,
            Some(_) => {}
            None => {
                self.found.insert(path.to_path_buf(), root.to_path_buf());
                self.push(Job::Parse {
                    root: root.to_path_buf(),
                    path: path.to_path_buf(),
                });
            }
        }
    }

    /// Records `path`, parsed, and queues what it loads; queues its
    /// evaluation when nothing it loads is waiting.
    fn parsed(&mut self, path: PathBuf, ast: AstModule, loads: Vec<(String, Target)>) {
        let mut deps = BTreeSet::new();
        for (_, target) in &loads {
            match target {
                Target::Api => {}
                Target::Library(i) => {
                    if self.libraries.insert(*i) {
                        self.push(Job::Library(*i));
                    }
                }
                Target::File(r, p) => {
                    self.find(r, p);
                    if self.files.get(p).is_none_or(|f| f.frozen.is_none()) {
                        deps.insert(p.clone());
                    }
                }
            }
        }
        for d in &deps {
            self.dependents
                .entry(d.clone())
                .or_default()
                .push(path.clone());
        }
        if deps.is_empty() {
            self.push(Job::Eval(path.clone()));
        }
        self.files.insert(
            path,
            GraphFile {
                ast: Some(ast),
                loads,
                waiting: deps.len(),
                frozen: None,
            },
        );
    }

    /// Records `path`'s module and the data files it declared, and queues
    /// the files that waited only for it.
    fn frozen(&mut self, path: &Path, module: FrozenModule, data_files: Vec<PathBuf>) {
        if let Some(f) = self.files.get_mut(path) {
            f.frozen = Some(module);
        }
        self.data_files.extend(data_files);
        for d in self.dependents.remove(path).unwrap_or_default() {
            let f = self.files.get_mut(&d).expect("a dependent is parsed");
            f.waiting -= 1;
            if f.waiting == 0 {
                self.push(Job::Eval(d));
            }
        }
    }
}

/// The frozen module of every file `refs` reach, by path, evaluated on up to
/// [`LOAD_THREADS`] threads, and the data files they declared; `None` when a
/// file does not load, prints, or the loads form a cycle, for [`Loader`] to
/// evaluate them again one at a time (see the module docs).
fn load_parallel(refs: &[ExtensionRef]) -> Option<(HashMap<PathBuf, FrozenModule>, Vec<PathBuf>)> {
    let mut graph = Graph::default();
    for r in refs {
        graph.find(&r.root, &confine(&r.root, &r.file).ok()?);
    }
    if graph.failed {
        return None;
    }
    if graph.open == 0 {
        return Some((HashMap::new(), Vec::new()));
    }
    let state = (Mutex::new(graph), Condvar::new());
    let dialect = dialect();
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(LOAD_THREADS);
    std::thread::scope(|scope| {
        for _ in 1..threads {
            scope.spawn(|| work(&state, &dialect));
        }
        globals();
        if api_module().is_err() {
            fail(&state);
        }
        work(&state, &dialect);
    });
    let graph = state.0.into_inner().ok()?;
    if graph.failed {
        return None;
    }
    let modules = graph
        .files
        .into_iter()
        .map(|(path, f)| Some((path, f.frozen?)))
        .collect::<Option<_>>()?;
    Some((modules, graph.data_files))
}

fn fail(state: &(Mutex<Graph>, Condvar)) {
    state.0.lock().unwrap().failed = true;
    state.1.notify_all();
}

/// Runs the jobs of [`load_parallel`] until none is left or one fails.
fn work(state: &(Mutex<Graph>, Condvar), dialect: &Dialect) {
    let (lock, ready) = state;
    loop {
        let job = {
            let mut graph = lock.lock().unwrap();
            loop {
                if graph.failed || graph.open == 0 {
                    return;
                }
                if let Some(job) = graph.jobs.pop_front() {
                    if let Job::Eval(path) = &job {
                        let f = graph.files.get_mut(path).expect("a queued file is parsed");
                        let ast = f.ast.take().expect("a file is evaluated once");
                        let loads = f
                            .loads
                            .clone()
                            .into_iter()
                            .map(|(load, target)| {
                                let module = match &target {
                                    Target::File(_, p) => graph.files[p].frozen.clone(),
                                    _ => None,
                                };
                                (load, target, module)
                            })
                            .collect::<Vec<_>>();
                        let root = graph.found[path].clone();
                        drop(graph);
                        break (job, Some((root, ast, loads)));
                    }
                    break (job, None);
                }
                graph = ready.wait(graph).unwrap();
            }
        };
        let ok = match job {
            (Job::Parse { root, path }, _) => match parse(&root, &path, dialect) {
                Some((ast, loads)) => {
                    lock.lock().unwrap().parsed(path, ast, loads);
                    true
                }
                None => false,
            },
            (Job::Library(i), _) => crate::stdlib::module(i).is_ok(),
            (Job::Eval(path), Some((root, ast, loads))) => {
                match evaluate(&root, &path, ast, &loads, &globals_for(&path)) {
                    Some((module, data_files)) => {
                        lock.lock().unwrap().frozen(&path, module, data_files);
                        true
                    }
                    None => false,
                }
            }
            (Job::Eval(_), None) => unreachable!("an evaluation takes its file"),
        };
        let mut graph = lock.lock().unwrap();
        graph.open -= 1;
        graph.failed |= !ok;
        ready.notify_all();
    }
}

/// `path` parsed, with where each of its loads leads.
fn parse(
    root: &Path,
    path: &Path,
    dialect: &Dialect,
) -> Option<(AstModule, Vec<(String, Target)>)> {
    let source = std::fs::read_to_string(path).ok()?;
    let ast = AstModule::parse(&path.to_string_lossy(), source, dialect).ok()?;
    let loads = ast
        .loads()
        .iter()
        .map(|l| {
            Some((
                l.module_id.to_owned(),
                resolve(l.module_id, root, path).ok()?,
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    Some((ast, loads))
}

/// Serves an evaluation of [`load_parallel`] the modules its file loads.
struct Frozen<'a>(&'a [(String, Target, Option<FrozenModule>)]);

impl FileLoader for Frozen<'_> {
    fn load(&self, path: &str) -> starlark::Result<FrozenModule> {
        let (_, target, module) = self
            .0
            .iter()
            .find(|(load, ..)| load == path)
            .ok_or_else(|| starlark::Error::new_other(anyhow::anyhow!("no load {path:?}")))?;
        match (target, module) {
            (Target::Api, _) => api_module(),
            (Target::Library(i), _) => crate::stdlib::module(*i),
            (Target::File(..), Some(module)) => Ok(module.clone()),
            (Target::File(_, p), None) => Err(anyhow::anyhow!("{} is not frozen", p.display())),
        }
        .map_err(starlark::Error::new_other)
    }
}

/// `ast`, of `path` in the module rooted at `root`, evaluated and frozen,
/// with the data files it declared; `None` when it fails or prints.
fn evaluate(
    root: &Path,
    path: &Path,
    ast: AstModule,
    loads: &[(String, Target, Option<FrozenModule>)],
    globals: &Globals,
) -> Option<(FrozenModule, Vec<PathBuf>)> {
    let prints = Log::default();
    let loader = Frozen(loads);
    let loading = Loading::new(root, path);
    let module = Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.set_loader(&loader);
        eval.set_print_handler(&prints);
        eval.extra = Some(&loading);
        eval.eval_module(ast, globals).ok()?;
        drop(eval);
        module.freeze().ok()
    })?;
    prints
        .take()
        .is_empty()
        .then(|| (module, loading.data_files()))
}

/// `rel` joined onto `root`, refusing a path that leaves `root` or is absolute.
pub(crate) fn confine(root: &Path, rel: &Path) -> anyhow::Result<PathBuf> {
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for component in rel.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => parts.push(part),
            Component::ParentDir => {
                if parts.pop().is_none() {
                    anyhow::bail!("{} leaves the module root", rel.display());
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                anyhow::bail!("{} is absolute; name a file of the module", rel.display())
            }
        }
    }
    let mut path = root.to_path_buf();
    path.extend(parts);
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confine_keeps_paths_inside_the_root() {
        let root = Path::new("/m");
        assert_eq!(
            confine(root, Path::new("a/./b.axl")).unwrap(),
            Path::new("/m/a/b.axl")
        );
        assert_eq!(
            confine(root, Path::new("a/../b.axl")).unwrap(),
            Path::new("/m/b.axl")
        );
        assert!(confine(root, Path::new("../b.axl")).is_err());
        assert!(confine(root, Path::new("/etc/b.axl")).is_err());
    }

    /// Extension files see AXL's base globals, the task runtime's too, and
    /// nothing else: the generate engine replaces only `fail`.
    #[test]
    fn extension_globals_are_the_base_globals() {
        let names =
            |g: &Globals| -> BTreeSet<String> { g.names().map(|n| n.to_string()).collect() };
        assert_eq!(
            names(&globals()),
            names(&axl_types::base::globals().build())
        );
    }

    fn refs(fx: &crate::tests::Fixture, file: &str) -> Vec<ExtensionRef> {
        vec![ExtensionRef {
            module: "fixture".to_owned(),
            root: fx.root(),
            file: PathBuf::from(file),
            symbols: vec!["lang".to_owned()],
        }]
    }

    #[test]
    fn files_load_in_parallel_unless_one_prints_fails_or_loads_in_a_cycle() {
        use crate::tests::diamond;
        let (modules, _) = load_parallel(&refs(&diamond(false), "lang.axl")).unwrap();
        assert_eq!(modules.len(), 4);
        assert!(load_parallel(&refs(&diamond(true), "lang.axl")).is_none());
        let fx = crate::tests::Fixture::new(&[
            ("a.axl", "load(\"./b.axl\", \"B\")\nA = 1\n"),
            ("b.axl", "load(\"./a.axl\", \"A\")\nB = 1\n"),
            ("c.axl", "C = 1 // 0\n"),
        ]);
        assert!(load_parallel(&refs(&fx, "a.axl")).is_none());
        assert!(load_parallel(&refs(&fx, "c.axl")).is_none());
        assert!(load_parallel(&refs(&fx, "missing.axl")).is_none());
    }

    /// The languages `a`, `b` and `c` of one file, in that order.
    fn abc() -> (crate::tests::Fixture, Vec<LoadedLanguage>) {
        let fx = crate::tests::Fixture::new(&[(
            "abc.axl",
            "load(\"@aspect//generate/api.axl\", \"generate\")\na = generate.language(name = \"a\", api = 0)\nb = generate.language(name = \"b\", api = 0)\nc = generate.language(name = \"c\", api = 0)\n",
        )]);
        let languages = fx.load("abc.axl", &["a", "b", "c"]).unwrap().languages;
        (fx, languages)
    }

    fn names(languages: &[LoadedLanguage]) -> Vec<&str> {
        languages.iter().map(|l| l.spec.name.as_str()).collect()
    }

    fn order(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn an_order_naming_every_language_once_is_the_run_order() {
        let (_fx, languages) = abc();
        let ordered = in_order(languages, &order(&["c", "a", "b"])).unwrap();
        assert_eq!(names(&ordered), ["c", "a", "b"]);
    }

    #[test]
    fn an_order_fails_naming_each_language_it_leaves_out_or_does_not_know_or_repeats() {
        let (_fx, languages) = abc();
        let err = in_order(languages, &order(&["c", "x", "c", "y", "x", "c"]))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "generate_language_order in the root MODULE.aspect must name every generate language the modules in use declare, each once: it leaves out a (from abc.axl of module fixture), b (from abc.axl of module fixture); it names x, y, which no module in use declares; it names c more than once. Fix the call in the root MODULE.aspect."
        );
    }

    #[test]
    fn an_empty_order_fits_no_languages() {
        assert!(in_order(Vec::new(), &[]).unwrap().is_empty());
        let (_fx, languages) = abc();
        assert!(
            in_order(languages, &[])
                .unwrap_err()
                .to_string()
                .contains("it leaves out a (from abc.axl of module fixture), b")
        );
    }

    /// Two languages may declare one kind, unless their declarations
    /// conflict: the load then fails naming both, with file and module.
    #[test]
    fn languages_declaring_one_kind_load_unless_the_declarations_conflict() {
        let file = |b_kind: &str| {
            format!(
                "load(\"@aspect//generate/api.axl\", \"generate\")\na = generate.language(name = \"a\", api = 0, kinds = [generate.kind(name = \"k\", loaded_from = \"@r//:k.bzl\", mergeable = [\"srcs\"])])\nb = generate.language(name = \"b\", api = 0, kinds = [{b_kind}])\n"
            )
        };
        for compatible in [
            "generate.kind(name = \"k\", loaded_from = \"@r//:k.bzl\", mergeable = [\"srcs\"])",
            "generate.kind(name = \"k\", resolve = [\"deps\"], non_empty = [])",
            "generate.kind(name = \"k\", loaded_from = \"//:k.bzl\")",
        ] {
            let fx = crate::tests::Fixture::new(&[("ab.axl", file(compatible).as_str())]);
            assert!(fx.load("ab.axl", &["a", "b"]).is_ok(), "{compatible}");
        }
        for (conflicting, why) in [(
            "generate.kind(name = \"k\", select_merge = \"any\")",
            "select_merge \"platforms\" and \"any\"",
        )] {
            let fx = crate::tests::Fixture::new(&[("ab.axl", file(conflicting).as_str())]);
            let err = fx.load("ab.axl", &["a", "b"]).unwrap_err().to_string();
            assert_eq!(
                err,
                format!(
                    "kind `k` is declared by language `a` (ab.axl of module fixture) and language `b` (ab.axl of module fixture) with {why}; declare it alike in both, or in one of them only"
                )
            );
        }
    }

    #[test]
    fn declarations_without_an_order_keep_declaration_order() {
        let (fx, _) = abc();
        let mut declared = Declarations {
            refs: vec![ExtensionRef {
                module: "fixture".to_owned(),
                root: fx.root(),
                file: PathBuf::from("abc.axl"),
                symbols: order(&["b", "a", "c"]),
            }],
            order: None,
            unused_deps: Vec::new(),
        };
        assert_eq!(names(&declared.load().unwrap().languages), ["b", "a", "c"]);
        declared.order = Some(order(&["a", "c", "b"]));
        assert_eq!(names(&declared.load().unwrap().languages), ["a", "c", "b"]);
    }
}
