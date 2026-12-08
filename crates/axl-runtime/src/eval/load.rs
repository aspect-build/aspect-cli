use anyhow::anyhow;
use starlark::environment::{FrozenModule, Globals, Module};
use starlark::eval::{Evaluator, FileLoader};
use starlark::syntax::{AstModule, Dialect};
use starlark::values::{OwnedFrozenValue, Value, ValueLike};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::api;
use super::error::EvalError;
use super::load_path::{LoadPath, join_confined};
use super::prefetch::{Prefetch, Taken};
use crate::engine::store::Env;
use crate::engine::r#trait::FrozenTraitType;
use crate::module::Mod;

/// How many of the evaluator's periodic checks (one per thousand loop turns
/// and calls, and one as a module ends) a file being loaded gets once the
/// run is forced to end
/// ([`crate::engine::cancellation::Signals::should_unwind`]), before it is
/// cancelled: ten of them, about ten thousand loop turns and calls, far more
/// than a file's top level spends defining its tasks, so the files loaded
/// after a stop still load and register their tasks, and
/// only one whose own code runs long (a loop at its top level) is ended. A
/// blocking call at a file's top level (`sleep`) ends at once after the
/// force, as any blocking call does.
const LOAD_CHECKS_PAST_FORCE: u32 = 10;

/// State of a path in the loader's module cache.
///
/// `Loading` is set on entry to evaluation and replaced with `Loaded` on success
/// (or removed on failure). Hitting `Loading` during a recursive `load()` is
/// definitionally a cycle.
#[derive(Debug)]
enum LoadState {
    Loading,
    Loaded(FrozenModule),
}

/// Internal loader for .axl files, handling path resolution, security checks, and recursive loading.
#[derive(Debug)]
pub struct AxlLoader<'m> {
    pub(crate) env: Env,

    dialect: Dialect,
    pub(crate) globals: Globals,

    /// All modules (root + deps) discovered during MODULE.aspect expansion,
    /// looked up by name to resolve `@<name>//path` loads.
    modules: &'m [Mod],

    /// Stack of files currently being evaluated. Top is the parent of any
    /// `load()` triggered during evaluation. Used for relative-path resolution
    /// and for rendering cycle traces.
    load_stack: RefCell<Vec<PathBuf>>,

    /// Stack of modules currently in scope. Pushed by `eval_module` for the
    /// outermost call and again on every recursive `load()` (whether the
    /// target is the same module or a `@dep//` crossing).
    module_stack: RefCell<Vec<&'m Mod>>,

    /// Module cache. Doubles as the cycle detector: an entry of `Loading` means
    /// the path is mid-evaluation on the current stack.
    loaded_modules: RefCell<HashMap<PathBuf, LoadState>>,

    /// The parse-ahead running for the current phase, if any; see
    /// [`Self::with_prefetch`].
    prefetch: RefCell<Option<Arc<Prefetch<'m>>>>,
}

/// Where a `load()` resolves to: embedded `@std`/`@bazel` content, or a file
/// evaluated under a `Mod` scope.
pub(super) enum Target<'m> {
    Std(&'static str),
    Module(&'m Mod),
}

impl<'m> AxlLoader<'m> {
    pub fn new(
        cli_version: String,
        aspect_root: PathBuf,
        bazel_root: PathBuf,
        git_root: Option<PathBuf>,
        modules: &'m [Mod],
    ) -> Self {
        Self {
            env: Env::new(cli_version, aspect_root, bazel_root, git_root),
            dialect: api::dialect(),
            globals: api::get_globals().build(),
            modules,
            load_stack: RefCell::new(vec![]),
            module_stack: RefCell::new(vec![]),
            loaded_modules: RefCell::new(HashMap::new()),
            prefetch: RefCell::new(None),
        }
    }

    /// The loader, with `languages` as the generate languages the run's
    /// modules declare ([`Mod::generate_languages`]).
    pub fn with_generate_languages(mut self, languages: orion_axl::Declarations) -> Self {
        self.env.generate_languages = Arc::new(languages);
        self
    }

    /// Run `body` while files reachable from `roots` are parsed ahead of
    /// their evaluation on other threads; see [`super::prefetch`].
    pub(crate) fn with_prefetch<T>(
        &self,
        roots: Vec<(&'m Mod, PathBuf)>,
        body: impl FnOnce() -> T,
    ) -> T {
        super::prefetch::with_prefetch(self.modules, &self.dialect, roots, |prefetch| {
            let previous = self.prefetch.replace(prefetch);
            let out = body();
            *self.prefetch.borrow_mut() = previous;
            out
        })
    }

    /// The value `@<module>//<subpath>` exports as `name`, if that file has
    /// been loaded. Never loads it.
    pub(crate) fn loaded_export(
        &self,
        module: &str,
        subpath: &str,
        name: &str,
    ) -> Option<OwnedFrozenValue> {
        let dep = self.modules.iter().find(|m| m.name == module)?;
        let path = join_confined(&dep.root, Path::new(subpath)).ok()?;
        match self.loaded_modules.borrow().get(&path)? {
            LoadState::Loaded(m) => m.get(name).ok(),
            LoadState::Loading => None,
        }
    }

    /// The first trait type a loaded module exports for which `pred` holds,
    /// visiting modules in path order so the pick is deterministic.
    pub(crate) fn find_exported_trait(
        &self,
        pred: impl Fn(&FrozenTraitType) -> bool,
    ) -> Option<OwnedFrozenValue> {
        let loaded = self.loaded_modules.borrow();
        let mut modules: Vec<(&PathBuf, &FrozenModule)> = loaded
            .iter()
            .filter_map(|(path, state)| match state {
                LoadState::Loaded(m) => Some((path, m)),
                LoadState::Loading => None,
            })
            .collect();
        modules.sort_by(|a, b| a.0.cmp(b.0));
        modules.into_iter().find_map(|(_, m)| {
            m.names()
                .filter_map(|name| m.get(name.as_str()).ok())
                .find(|v| {
                    v.value()
                        .downcast_ref::<FrozenTraitType>()
                        .is_some_and(&pred)
                })
        })
    }

    /// Evaluate a `.axl` file in the given module's scope. Pushes `scope` onto
    /// the module stack for the duration so any nested relative loads resolve
    /// against `scope.root`. Callers never touch `module_stack` directly.
    pub(crate) fn eval_module(
        &self,
        scope: &'m Mod,
        path: &Path,
    ) -> Result<FrozenModule, EvalError> {
        self.module_stack.borrow_mut().push(scope);
        let result = self.eval_module_impl(path, None, false);
        self.module_stack.borrow_mut().pop();
        result
    }

    /// Evaluate an embedded `@std//` file. Std files are leaves — they don't
    /// take a `Mod` scope because they only `load("@std//…")` or `load("@dep//…")`,
    /// never relative paths.
    pub(crate) fn eval_std_module(
        &self,
        path: &Path,
        content: &'static str,
    ) -> Result<FrozenModule, EvalError> {
        self.eval_module_impl(path, Some(content), true)
    }

    fn eval_module_impl(
        &self,
        path: &Path,
        content: Option<&'static str>,
        is_std: bool,
    ) -> Result<FrozenModule, EvalError> {
        assert!(path.is_absolute());

        match self.loaded_modules.borrow().get(path) {
            Some(LoadState::Loaded(m)) => return Ok(m.clone()),
            Some(LoadState::Loading) => return Err(self.cycle_error(path)),
            None => {}
        }

        self.loaded_modules
            .borrow_mut()
            .insert(path.to_path_buf(), LoadState::Loading);
        self.load_stack.borrow_mut().push(path.to_path_buf());

        let result = self.eval_module_inner(path, content, is_std);

        self.load_stack.borrow_mut().pop();

        match result {
            Ok(frozen) => {
                self.loaded_modules
                    .borrow_mut()
                    .insert(path.to_path_buf(), LoadState::Loaded(frozen.clone()));
                Ok(frozen)
            }
            Err(e) => {
                self.loaded_modules.borrow_mut().remove(path);
                Err(e)
            }
        }
    }

    fn eval_module_inner(
        &self,
        path: &Path,
        content: Option<&'static str>,
        is_std: bool,
    ) -> Result<FrozenModule, EvalError> {
        let prefetch = self.prefetch.borrow().clone();
        let scope = self.module_stack.borrow().last().copied();
        let prefetched = match (&prefetch, scope, content) {
            (Some(prefetch), Some(scope), None) => prefetch.take(scope, path),
            _ => Taken::Absent,
        };
        let ast = match prefetched {
            Taken::Parsed(ast) => ast,
            Taken::Absent => {
                let raw = match content {
                    Some(s) => s.to_owned(),
                    None => fs::read_to_string(path)
                        .map_err(|e| anyhow::anyhow!("{}: {}", path.display(), e))?,
                };
                AstModule::parse(&path.to_string_lossy(), raw, &self.dialect)?
            }
        };
        Module::with_temp_heap(|module| {
            if is_std {
                module.set("#_is_std#", Value::new_bool(true));
            } else if scope.is_some_and(|m| m.name == crate::module::AXL_BUILTIN_MODULE_NAME) {
                module.set(
                    crate::engine::builtins::ASPECT_MARKER,
                    Value::new_bool(true),
                );
            }
            let mut eval = Evaluator::new(&module);
            eval.set_print_handler(&crate::out::TOLERANT_PRINT_HANDLER);
            eval.set_loader(self);
            eval.extra = Some(&self.env);
            // A file whose own code runs long (a loop at its top level) ends
            // with the run when it is forced to, as a body does, once it has
            // run [`LOAD_CHECKS_PAST_FORCE`] checks past the force: one that
            // loads in that, as task files do, still loads and registers.
            let signals = &self.env.signals;
            let checks_forced = std::cell::Cell::new(0u32);
            eval.set_check_cancelled(Box::new(move || {
                if !signals.should_unwind() {
                    return false;
                }
                checks_forced.set(checks_forced.get() + 1);
                checks_forced.get() > LOAD_CHECKS_PAST_FORCE
            }));
            eval.eval_module(ast, &self.globals)?;
            drop(eval);
            module
                .freeze()
                .map_err(|e| EvalError::UnknownError(anyhow!("{:?}", e)))
        })
    }

    fn cycle_error(&self, target: &Path) -> EvalError {
        let stack = self.load_stack.borrow();
        let trace = stack
            .iter()
            .map(|p| format!("- {}", p.display()))
            .collect::<Vec<_>>()
            .join("\n");
        EvalError::UnknownError(anyhow!(
            "cycle detected in load path:\n{}\n(cycles back to {:?})",
            trace,
            target
        ))
    }
}

impl<'m> FileLoader for AxlLoader<'m> {
    fn load(&self, raw: &str) -> starlark::Result<FrozenModule> {
        let load_path: LoadPath = raw.try_into()?;
        let scope = self.module_stack.borrow().last().copied();
        let (resolved_script_path, target) = {
            let load_stack = self.load_stack.borrow();
            let parent = load_stack.last().map(PathBuf::as_path);
            resolve(self.modules, &load_path, scope, parent)?
        };

        let frozen = match target {
            Target::Std(content) => self.eval_std_module(&resolved_script_path, content),
            Target::Module(scope) => self.eval_module(scope, &resolved_script_path),
        };

        frozen.map_err(|e| Into::<starlark::Error>::into(e))
    }
}

/// Resolve `load_path`, loaded from `parent` under module `scope`, to the file
/// it names and how to evaluate it. Shared by [`AxlLoader`]'s `load()` and
/// [`super::prefetch`], so the two cannot disagree about which file a
/// load means. Refuses a file of the generate engine's AXL under
/// `@aspect//generate/` ([`refuse_generate_library`]).
pub(super) fn resolve<'m>(
    modules: &'m [Mod],
    load_path: &LoadPath,
    scope: Option<&'m Mod>,
    parent: Option<&Path>,
) -> anyhow::Result<(PathBuf, Target<'m>)> {
    let (path, target) = resolve_path(modules, load_path, scope, parent)?;
    if let Target::Module(m) = &target {
        refuse_generate_library(m, &path)?;
    }
    Ok((path, target))
}

/// The directory of the builtin `@aspect//` module that holds the generate
/// engine's AXL: the API module `api.axl`, which the engine provides, and its
/// library.
const GENERATE_LIBRARY_DIR: &str = "generate";

/// Fails when `path`, a file of module `m`, is under `@aspect//generate/`:
/// those files are the generate languages' API and library, which only the
/// languages `aspect generate` runs load. Task files and `config.axl` reach
/// the engine through `ctx.aspect.generate` instead.
fn refuse_generate_library(m: &Mod, path: &Path) -> anyhow::Result<()> {
    if m.name != crate::module::AXL_BUILTIN_MODULE_NAME {
        return Ok(());
    }
    let Ok(rel) = path.strip_prefix(m.root.join(GENERATE_LIBRARY_DIR)) else {
        return Ok(());
    };
    Err(anyhow!(
        "`@aspect//{GENERATE_LIBRARY_DIR}/{}` belongs to the generate language API, which only the languages `aspect generate` runs can load; task files and config.axl reach `aspect generate` through `ctx.aspect.generate`",
        rel.display()
    ))
}

/// [`resolve`], which checks the generate library again on a path it
/// resolved relative to the loading file.
fn resolve_path<'m>(
    modules: &'m [Mod],
    load_path: &LoadPath,
    scope: Option<&'m Mod>,
    parent: Option<&Path>,
) -> anyhow::Result<(PathBuf, Target<'m>)> {
    // Only the relative arms need a caller.
    let scope = || {
        scope.ok_or_else(|| {
            anyhow!("no module on the stack — relative or subpath load with no caller scope")
        })
    };
    Ok(match load_path {
        LoadPath::ModuleSpecifier { module, subpath } if module == "std" || module == "bazel" => {
            let filename = subpath
                .to_str()
                .ok_or_else(|| anyhow!("invalid @{} path: {:?}", module, subpath))?;
            let content = crate::builtins::get(module, filename)
                .ok_or_else(|| anyhow!("'{}' does not exist in @{}", filename, module))?;
            let path = PathBuf::from(format!("/@{}/{}", module, filename));
            (path, Target::Std(content))
        }
        LoadPath::ModuleSpecifier { module, subpath } => {
            let dep = modules
                .iter()
                .find(|m| &m.name == module)
                .ok_or_else(|| anyhow!("module '{}' is not declared.", module))?;
            let path = join_confined(&dep.root, subpath)?;
            // Before the file check: `api.axl` is not a file.
            refuse_generate_library(dep, &path)?;
            if !path.is_file() {
                return Err(anyhow!(
                    "path {:?} does not exist in module `{}`.",
                    subpath,
                    module
                ));
            }
            (path, Target::Module(dep))
        }
        LoadPath::ModuleSubpath(subpath) => {
            let scope = scope()?;
            (join_confined(&scope.root, subpath)?, Target::Module(scope))
        }
        LoadPath::RelativePath(relpath) => {
            let scope = scope()?;
            let parent_script = parent.ok_or_else(|| {
                anyhow!("no script on the load stack — relative load with no caller context")
            })?;
            let parent_in_module = parent_script.strip_prefix(&scope.root).map_err(|_| {
                anyhow!(
                    "parent script {} is not within current module {}",
                    parent_script.display(),
                    scope.root.display()
                )
            })?;
            let path = if let Some(parent_dir) = parent_in_module.parent() {
                join_confined(&scope.root, &parent_dir.join(relpath))?
            } else {
                join_confined(&scope.root, relpath)?
            };
            (path, Target::Module(scope))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::Mod;

    /// Write `files` (`(name, source)`) to a temp dir and evaluate `name`
    /// from it through the loader.
    fn eval_file(files: &[(&str, &str)], name: &str) -> FrozenModule {
        let dir = tempfile::tempdir().unwrap();
        for (name, source) in files {
            fs::write(dir.path().join(name), source).unwrap();
        }
        let root = dir.path().to_path_buf();
        let modules = [Mod::new(root.clone(), "test".to_string(), root.clone())];

        let rt = tokio::runtime::Runtime::new().unwrap();
        let _guard = rt.enter();
        let loader = AxlLoader::new(
            "test".to_string(),
            root.clone(),
            root.clone(),
            None,
            &modules,
        );
        loader.eval_module(&modules[0], &root.join(name)).unwrap()
    }

    /// Evaluate `check.axl` among `files` (see [`eval_file`]) and return the
    /// repr of its `results`.
    fn results_of_check(files: &[(&str, &str)]) -> String {
        eval_file(files, "check.axl")
            .get("results")
            .unwrap()
            .value()
            .to_repr()
    }

    /// The task runtime refuses every file under `@aspect//generate/`, the
    /// generate languages' API and library, however the load names it, and
    /// only there: the rest of `@aspect//`, and a `generate/` directory of
    /// any other module, load as usual.
    #[test]
    fn task_code_cannot_load_the_generate_language_api() {
        let dir = tempfile::tempdir().unwrap();
        for f in [
            "aspect/bazel.axl",
            "aspect/generate/paths.axl",
            "root/generate/mine.axl",
        ] {
            let path = dir.path().join(f);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "X = 1\n").unwrap();
        }
        let aspect = dir.path().join("aspect");
        let root = dir.path().join("root");
        let modules = [
            Mod::new(
                root.clone(),
                crate::module::AXL_BUILTIN_MODULE_NAME.to_owned(),
                aspect.clone(),
            ),
            Mod::new(
                root.clone(),
                crate::module::AXL_ROOT_MODULE_NAME.to_owned(),
                root.clone(),
            ),
        ];
        let resolve_from = |load: &str, scope: &Mod, parent: &Path| {
            let load_path: LoadPath = load.try_into().unwrap();
            resolve(&modules, &load_path, Some(scope), Some(parent)).map(|(p, _)| p)
        };
        let config = root.join("config.axl");
        let refused = |load: &str, scope: &Mod, parent: &Path, shown: &str| {
            let err = resolve_from(load, scope, parent).unwrap_err().to_string();
            assert_eq!(
                err,
                format!(
                    "`@aspect//generate/{shown}` belongs to the generate language API, which only the languages `aspect generate` runs can load; task files and config.axl reach `aspect generate` through `ctx.aspect.generate`"
                ),
                "{load}"
            );
        };
        refused("@aspect//generate/api.axl", &modules[1], &config, "api.axl");
        refused(
            "@aspect//generate/paths.axl",
            &modules[1],
            &config,
            "paths.axl",
        );
        refused(
            "./generate/paths.axl",
            &modules[0],
            &aspect.join("bazel.axl"),
            "paths.axl",
        );
        refused(
            "generate/paths.axl",
            &modules[0],
            &aspect.join("bazel.axl"),
            "paths.axl",
        );
        assert_eq!(
            resolve_from("@aspect//bazel.axl", &modules[1], &config).unwrap(),
            aspect.join("bazel.axl")
        );
        assert_eq!(
            resolve_from("./generate/mine.axl", &modules[1], &config).unwrap(),
            root.join("generate/mine.axl")
        );
    }

    /// Freezing a module releases the compiled body of each `def` and
    /// `lambda` its code declares outside every function, and keeps the body
    /// of a nested def, which its enclosing function can instantiate later.
    #[test]
    fn freezing_releases_module_scope_bodies_and_keeps_nested_ones() {
        let files = [
            (
                "lib.axl",
                r#"
def add_one(x):
    return x + 1

twice = lambda: add_one(1) * 2

def make(n):
    def inner():
        return add_one(n)
    return inner
"#,
            ),
            (
                "user.axl",
                "load(\"./lib.axl\", \"make\")\n\nmade = make(9)\n",
            ),
        ];
        let lib = eval_file(&files, "lib.axl");
        assert_eq!(lib.def_body_released("add_one"), Some(true));
        assert_eq!(lib.def_body_released("twice"), Some(true));
        assert_eq!(lib.def_body_released("make"), Some(true));
        let user = eval_file(&files, "user.axl");
        assert_eq!(user.def_body_released("made"), Some(false));
    }

    /// Frozen modules drop the compiled body of every `def` and `lambda`
    /// declared at module scope (see the starlark patch), so each kind of
    /// function a module can declare must still run from another module once
    /// its own is frozen: one at module scope, a lambda, defs made in a
    /// top-level loop, and a nested def made after the freeze, whose body is
    /// kept, in the module that declares it and frozen into one that loads it.
    #[test]
    fn functions_run_after_their_module_is_frozen() {
        let results = results_of_check(&[
            (
                "lib.axl",
                r#"
def add_one(x):
    return x + 1

def answer():
    return add_one(41)

twice = lambda: answer() * 2

_made = []
for n in [1, 2]:
    def _k(n = n):
        return n
    _made.append(_k)

def loop_defs():
    return [f() for f in _made]

def make(n):
    def inner():
        return add_one(n)
    return inner
"#,
            ),
            (
                "user.axl",
                r#"
load("./lib.axl", "make")

made = make(9)
"#,
            ),
            (
                "check.axl",
                r#"
load("./lib.axl", "answer", "loop_defs", "make", "twice")
load("./user.axl", "made")

results = [answer(), twice(), loop_defs(), make(6)(), made()]
"#,
            ),
        ]);
        assert_eq!(results, "[42, 84, [1, 2], 7, 10]");
    }
}
