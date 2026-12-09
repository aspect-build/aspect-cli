//! `ctx.aspect.generate`: the Rust entry point of the `aspect generate` task.
//!
//! It loads the generate languages the run's modules declare with
//! `use_generate_language` (see
//! [`crate::engine::store::Env::generate_languages`]), in run order: the root
//! `MODULE.aspect`'s `generate_language_order`, or declaration order without
//! one ([`crate::module::Mod::generate_languages`]), and runs orion-core's
//! pipeline with them over the repository, from the process's working
//! directory: the AXL driver `fix_update` of `@aspect//generate/driver.axl`,
//! or a driver of the repository's own. BUILD files format with the AXL
//! formatting profile the task passes, converted once before the run, unless
//! the root BUILD file pins a builtin one. The run's output comes back to the
//! task, which prints it.
//! `run` starts listing the repository ([`orion_core::Prefetch`]) before it
//! loads the extensions, so the two overlap.
//!
//! Extraction results are cached per checkout (see [`extract_cache`]): in
//! memory for every run in the process, and on disk across processes.
//!
//! With `ASPECT_GENERATE_TIMINGS` set, the run's stderr ends with how long loading the
//! extensions, each stage and the callbacks took ([`orion_axl::timing`]).
//!
//! An error over a language no used module declares, in the root's
//! `generate_language_order` or `--lang`, names the root dependency that
//! declares it and the `auto_use_generate_languages` flag it lacks
//! ([`unused_dependency_hints`]).
//!
//! `ctx.aspect.generate.setup` migrates a repository's Gazelle target once
//! ([`orion_core::gazelle::migrate`]), for `aspect setup generate`, setting
//! that flag on the dependency that declares a language the target runs
//! ([`auto_use_deps`]) and adding a dependency on the running CLI's release
//! for a built-in language the target runs that no module declares
//! ([`add_release_deps`], [`release`]), and
//! `ctx.aspect.generate.languages` lists the languages in run order, for
//! `aspect generate --mode=languages`.
//!
//! `ctx.aspect.generate.watch` sets up a watch session ([`GenerateWatch`], an
//! [`orion_core::Watch`]) instead: the task calls its `cycle` after each
//! settled batch of file changes, and each cycle redoes only what the
//! changes reach, keeping the languages, the caches and the previous
//! results warm between cycles; its `rescan` catches up with changes the
//! watcher did not report ([`orion_core::Watch::rescan`]).

use allocative::Allocative;
use derive_more::Display;
use starlark::environment::{GlobalsBuilder, Methods, MethodsBuilder, MethodsStatic};
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::list::UnpackList;
use starlark::values::starlark_value_as_type::StarlarkValueAsType;
use starlark::values::structs::AllocStruct;
use starlark::values::{self, NoSerialize, ProvidesStaticType, starlark_value};

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use starlark::StarlarkResultExt;
use starlark::values::{Heap, Trace, ValueLike};

use orion_core::{Index, Loaded, Mode, Options, Recursive};
use orion_extract::Cache;

use crate::engine::store::Env;
use crate::module::{
    AXL_MODULE_FILE, AXL_ROOT_MODULE_NAME, AutoUse, Dep, Mod, ModEvaluator, UseKind,
};

mod release;

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<aspect.Generate>")]
pub struct Generate {}

starlark_simple_value!(Generate);

#[starlark_value(type = "aspect.Generate")]
impl<'v> values::StarlarkValue<'v> for Generate {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("generate_methods", generate_methods);
        Some(RES.methods())
    }
}

/// The languages `declared` declares, loaded and in run order
/// ([`orion_axl::Declarations::load`]). Fails as that fails, and when
/// `lang` names a language none of them is. An error over a name no used
/// module declares, in `generate_language_order` or `lang`, ends with how
/// to use the root dependency that declares it
/// ([`unused_dependency_hints`]); `root_dir` holds the root
/// `MODULE.aspect`.
fn load_declared(
    declared: &orion_axl::Declarations,
    lang: &[String],
    root_dir: &Path,
) -> anyhow::Result<orion_axl::Extensions> {
    let loaded = declared.load().and_then(|extensions| {
        let configured: Vec<&str> = extensions
            .languages
            .iter()
            .map(|l| l.spec.name.as_str())
            .collect();
        if let Some(name) = lang.iter().find(|n| !configured.contains(&n.as_str())) {
            anyhow::bail!(
                "--lang={name}: no configured generate language is named `{name}` (configured: {})",
                if configured.is_empty() {
                    "none".to_owned()
                } else {
                    configured.join(", ")
                }
            );
        }
        Ok(extensions)
    });
    loaded.map_err(|e| {
        let Ok(used) = orion_axl::load(&declared.refs) else {
            return e;
        };
        let used: Vec<&str> = used
            .languages
            .iter()
            .map(|l| l.spec.name.as_str())
            .collect();
        let mut unknown: Vec<&str> = Vec::new();
        for name in declared.order.iter().flatten().chain(lang) {
            if !used.contains(&name.as_str()) && !unknown.contains(&name.as_str()) {
                unknown.push(name);
            }
        }
        match unused_dependency_hints(declared, &unknown, root_dir) {
            hints if hints.is_empty() => e,
            hints => anyhow::anyhow!("{e:#} {}", hints.join(" ")),
        }
    })
}

/// For each language of `names` that a root dependency declares whose
/// languages the root does not use ([`unused_dep_languages`]), a sentence
/// naming that dependency and the flag that uses them; nothing for a name
/// none of them declares, so a hint is never a guess. Only a failure calls
/// it, since it reads those dependencies' files.
fn unused_dependency_hints(
    declared: &orion_axl::Declarations,
    names: &[&str],
    root_dir: &Path,
) -> Vec<String> {
    if names.is_empty() {
        return Vec::new();
    }
    unused_dep_languages(declared, root_dir)
        .into_iter()
        .filter_map(|u| {
            let declares: Vec<&str> = u
                .names
                .iter()
                .map(String::as_str)
                .filter(|n| names.contains(n))
                .collect();
            (!declares.is_empty()).then(|| {
                format!(
                    "Module `{}` declares {}, but the root does not use its generate languages: set auto_use_generate_languages = True on its dependency in the root MODULE.aspect.",
                    u.dep.module,
                    declares.join(", ")
                )
            })
        })
        .collect()
}

/// A root dependency whose generate languages the root does not use, with
/// the files and names of those it declares (see [`unused_dep_languages`]).
struct UnusedLanguages {
    dep: orion_axl::UnusedDep,
    refs: Vec<orion_axl::ExtensionRef>,
    names: Vec<String>,
}

/// Each of `declared`'s root dependencies whose generate languages the root
/// does not use ([`orion_axl::Declarations::unused_deps`]), with the
/// languages it declares, in declaration order. Reads their `MODULE.aspect`
/// files (`root_dir` holds the root's) and loads the languages they declare,
/// which a run does not; a dependency whose files do not load is left out.
fn unused_dep_languages(
    declared: &orion_axl::Declarations,
    root_dir: &Path,
) -> Vec<UnusedLanguages> {
    let evaluator = ModEvaluator::new(root_dir.to_path_buf());
    declared
        .unused_deps
        .iter()
        .filter_map(|dep| {
            let (refs, names) = module_languages(&evaluator, &dep.module, &dep.root).ok()?;
            Some(UnusedLanguages {
                dep: dep.clone(),
                refs,
                names,
            })
        })
        .collect()
}

/// The generate languages the module `module` at `root` declares: a ref
/// per `use_generate_language` of its `MODULE.aspect`, which `evaluator`
/// evaluates, and the names of the languages they load. Fails when the file
/// does not evaluate or a language does not load.
fn module_languages(
    evaluator: &ModEvaluator,
    module: &str,
    root: &Path,
) -> anyhow::Result<(Vec<orion_axl::ExtensionRef>, Vec<String>)> {
    let r#mod = evaluator.evaluate(module.to_owned(), root.to_path_buf())?;
    let refs: Vec<orion_axl::ExtensionRef> = r#mod
        .uses(UseKind::GenerateLanguage)
        .map(|u| orion_axl::ExtensionRef {
            module: module.to_owned(),
            root: root.to_path_buf(),
            file: PathBuf::from(&u.label),
            symbols: u.symbols.clone(),
        })
        .collect();
    let names = orion_axl::load(&refs)?
        .languages
        .into_iter()
        .map(|l| l.spec.name)
        .collect();
    Ok((refs, names))
}

/// The driver `driver` names: `fix_update` of `@aspect//generate/driver.axl` when it
/// is empty, else `"<file>.axl:<function>"`, a file relative to the
/// repository root `root`, whose loads reach `@aspect//generate/` and the repository's
/// files.
fn driver(root: &Path, driver: &str) -> anyhow::Result<orion_axl::Driver> {
    if driver.is_empty() {
        return Ok(orion_axl::Driver::Default);
    }
    match driver.rsplit_once(':') {
        Some((file, symbol)) if file.ends_with(".axl") && !symbol.is_empty() => {
            Ok(orion_axl::Driver::File {
                root: root.to_path_buf(),
                file: PathBuf::from(file),
                symbol: symbol.to_owned(),
            })
        }
        _ => anyhow::bail!(
            "driver {driver:?}: name a function of a .axl file in the repository, as \"tools/generate.axl:run\""
        ),
    }
}

/// The extraction cache of the checkout at `root`, one per checkout for the
/// whole process: saved in `${ASPECT_CLI_CACHE}/generate/extract/<sha256 of
/// root>` when that variable is set and non-empty, as the CLI's other caches
/// are, else under `${cache_dir()}/aspect/generate/extract`; in memory only on a
/// machine with no cache directory.
fn extract_cache(root: &Path) -> Arc<Cache> {
    static CACHES: OnceLock<Mutex<HashMap<PathBuf, Arc<Cache>>>> = OnceLock::new();
    let mut caches = CACHES.get_or_init(Default::default).lock().unwrap();
    caches
        .entry(root.to_path_buf())
        .or_insert_with(|| {
            let base = match std::env::var("ASPECT_CLI_CACHE") {
                Ok(val) if !val.is_empty() => Some(PathBuf::from(val).join("generate")),
                _ => dirs::cache_dir().map(|d| d.join("aspect").join("generate")),
            };
            Arc::new(match base {
                Some(base) => Cache::open(
                    &base
                        .join("extract")
                        .join(sha256::digest(root.as_os_str().as_bytes())),
                ),
                None => Cache::in_memory(),
            })
        })
        .clone()
}

/// The task's flags a run takes.
struct Flags<'a> {
    mode: &'a str,
    index: &'a str,
    recursive: &'a str,
    lang: Vec<String>,
    strict: bool,
    fix: bool,
    gitignore: bool,
    dirs: Vec<String>,
    driver: &'a str,
}

/// The options of a run over the repository of `env`, from the process's
/// working directory, with the checkout's extraction cache, formatting with
/// `format_profile` when given.
fn options<'v>(
    env: &Env,
    flags: Flags<'_>,
    format_profile: Option<values::Value<'v>>,
    heap: Heap<'v>,
) -> anyhow::Result<Options> {
    let profile = format_profile
        .map(|p| bazel_starlark_profile::profile_from_value(p, heap))
        .transpose()?;
    let options = Options {
        mode: Mode::parse(flags.mode)?,
        index: Index::parse(flags.index)?,
        recursive: Recursive::parse(flags.recursive)?,
        langs: flags.lang,
        strict: flags.strict,
        fix: flags.fix,
        gitignore: flags.gitignore,
        inherit_git_env: true,
        dirs: flags.dirs,
        work_dir: orion_core::config::go_getwd(
            std::env::var_os("PWD").as_deref(),
            &std::env::current_dir()?,
        ),
        repo_root: Some(env.bazel_root_dir.clone()),
        extract_cache: Some(extract_cache(&env.bazel_root_dir)),
        driver: self::driver(&env.bazel_root_dir, flags.driver)?,
        ..Options::default()
    };
    Ok(match profile {
        Some(profile) => Options { profile, ..options },
        None => options,
    })
}

/// A watch session: `aspect.GenerateWatch`, from `ctx.aspect.generate.watch`.
#[derive(Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<aspect.GenerateWatch>")]
pub struct GenerateWatch {
    #[allocative(skip)]
    inner: RefCell<orion_core::Watch>,
    /// What extension files printed while loading, until a cycle reports it.
    #[allocative(skip)]
    prints: Arc<Mutex<Vec<String>>>,
}

impl std::fmt::Debug for GenerateWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<aspect.GenerateWatch>")
    }
}

impl<'v> values::AllocValue<'v> for GenerateWatch {
    fn alloc_value(self, heap: Heap<'v>) -> values::Value<'v> {
        heap.alloc_complex_no_freeze(self)
    }
}

#[starlark_value(type = "aspect.GenerateWatch")]
impl<'v> values::StarlarkValue<'v> for GenerateWatch {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("generate_watch_methods", generate_watch_methods);
        Some(RES.methods())
    }
}

/// Loads the languages `declared`, in run order, as [`load_declared`] does,
/// adding what the files printed to `prints`.
fn load_languages(
    declared: &orion_axl::Declarations,
    lang: &[String],
    root_dir: &Path,
    prints: &Mutex<Vec<String>>,
) -> anyhow::Result<Loaded> {
    let extensions = load_declared(declared, lang, root_dir)?;
    prints.lock().unwrap().extend(extensions.prints);
    Ok(Loaded {
        specs: extensions.languages.into_iter().map(|l| l.spec).collect(),
        files: extensions.files,
    })
}

/// A cycle as AXL sees it: see `cycle` of `aspect.GenerateWatch`.
fn alloc_cycle<'v>(w: &GenerateWatch, c: orion_core::Cycle, heap: Heap<'v>) -> values::Value<'v> {
    let mut stderr = String::new();
    for line in std::mem::take(&mut *w.prints.lock().unwrap()) {
        stderr.push_str(&line);
        stderr.push('\n');
    }
    stderr.push_str(&c.output.stderr);
    let strings = |v: Vec<String>| heap.alloc(values::list::AllocList(v));
    heap.alloc(AllocStruct([
        ("ran", heap.alloc(c.ran)),
        ("own", heap.alloc(c.own)),
        ("exit_code", heap.alloc(c.output.exit_code)),
        (
            "stdout",
            heap.alloc(String::from_utf8_lossy(&c.output.stdout).into_owned()),
        ),
        ("stderr", heap.alloc(stderr)),
        ("updated", heap.alloc(c.updated as i32)),
        ("regenerated", strings(c.regenerated)),
        ("written", strings(c.written)),
        ("millis", heap.alloc(c.elapsed.as_millis() as i32)),
    ]))
}

#[starlark_module]
fn generate_watch_methods(registry: &mut MethodsBuilder) {
    /// Run a cycle after the paths in `changed` changed, relative to the
    /// repository root or absolute; `rescan` says the watcher lost track of
    /// what changed. The first cycle is a full run. Returns a struct with
    /// the run's `exit_code`, `stdout` and `stderr`, as a fresh run on the
    /// same tree gives them; `ran` (False when every change was a file the
    /// session wrote, read back already); `own` (whether every change was a
    /// file the session wrote); `updated`, how many directories the run
    /// updates; `regenerated` and `written`, the directories generated again
    /// and the files written, relative to the root; and `millis`.
    fn cycle<'v>(
        this: values::Value<'v>,
        #[starlark(require = named, default = UnpackList::default())] changed: UnpackList<String>,
        #[starlark(require = named, default = false)] rescan: bool,
        heap: Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let w = this
            .downcast_ref_err::<GenerateWatch>()
            .into_anyhow_result()?;
        let paths: Vec<PathBuf> = changed.items.iter().map(PathBuf::from).collect();
        let c = w.inner.borrow_mut().cycle(&paths, rescan);
        Ok(alloc_cycle(w, c, heap))
    }

    /// Catch up with changes the watcher did not report: look, without
    /// reading any file, for the paths of the listed directories whose
    /// status changed since the session last looked at the whole tree, and
    /// run a cycle with them. Returns that cycle, as `cycle` does, or None
    /// when nothing changed (or no cycle has run yet), having run nothing.
    fn rescan<'v>(this: values::Value<'v>, heap: Heap<'v>) -> anyhow::Result<values::Value<'v>> {
        let w = this
            .downcast_ref_err::<GenerateWatch>()
            .into_anyhow_result()?;
        let c = w.inner.borrow_mut().rescan();
        Ok(match c {
            Some(c) => alloc_cycle(w, c, heap),
            None => values::Value::new_none(),
        })
    }
}

#[starlark_module]
fn generate_methods(registry: &mut MethodsBuilder) {
    /// Generate and update BUILD files with the configured generate languages.
    /// `driver`, `"<file>.axl:<function>"` with the file relative to the
    /// repository root, names an AXL driver that composes the run's stages
    /// (a `generate.Run`) in place of `fix_update` of `@aspect//generate/driver.axl`.
    /// With `gitignore` (the default), what `.gitignore` files match is left
    /// out, other than the files git tracks, as `.bazelignore` and
    /// `REPO.bazel`'s `ignore_directories` always leave theirs out. `format_profile` is the `Profile` (from
    /// `@aspect//starlark_format/profile.axl`) BUILD files format with;
    /// without it, buildtools 2eb4fccefb52's, the Gazelle v2 reference's. A
    /// root BUILD file's `# aspect:format_profile <name>` directive replaces
    /// either with that builtin profile.
    /// Returns a struct with the run's `exit_code`, `stdout` (files printed,
    /// diffs) and `stderr` (messages). Fails when an extension does not load,
    /// `lang` names a language none declares, `driver` names no function or
    /// the profile does not check.
    fn run<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named)] mode: &str,
        #[starlark(require = named)] index: &str,
        #[starlark(require = named)] recursive: &str,
        #[starlark(require = named, default = UnpackList::default())] lang: UnpackList<String>,
        #[starlark(require = named, default = false)] strict: bool,
        #[starlark(require = named, default = false)] fix: bool,
        #[starlark(require = named, default = true)] gitignore: bool,
        #[starlark(require = named, default = UnpackList::default())] dirs: UnpackList<String>,
        #[starlark(require = named, default = "")] driver: &str,
        #[starlark(require = named)] format_profile: Option<values::Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::Value<'v>> {
        let env = Env::from_eval(eval)?;
        let mut options = options(
            env,
            Flags {
                mode,
                index,
                recursive,
                lang: lang.items.clone(),
                strict,
                fix,
                gitignore,
                dirs: dirs.items,
                driver,
            },
            format_profile,
            eval.heap(),
        )?;
        options.prefetch = Some(orion_core::Prefetch::start(&options));
        let loading = orion_axl::timing::stage("load");
        let extensions = load_declared(&env.generate_languages, &lang.items, &env.aspect_root_dir)?;
        drop(loading);
        let specs: Vec<orion_axl::LanguageSpec> =
            extensions.languages.into_iter().map(|l| l.spec).collect();
        let out = orion_core::run(&specs, &options);
        let heap = eval.heap();
        let mut stderr = String::new();
        for line in extensions.prints {
            stderr.push_str(&line);
            stderr.push('\n');
        }
        stderr.push_str(&out.stderr);
        if let Some(report) = orion_axl::timing::report() {
            stderr.push_str(&report);
        }
        Ok(heap.alloc(AllocStruct([
            ("exit_code", heap.alloc(out.exit_code)),
            (
                "stdout",
                heap.alloc(String::from_utf8_lossy(&out.stdout).into_owned()),
            ),
            ("stderr", heap.alloc(stderr)),
        ])))
    }

    /// Migrate the Gazelle target `target` (an absolute label, such as
    /// `//:gazelle`) of the repository to `aspect generate`: the `# aspect:`
    /// directives that replace its arguments go into the root BUILD file the
    /// target reads under its `-build_file_name` (see
    /// [`orion_core::gazelle::root_build_file`]), created when there is none,
    /// formatted as the file was, but for those it has already and those of
    /// a key the root sets already, whose value wins in Gazelle (see
    /// [`orion_core::gazelle::not_overridden_by_root`]); and
    /// a `generate_language_order` call that runs the languages in the
    /// target's order into the root `MODULE.aspect`, replacing one that
    /// differs (see [`language_order`]). A language the target runs that
    /// only a root dependency without `auto_use_generate_languages` declares
    /// is used by setting that flag on the dependency's call in the root
    /// `MODULE.aspect`, and the order counts its languages (see
    /// [`auto_use_deps`]). A language the target runs that no module
    /// declares is added from the generate languages built into the CLI: a
    /// dependency on its folder of the running CLI's release, appended to
    /// the root `MODULE.aspect`, whose languages the order counts (see
    /// [`add_release_deps`]). Nothing is written when anything
    /// stands in the way: an argument with no equivalent (an extension label
    /// setup cannot follow to a file of this repository among them),
    /// languages the target runs that no module in use declares and setup
    /// cannot use or add exactly so, or aspect-gazelle
    /// orion extension files it runs (an `aspect_gazelle` rule's
    /// `extensions`, or another rule's `ORION_EXTENSIONS` in its `env`) that
    /// no module in use declares a language from. A language a module
    /// declares from one of those files, as its port in place, counts as one
    /// the target runs, in the order of those files, at the place of
    /// aspect-gazelle's extension host `orion` among the target's languages,
    /// or after them when it does not list it, as aspect-gazelle runs them;
    /// a port at another path does not. Returns a struct with `problems`
    /// (what stood in the way), `notes` (configured languages the target
    /// does not run, left out while an extension file is undeclared or
    /// setup cannot tell all the target runs (see
    /// [`orion_core::gazelle::Migration::incomplete`]), since one of them may
    /// be what it runs, and where `aspect generate`
    /// behaves otherwise than the target's generator, and the directives
    /// left out for the root's own), `directives` (the `key value` strings
    /// setup adds to the root BUILD file), `build_file` (that file's path
    /// relative to the root, or None when setup migrates no directive to
    /// it), `order` (the language names of the call), `order_written`
    /// (`MODULE.aspect`, or None when it had that call already),
    /// `auto_used` (each dependency setup sets `auto_use_generate_languages`
    /// on, a struct with its `dependency` name and the `languages` that
    /// adds, when there are no `problems`), `added` (each dependency setup
    /// adds, a struct with its `dependency` name, the `tag` of the release
    /// it comes from and the `languages` it adds, when there are no
    /// `problems`) and `flags` (the `aspect generate` flags and directories
    /// that replace the rest).
    /// Fails, and
    /// writes nothing, with an error that ends saying so (see
    /// [`nothing_written`]), when the target is no Gazelle rule setup reads, its
    /// rule or the languages it runs cannot be read (see
    /// [`orion_core::gazelle::migrate`]), an extension does not load, the
    /// root BUILD file, a `directive_file` it names or `MODULE.aspect` cannot
    /// be read or does not parse, `MODULE.aspect` does not load (a task
    /// changed it after the CLI loaded it), a directive's key is not one of
    /// [`orion_core::gazelle::ROOT_DIRECTIVES`], or either file cannot be
    /// opened for writing; fails too when writing one
    /// fails, saying what was written (see [`write_all`]). A cancelled
    /// download ends the task as any cancelled call does.
    fn setup<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named)] target: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::Value<'v>> {
        let env = Env::from_eval(eval).map_err(nothing_written)?;
        let s = plan_setup(env, target).map_err(|e| {
            if crate::engine::error::is_exit(&e) {
                e
            } else {
                nothing_written(e)
            }
        })?;
        write_all(&s.writes)?;
        let heap = eval.heap();
        let strings = |v: Vec<String>| heap.alloc(values::list::AllocList(v));
        Ok(heap.alloc(AllocStruct([
            ("problems", strings(s.problems)),
            ("notes", strings(s.notes)),
            ("directives", strings(s.directives)),
            (
                "build_file",
                match s.build_file {
                    Some(f) => heap.alloc(f),
                    None => values::Value::new_none(),
                },
            ),
            ("order", strings(s.order)),
            (
                "order_written",
                match s.order_written {
                    Some(w) => heap.alloc(w),
                    None => values::Value::new_none(),
                },
            ),
            (
                "auto_used",
                heap.alloc(values::list::AllocList(s.auto_used.into_iter().map(
                    |(dependency, languages)| {
                        heap.alloc(AllocStruct([
                            ("dependency", heap.alloc(dependency)),
                            ("languages", strings(languages)),
                        ]))
                    },
                ))),
            ),
            (
                "added",
                heap.alloc(values::list::AllocList(s.added.into_iter().map(
                    |(dependency, tag, languages)| {
                        heap.alloc(AllocStruct([
                            ("dependency", heap.alloc(dependency)),
                            ("tag", heap.alloc(tag)),
                            ("languages", strings(languages)),
                        ]))
                    },
                ))),
            ),
            ("flags", strings(s.flags)),
        ])))
    }

    /// The languages a run would run, in run order: every configured one,
    /// or those `lang` names. Returns a struct with `languages`, each a
    /// struct with the language's `name`, the `module` that declares it and
    /// the `file` it comes from, relative to that module's root; and
    /// `explicit`, whether the root `MODULE.aspect`'s `generate_language_order`
    /// gives the order, rather than declaration order. Fails as `run` fails
    /// before it runs.
    fn languages<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = UnpackList::default())] lang: UnpackList<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::Value<'v>> {
        let env = Env::from_eval(eval)?;
        let loaded =
            load_declared(&env.generate_languages, &lang.items, &env.aspect_root_dir)?.languages;
        let heap = eval.heap();
        let languages: Vec<values::Value<'v>> = loaded
            .into_iter()
            .filter(|l| lang.items.is_empty() || lang.items.contains(&l.spec.name))
            .map(|l| {
                heap.alloc(AllocStruct([
                    ("name", heap.alloc(l.spec.name)),
                    ("module", heap.alloc(l.module)),
                    ("file", heap.alloc(l.file.to_string_lossy().into_owned())),
                ]))
            })
            .collect();
        Ok(heap.alloc(AllocStruct([
            ("languages", heap.alloc(values::list::AllocList(languages))),
            (
                "explicit",
                heap.alloc(env.generate_languages.order.is_some()),
            ),
        ])))
    }

    /// Set up a watch session that runs as `run` does, with the same
    /// arguments, once per `cycle` (see `aspect.GenerateWatch`). The languages
    /// load now, and again when a cycle changes a `MODULE.aspect` or a file
    /// they were loaded from. Fails as `run` fails before it runs.
    fn watch<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named)] mode: &str,
        #[starlark(require = named)] index: &str,
        #[starlark(require = named)] recursive: &str,
        #[starlark(require = named, default = UnpackList::default())] lang: UnpackList<String>,
        #[starlark(require = named, default = false)] strict: bool,
        #[starlark(require = named, default = false)] fix: bool,
        #[starlark(require = named, default = true)] gitignore: bool,
        #[starlark(require = named, default = UnpackList::default())] dirs: UnpackList<String>,
        #[starlark(require = named, default = "")] driver: &str,
        #[starlark(require = named)] format_profile: Option<values::Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<GenerateWatch> {
        let env = Env::from_eval(eval)?;
        let declared: orion_axl::Declarations = (*env.generate_languages).clone();
        let prints = Arc::new(Mutex::new(Vec::new()));
        let started = std::time::SystemTime::now();
        let root_dir = env.aspect_root_dir.clone();
        let mut first = Some(load_languages(&declared, &lang.items, &root_dir, &prints)?);
        let options = options(
            env,
            Flags {
                mode,
                index,
                recursive,
                lang: lang.items.clone(),
                strict,
                fix,
                gitignore,
                dirs: dirs.items,
                driver,
            },
            format_profile,
            eval.heap(),
        )?;
        let langs = lang.items;
        let loading = prints.clone();
        let load: orion_core::Load = Box::new(move || {
            if let Some(loaded) = first.take() {
                return Ok(loaded);
            }
            load_languages(&declared, &langs, &root_dir, &loading).map_err(|e| orion_core::Output {
                exit_code: 1,
                stdout: Vec::new(),
                stderr: format!("{e:#}\n"),
                failure_codes: [orion_core::failure::LOAD.to_owned()].into(),
                diagnostics: vec![orion_core::failure::Diagnostic {
                    level: orion_core::failure::Level::Error,
                    code: orion_core::failure::LOAD.to_owned(),
                    subject: None,
                }],
            })
        });
        Ok(GenerateWatch {
            inner: RefCell::new(orion_core::Watch::new(load, options).started_at(started)),
            prints,
        })
    }
}

#[starlark_module]
fn register_types(globals: &mut GlobalsBuilder) {
    const Generate: StarlarkValueAsType<Generate> = StarlarkValueAsType::new();
    const GenerateWatch: StarlarkValueAsType<GenerateWatch> = StarlarkValueAsType::new();
}

pub fn register_globals(globals: &mut GlobalsBuilder) {
    register_types(globals);
}

/// aspect-gazelle's language that runs its orion extension files: a target
/// that lists it runs them at its place, one that does not after its other
/// languages. It is no generate language; the ports of the files replace it.
const EXTENSION_HOST: &str = "orion";

/// What stands in the way when the Gazelle target `target` runs the
/// extension files `files`, from its list `from` (see
/// [`orion_core::gazelle::Migration::extension_files_from`]), that no module
/// declares, and how to fix it.
fn undeclared_files_problem(target: &str, files: &[&str], from: &str) -> String {
    let (rewrite, remove) = match files {
        [file] => (
            format!(
                "rewrite it in place and declare its languages with use_generate_language in MODULE.aspect (a port at another path does not count: move it to {file})"
            ),
            "it",
        ),
        _ => (
            "rewrite each in place and declare its languages with use_generate_language in MODULE.aspect (a port at another path does not count: move it to the path of the file it ports)".to_owned(),
            "each",
        ),
    };
    format!(
        "{target} runs {}, which no module in use declares: {rewrite}, or remove {remove} from the rule's {from}",
        files.join(", ")
    )
}

/// What `ctx.aspect.generate.setup` returns, as it names the fields, and the
/// files it writes.
struct Setup {
    problems: Vec<String>,
    notes: Vec<String>,
    directives: Vec<String>,
    build_file: Option<String>,
    order: Vec<String>,
    order_written: Option<&'static str>,
    /// Each root dependency setup sets `auto_use_generate_languages` on,
    /// with the names of the languages that adds.
    auto_used: Vec<(String, Vec<String>)>,
    /// Each dependency setup adds, with the tag of the release it comes
    /// from and the names of its languages.
    added: Vec<(String, String, Vec<String>)>,
    flags: Vec<String>,
    /// Each file to write, with its new text; none when `problems` has any.
    writes: Vec<(PathBuf, String)>,
}

/// The languages `declared` configures for the migration of a Gazelle
/// target that runs the aspect-gazelle extension files `extension_files`
/// (by [`same_file`] path): every loaded language but those of a file the
/// target runs, which are ports of it in place.
struct Configured {
    loaded: Vec<orion_axl::LoadedLanguage>,
    /// Each extension file of the target a module declares languages
    /// from, with that module and the file's path in it.
    ported: Vec<(PathBuf, String, PathBuf)>,
    /// The names of the loaded languages, but those of `ported` files.
    names: Vec<String>,
}

impl Configured {
    /// Fails when a file of `declared` does not load.
    fn of(declared: &orion_axl::Declarations, extension_files: &[PathBuf]) -> anyhow::Result<Self> {
        let ported: Vec<(PathBuf, String, PathBuf)> = declared
            .refs
            .iter()
            .map(|r| (same_file(&r.root.join(&r.file)), r))
            .filter(|(f, _)| extension_files.contains(f))
            .map(|(f, r)| (f, r.module.clone(), r.file.clone()))
            .collect();
        let loaded = orion_axl::load(&declared.refs)?.languages;
        let names = loaded
            .iter()
            .filter(|l| {
                !ported
                    .iter()
                    .any(|(_, module, file)| &l.module == module && &l.file == file)
            })
            .map(|l| l.spec.name.clone())
            .collect();
        Ok(Self {
            loaded,
            ported,
            names,
        })
    }

    /// The names of `languages`, a Gazelle target's, that are not
    /// configured, but for [`EXTENSION_HOST`].
    fn missing<'l>(&self, languages: &'l [String]) -> Vec<&'l str> {
        languages
            .iter()
            .filter(|l| *l != EXTENSION_HOST && !self.names.contains(l))
            .map(String::as_str)
            .collect()
    }
}

/// What [`auto_use_deps`] does for a Gazelle target's languages no used
/// module declares.
#[derive(Default)]
struct AutoUsed {
    /// Each dependency it sets `auto_use_generate_languages` on, with the
    /// names of its languages.
    deps: Vec<(String, Vec<String>)>,
    /// What keeps it from setting the flag where it would, which leaves
    /// `deps` empty.
    problems: Vec<String>,
    /// The target's languages that `problems` name.
    reported: Vec<String>,
}

/// Uses the languages of each root dependency that declares one of
/// `missing`, the languages the Gazelle target `target` runs that no used
/// module declares: sets `auto_use_generate_languages = True` on its call in
/// `text`, the root `MODULE.aspect` ([`with_auto_use`]), and adds its files
/// to `declared` at its place in declaration order. `loaded` are the
/// languages `declared` loads, and `root_dir` holds the root `MODULE.aspect`.
///
/// It never guesses, and does nothing to `declared` and `text` but returns
/// the problems instead, when two such dependencies declare one language,
/// when setting the flag would add a language that a module in use, or
/// another dependency it sets the flag on, declares too, or when the call
/// cannot be edited exactly, which includes an edited `MODULE.aspect` the
/// CLI would not load with that flag alone set.
fn auto_use_deps(
    target: &str,
    missing: &[&str],
    declared: &mut orion_axl::Declarations,
    loaded: &[orion_axl::LoadedLanguage],
    root_dir: &Path,
    text: &mut String,
) -> AutoUsed {
    let mut out = AutoUsed::default();
    if missing.is_empty() || declared.unused_deps.is_empty() {
        return out;
    }
    let unused = unused_dep_languages(declared, root_dir);
    let mut chosen: Vec<usize> = Vec::new();
    for &name in missing {
        let declaring: Vec<usize> = (0..unused.len())
            .filter(|&i| unused[i].names.iter().any(|n| n == name))
            .collect();
        match declaring.as_slice() {
            [] => {}
            [i] if chosen.contains(i) => {}
            [i] => chosen.push(*i),
            several => {
                let deps: Vec<String> = several
                    .iter()
                    .map(|&i| format!("`{}`", unused[i].dep.module))
                    .collect();
                out.problems.push(format!(
                    "{target} runs {name}, which the dependencies {} each declare, and the root uses the generate languages of none of them: setup does not choose one; set auto_use_generate_languages = True in the root MODULE.aspect on the one whose {name} is to run",
                    deps.join(" and ")
                ));
                out.reported.push(name.to_owned());
            }
        }
    }
    chosen.sort_unstable();
    let mut edited = text.clone();
    let mut problems = Vec::new();
    for (k, &i) in chosen.iter().enumerate() {
        let u = &unused[i];
        let runs: Vec<&str> = missing
            .iter()
            .copied()
            .filter(|m| u.names.iter().any(|n| n == m))
            .collect();
        let runs = runs.join(", ");
        for name in &u.names {
            let other = loaded
                .iter()
                .find(|l| &l.spec.name == name)
                .map(|l| l.module.as_str())
                .or_else(|| {
                    chosen[..k]
                        .iter()
                        .map(|&j| &unused[j])
                        .find(|o| o.names.contains(name))
                        .map(|o| o.dep.module.as_str())
                });
            if let Some(other) = other {
                problems.push(format!(
                    "{target} runs {runs}, which the dependency `{}` declares, but auto_use_generate_languages = True on it would add its {name}, which module `{other}` declares too: setup does not choose between them; keep one module that declares {name}",
                    u.dep.module
                ));
            }
        }
        match with_auto_use(&edited, &u.dep.module, root_dir) {
            Ok(t) => edited = t,
            Err(e) => problems.push(format!(
                "{target} runs {runs}, which the dependency `{}` declares, but {e:#}",
                u.dep.module
            )),
        }
    }
    if !problems.is_empty() || !out.problems.is_empty() {
        out.problems.extend(problems);
        for &i in &chosen {
            out.reported.extend(
                missing
                    .iter()
                    .filter(|m| unused[i].names.iter().any(|n| n == *m))
                    .map(|m| m.to_string()),
            );
        }
        return out;
    }
    let mut by_place = chosen.clone();
    by_place.sort_by_key(|&i| std::cmp::Reverse((unused[i].dep.refs_before, i)));
    for &i in &by_place {
        let at = unused[i].dep.refs_before;
        declared.refs.splice(at..at, unused[i].refs.iter().cloned());
    }
    declared
        .unused_deps
        .retain(|d| !chosen.iter().any(|&i| unused[i].dep.module == d.module));
    out.deps = chosen
        .iter()
        .map(|&i| (unused[i].dep.module.clone(), unused[i].names.clone()))
        .collect();
    *text = edited;
    out
}

/// What [`add_release_deps`] does for a Gazelle target's languages no
/// module declares.
#[derive(Default)]
struct Added {
    /// Each dependency it adds, with the tag of the release it comes from
    /// and the names of its languages.
    deps: Vec<(String, String, Vec<String>)>,
    /// What keeps it from adding them, which leaves `deps` empty.
    problems: Vec<String>,
    /// Where the added dependencies are unpacked, which their languages
    /// load from until it is dropped.
    _unpacked: Option<tempfile::TempDir>,
}

/// Adds each language of `missing`, the languages the Gazelle target
/// `target` runs that no module declares, as `(folder, language)`, from
/// the generate languages built into the CLI: appends to `text`, the root
/// `MODULE.aspect` in `env.aspect_root_dir`, which loads as `root`, an
/// `axl_archive_dep` on the language's folder of the running CLI's release
/// (`env.cli_version`;
/// [`release::Release::dep`]), in the order of `missing`, and adds its
/// files to the end of `declared`, as the end of the root `MODULE.aspect`
/// is the end of declaration order. The release's archive is downloaded
/// once ([`release::fetch`]), and each folder unpacked as the CLI unpacks
/// the dependency, to load its languages from. `loaded` are the languages
/// `declared` loads.
///
/// It does nothing to `declared` and `text` but returns the problems
/// instead when the root declares a dependency of the name it would add
/// (one that does not provide the language), when the CLI is a development
/// build, when `ASPECT_TEST_CLI_ARCHIVES_URL` is no `http` or `https` URL
/// on this machine, when GitHub has no archive of the release, when the
/// download fails, when the release has no folder of a language, when a
/// folder does not load or does not declare its language, when it would
/// add a language a module in use, or another folder it adds, declares
/// too, or when the edited `MODULE.aspect` does not pass [`check_edit`].
/// Each problem says how to go on.
/// Fails only when the task is cancelled during the download, with the
/// task's exit, or when no directory can be made to unpack in.
fn add_release_deps(
    env: &Env,
    target: &str,
    missing: &[(&str, &str)],
    root: &Mod,
    declared: &mut orion_axl::Declarations,
    loaded: &[orion_axl::LoadedLanguage],
    text: &mut String,
) -> anyhow::Result<Added> {
    let root_dir = env.aspect_root_dir.as_path();
    let mut out = Added::default();
    if missing.is_empty() {
        return Ok(out);
    }
    let runs = |missing: &[(&str, &str)]| {
        let names: Vec<&str> = missing.iter().map(|(_, l)| *l).collect();
        format!(
            "{target} runs {}, which no module in use declares",
            names.join(", ")
        )
    };
    let by_hand = |missing: &[(&str, &str)]| {
        let them = if missing.len() == 1 { "it" } else { "them" };
        let calls: String = missing
            .iter()
            .map(|(f, _)| format!("\n    {}", release::local_dep_call(f)))
            .collect();
        format!(
            "add {them} to MODULE.aspect yourself, from a checkout of aspect-cli at <aspect-cli>:{calls}"
        )
    };
    let from = "Setup adds a generate language built into aspect from aspect-cli's GitHub release of the running aspect";
    for &(folder, language) in missing {
        let name = release::dep_name(folder);
        if root.deps.iter().any(|d| d.name() == &name) {
            out.problems.push(format!(
                "{}, but the root MODULE.aspect declares a dependency named `{name}` already, so setup cannot add aspect-cli's {language} under that name: rename that dependency, or make it provide {language}",
                runs(&[(folder, language)])
            ));
        }
    }
    if !out.problems.is_empty() {
        return Ok(out);
    }
    let fetched = env.signals.block(release::fetch(&env.cli_version))?;
    let release = match fetched {
        release::Fetched::Release(r) => r,
        release::Fetched::Unreleased => {
            out.problems.push(format!(
                "{}. {from}, but this aspect is a development build, {}, which has no release; {}",
                runs(missing),
                env.cli_version,
                by_hand(missing)
            ));
            return Ok(out);
        }
        release::Fetched::NoRelease { tags } => {
            out.problems.push(format!(
                "{}. {from}, {}, but GitHub has no archive of its tag {}, as for a development build; {}",
                runs(missing),
                env.cli_version,
                tags.join(" or "),
                by_hand(missing)
            ));
            return Ok(out);
        }
        release::Fetched::NotLocal { base } => {
            out.problems.push(format!(
                "{}. {from}, but {} is {base}, which is no http or https URL on this machine, so setup downloads nothing: that variable is for tests that serve archives on this machine; unset it",
                runs(missing),
                release::ARCHIVES_URL_VAR,
            ));
            return Ok(out);
        }
        release::Fetched::Failed { url, error } => {
            out.problems.push(format!(
                "{}. {from}, but downloading {url} failed: {error}; run it again, or {}",
                runs(missing),
                by_hand(missing)
            ));
            return Ok(out);
        }
    };
    let tag = &release.tag;
    let absent: Vec<(&str, &str)> = missing
        .iter()
        .copied()
        .filter(|(f, _)| !release.folders.contains(*f))
        .collect();
    if !absent.is_empty() {
        let folders: Vec<String> = absent
            .iter()
            .map(|(f, _)| format!("{}/{f}", release::EXTENSIONS_DIR))
            .collect();
        out.problems.push(format!(
            "{}. {from}, {tag}, but it has no {}; {}",
            runs(&absent),
            folders.join(" or "),
            by_hand(&absent)
        ));
        return Ok(out);
    }
    let unpacked = tempfile::tempdir()?;
    let evaluator = ModEvaluator::new(root_dir.to_path_buf());
    let mut adding: Vec<(
        crate::module::AxlArchiveDep,
        Vec<orion_axl::ExtensionRef>,
        Vec<String>,
    )> = Vec::new();
    let mut problems = Vec::new();
    for &(folder, language) in missing {
        let dep = release.dep(folder);
        let at = format!(
            "{}/{folder} of aspect-cli's release {tag}",
            release::EXTENSIONS_DIR
        );
        let dest = unpacked.path().join(&dep.name);
        std::fs::create_dir(&dest)?;
        let (refs, names) = match release
            .unpack(&dep, &dest)
            .map_err(anyhow::Error::from)
            .and_then(|()| module_languages(&evaluator, &dep.name, &dest))
        {
            Ok(found) => found,
            Err(e) => {
                problems.push(format!(
                    "{}, and {at} does not load: {e:#}; {}",
                    runs(&[(folder, language)]),
                    by_hand(&[(folder, language)])
                ));
                continue;
            }
        };
        if !names.iter().any(|n| n == language) {
            problems.push(format!(
                "{}, and {at} does not declare it; declare the generate language {language} in MODULE.aspect yourself",
                runs(&[(folder, language)])
            ));
        }
        for name in &names {
            let other = loaded
                .iter()
                .find(|l| &l.spec.name == name)
                .map(|l| l.module.clone())
                .or_else(|| {
                    adding
                        .iter()
                        .find(|(_, _, n)| n.contains(name))
                        .map(|(d, _, _)| d.name.clone())
                });
            if let Some(other) = other {
                problems.push(format!(
                    "{}, but {at} would add its {name}, which module `{other}` declares too: setup does not choose between them; keep one module that declares {name}",
                    runs(&[(folder, language)])
                ));
            }
        }
        adding.push((dep, refs, names));
    }
    if !problems.is_empty() {
        out.problems = problems;
        return Ok(out);
    }
    let mut edited = text.clone();
    for (dep, _, _) in &adding {
        edited = orion_core::gazelle::with_call_appended(&edited, &release::archive_dep_call(dep));
    }
    let names: Vec<&str> = adding.iter().map(|(d, _, _)| d.name.as_str()).collect();
    let edit = Edit {
        change: &format!("add {}", names.join(" and ")),
        by_hand: &format!("add {} yourself", names.join(" and ")),
    };
    let checked = check_edit(text, &edited, root_dir, &edit, |want| {
        for (dep, _, _) in &adding {
            want.add_dep(Dep::Remote(dep.clone()));
        }
    });
    if let Err(e) = checked {
        out.problems.push(format!("{}, but {e:#}", runs(missing)));
        return Ok(out);
    }
    for (dep, refs, names) in adding {
        declared.refs.extend(refs);
        out.deps.push((dep.name, tag.clone(), names));
    }
    out._unpacked = Some(unpacked);
    *text = edited;
    Ok(out)
}

/// `text`, the root `MODULE.aspect` in `root_dir`, with
/// `auto_use_generate_languages = True` set on the dependency `dep`
/// ([`orion_core::gazelle::with_auto_use_generate_languages`]) and the edit
/// checked as the CLI loads the file ([`check_auto_use_edit`]). Fails,
/// saying to set the flag by hand, when the edit cannot be made or does not
/// pass that check, so setup writes nothing.
fn with_auto_use(text: &str, dep: &str, root_dir: &Path) -> anyhow::Result<String> {
    let edited = orion_core::gazelle::with_auto_use_generate_languages(text, dep)?;
    if edited != text {
        check_auto_use_edit(text, &edited, dep, root_dir)?;
    }
    Ok(edited)
}

/// Checks `edited`, the root `MODULE.aspect` `text` in `root_dir` with
/// `auto_use_generate_languages = True` set on the dependency `dep`, as
/// [`check_edit`] does: the flag set on `dep` must be the only change.
fn check_auto_use_edit(text: &str, edited: &str, dep: &str, root_dir: &Path) -> anyhow::Result<()> {
    let flag = AutoUse::flag(UseKind::GenerateLanguage);
    let edit = Edit {
        change: &format!("set {flag} = True on it"),
        by_hand: &format!("set {flag} = True yourself"),
    };
    check_edit(text, edited, root_dir, &edit, |want| {
        for d in want.deps.iter_mut().filter(|d| d.name() == dep) {
            d.auto_use_mut().generate_languages = true;
        }
    })
}

/// An edit setup makes to the root `MODULE.aspect`, as [`check_edit`]'s
/// errors name it: what it `change`s, completing "setup cannot ...", and
/// how to make it `by_hand`.
struct Edit<'a> {
    change: &'a str,
    by_hand: &'a str,
}

/// Checks `edited`, the root `MODULE.aspect` `text` in `root_dir` after
/// `edit`, as the CLI loads it: evaluated with [`ModEvaluator`], whose
/// parser and dialect are stricter than the syntax tree the edit is made
/// on, it must declare what `text` declares once `expect` has made the
/// change to it, every dependency in full, the `use_*` calls and the run
/// order, with nothing else changed. Fails, saying what is wrong, when
/// either file does not load or the declarations differ otherwise.
fn check_edit(
    text: &str,
    edited: &str,
    root_dir: &Path,
    edit: &Edit,
    expect: impl FnOnce(&mut Mod),
) -> anyhow::Result<()> {
    let Edit { change, by_hand } = edit;
    let load = |text: &str| {
        ModEvaluator::new(root_dir.to_path_buf()).evaluate_source(
            AXL_ROOT_MODULE_NAME.to_owned(),
            root_dir.to_path_buf(),
            text.to_owned(),
        )
    };
    let mut want = load(text).map_err(|e| {
        anyhow::anyhow!(
            "the root MODULE.aspect does not load, so setup cannot {change}; fix it: {}",
            e.to_string().trim_end()
        )
    })?;
    let after = load(edited).map_err(|e| {
        anyhow::anyhow!(
            "setup's edit of the root MODULE.aspect to {change} would not load; {by_hand}. The edited file fails with {}",
            e.to_string().trim_end()
        )
    })?;
    expect(&mut want);
    if want != after {
        anyhow::bail!("setup's edit of the root MODULE.aspect would not {change} alone; {by_hand}");
    }
    Ok(())
}

/// The migration of the Gazelle target `target` under `env`, as
/// `ctx.aspect.generate.setup` describes it, up to the files to write,
/// which it leaves to [`write_all`]. A language the target runs that only a
/// root dependency without `auto_use_generate_languages` declares is used
/// by setting the flag on it ([`auto_use_deps`]), one no module declares is
/// added from the running CLI's release ([`add_release_deps`]), and the run
/// order is worked out with their languages. Fails as that says it fails
/// before it opens a file, and when the root `MODULE.aspect` does not load,
/// which the CLI loaded at start-up, so it was changed since.
fn plan_setup(env: &Env, target: &str) -> anyhow::Result<Setup> {
    let root = env.bazel_root_dir.clone();
    let m = orion_core::gazelle::migrate(&root, target)?;
    let extension_files: Vec<PathBuf> = m
        .extension_files
        .iter()
        .map(|f| same_file(&root.join(f)))
        .collect();
    let module_path = env.aspect_root_dir.join(AXL_MODULE_FILE);
    let module_text = if module_path.is_file() {
        read_text(&module_path)?
    } else {
        String::new()
    };
    let root_mod = ModEvaluator::new(env.aspect_root_dir.clone())
        .evaluate_source(
            AXL_ROOT_MODULE_NAME.to_owned(),
            env.aspect_root_dir.clone(),
            module_text.clone(),
        )
        .map_err(|e| {
            anyhow::anyhow!(
                "the root MODULE.aspect does not load; fix it: {}",
                e.to_string().trim_end()
            )
        })?;
    let mut module_new = module_text.clone();
    let mut declared: orion_axl::Declarations = (*env.generate_languages).clone();
    let mut configured = Configured::of(&declared, &extension_files)?;
    let auto_used = auto_use_deps(
        target,
        &configured.missing(&m.languages),
        &mut declared,
        &configured.loaded,
        &env.aspect_root_dir,
        &mut module_new,
    );
    if !auto_used.deps.is_empty() {
        configured = Configured::of(&declared, &extension_files)?;
    }
    let undeclared = configured.missing(&m.languages);
    let mut missing: Vec<(&str, &str)> = Vec::new();
    for (folder, language) in m.extensions.iter().zip(&m.languages) {
        if undeclared.contains(&language.as_str())
            && !auto_used.reported.contains(language)
            && !missing.iter().any(|(_, l)| l == language)
        {
            missing.push((folder, language));
        }
    }
    let from_release = add_release_deps(
        env,
        target,
        &missing,
        &root_mod,
        &mut declared,
        &configured.loaded,
        &mut module_new,
    )?;
    if !from_release.deps.is_empty() {
        configured = Configured::of(&declared, &extension_files)?;
    }
    let mut problems = m.unsupported.clone();
    problems.extend(auto_used.problems);
    problems.extend(from_release.problems);
    let Configured {
        loaded,
        ported,
        names: configured,
    } = configured;
    let mut undeclared: Vec<&str> = Vec::new();
    for (i, (f, path)) in m.extension_files.iter().zip(&extension_files).enumerate() {
        if !extension_files[..i].contains(path) && !ported.iter().any(|(p, _, _)| p == path) {
            undeclared.push(f);
        }
    }
    if !undeclared.is_empty() {
        problems.push(undeclared_files_problem(
            target,
            &undeclared,
            m.extension_files_from,
        ));
    }
    let mut ported_languages: Vec<String> = Vec::new();
    for f in &extension_files {
        for (_, module, file) in ported.iter().filter(|(p, _, _)| p == f) {
            ported_languages.extend(
                loaded
                    .iter()
                    .filter(|l| &l.module == module && &l.file == file)
                    .map(|l| l.spec.name.clone()),
            );
        }
    }
    let reference = target_order(&m.languages, &configured, ported_languages);
    let now = match &declared.order {
        Some(order) if orion_axl::in_order(loaded.clone(), order).is_ok() => order.clone(),
        _ => loaded.iter().map(|l| l.spec.name.clone()).collect(),
    };
    let order = language_order(now, &reference);
    let mut notes: Vec<String> = configured
        .iter()
        .filter(|l| {
            !m.incomplete
                && undeclared.is_empty()
                && !m.languages.contains(l)
                && l.as_str() != "visibility"
        })
        .map(|l| format!("{l} is configured but {target} does not run it; aspect generate will"))
        .collect();
    notes.extend(m.notes.iter().cloned());
    let mut writes: Vec<(PathBuf, String)> = Vec::new();
    let mut build_file = None;
    let mut order_written = None;
    let mut added = Vec::new();
    if problems.is_empty() {
        if let Some(new) = orion_core::gazelle::with_language_order(&module_new, &order)? {
            module_new = new;
            order_written = Some(AXL_MODULE_FILE);
        }
        if module_new != module_text {
            writes.push((module_path, module_new));
        }
    }
    if problems.is_empty() && !m.directives.is_empty() {
        let rel = orion_core::gazelle::root_build_file(&root, &m.directives)?;
        let path = root.join(&rel);
        let text = if path.is_file() {
            read_text(&path)?
        } else {
            String::new()
        };
        let profile = orion_core::config::pinned_profile(
            &root,
            std::slice::from_ref(&rel),
            &bazel_starlark::profiles::default_profile(),
        )
        .map_err(anyhow::Error::msg)?;
        let (kept, left_out) = orion_core::gazelle::not_overridden_by_root(
            &root,
            &rel,
            &text,
            &m.directives,
            &profile,
        )?;
        notes.extend(left_out);
        added = orion_core::gazelle::missing_directives(&rel, &text, &kept, &profile)?;
        if let Some(new) = orion_core::gazelle::with_directives(&rel, &text, &added, &profile)? {
            writes.push((path, new));
        }
        if !kept.is_empty() {
            build_file = Some(rel);
        }
    }
    let (auto_used, from_release) = if problems.is_empty() {
        (auto_used.deps, from_release.deps)
    } else {
        (Vec::new(), Vec::new())
    };
    Ok(Setup {
        problems,
        notes,
        directives: added
            .iter()
            .map(|(k, v)| format!("{k} {v}").trim_end().to_owned())
            .collect(),
        build_file,
        order,
        order_written,
        auto_used,
        added: from_release,
        flags: m.flags,
        writes,
    })
}

/// Writes each of `writes`, a file's path and its new text, in place, as
/// `aspect generate` writes BUILD files, so a file keeps its owner, group,
/// permissions, hard links, ACLs and extended attributes, and a symbolic
/// link keeps leading to its file, which takes the text. Every file is
/// opened for writing first (see [`open_for_writing`]), a missing one
/// created empty, and when one cannot be (such as a read-only file, a
/// directory, or a file in a directory where none can be made), nothing is
/// written, the files created are removed, and the error says so (see
/// [`nothing_written`]). A failure while writing, such as a full disk, is
/// handled as [`write_opened`] says.
fn write_all(writes: &[(PathBuf, String)]) -> anyhow::Result<()> {
    let mut opened = Vec::new();
    for (path, text) in writes {
        match open_for_writing(path) {
            Ok((file, created)) => opened.push(Opened {
                path,
                text,
                file,
                created,
            }),
            Err(e) => {
                remove_created(&opened);
                return Err(nothing_written(e));
            }
        }
    }
    write_opened(opened)
}

/// A file [`write_all`] opened for writing, with its path, its new text and
/// whether it was created empty for it.
struct Opened<'a> {
    path: &'a Path,
    text: &'a str,
    file: std::fs::File,
    created: bool,
}

/// Writes each of `opened` its text, truncating it first. When one fails,
/// the files created for this write and not yet written are removed, the
/// failing one among them, and the error names, after the failing file and
/// why, the files already written and, when the failing one existed, that
/// it may be cut short; when neither applies, which leaves every file as it
/// was, it ends saying nothing was written (see [`nothing_written`]).
fn write_opened(mut opened: Vec<Opened>) -> anyhow::Result<()> {
    for i in 0..opened.len() {
        let o = &mut opened[i];
        let Err(e) = o
            .file
            .set_len(0)
            .and_then(|()| o.file.write_all(o.text.as_bytes()))
        else {
            continue;
        };
        let failed = opened[i].path.display().to_string();
        let mut state = Vec::new();
        let written: Vec<String> = opened[..i]
            .iter()
            .map(|o| o.path.display().to_string())
            .collect();
        if !written.is_empty() {
            let verb = if written.len() == 1 { "was" } else { "were" };
            state.push(format!("{} {verb} already written", written.join(" and ")));
        }
        if !opened[i].created {
            state.push(format!("{failed} may be cut short"));
        }
        remove_created(&opened[i..]);
        if state.is_empty() {
            return Err(nothing_written(anyhow::anyhow!("writing {failed}: {e}")));
        }
        anyhow::bail!("writing {failed}: {e} ({})", state.join("; "));
    }
    Ok(())
}

/// Removes those of `opened` that were created for this write.
fn remove_created(opened: &[Opened]) {
    for o in opened.iter().filter(|o| o.created) {
        let _ = std::fs::remove_file(o.path);
    }
}

/// `e`, a stop of setup before it writes any file, ending with the sentence
/// that nothing was written, as setup's list of problems ends: after the
/// message's last sentence, or on a line of its own after a message of
/// several lines, such as an extension's traceback.
fn nothing_written(e: anyhow::Error) -> anyhow::Error {
    let message = format!("{e:#}");
    let message = message.trim_end();
    let stop = if message.contains('\n') {
        "\n"
    } else if message.ends_with('.') {
        " "
    } else {
        ". "
    };
    anyhow::anyhow!("{message}{stop}Nothing was written.")
}

/// `path`'s file opened for writing, as it is, or created empty when there
/// is none, with whether it was created. Fails, naming `path`, when it
/// cannot be opened or created (a directory among them), when it is a
/// symbolic link that leads to no file, which setup does not create (see
/// [`missing_link_target`]), and when it is something else that is no
/// regular file, such as a FIFO, which opening would wait on (see
/// [`open_regular`]).
fn open_for_writing(path: &Path) -> anyhow::Result<(std::fs::File, bool)> {
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(to) = missing_link_target(path) {
                anyhow::bail!(
                    "{} is a symbolic link that leads to {}, which does not exist",
                    path.display(),
                    to.display()
                );
            }
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map(|file| (file, true))
                .map_err(|e| anyhow::anyhow!("writing {}: {e}", path.display()))
        }
        Ok(m) if !m.is_file() && !m.is_dir() => {
            anyhow::bail!("{} is not a regular file", path.display())
        }
        _ => open_regular(path).map(|file| (file, false)),
    }
}

/// The regular file at `path` opened for writing. It is opened with
/// `O_NONBLOCK`, so that a FIFO or a device put there since
/// [`open_for_writing`] looked is refused rather than waited on: opening one
/// fails with `ENXIO`, or it opens and is no regular file. The flag is
/// cleared once the file is known to be regular, since POSIX leaves to the
/// file system whether a write to a regular file honours it, and a write
/// that could not finish at once would fail rather than wait. Fails, naming
/// `path`, when it is no regular file, and when it cannot be opened or the
/// flag cleared.
fn open_regular(path: &Path) -> anyhow::Result<std::fs::File> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    use std::os::unix::fs::OpenOptionsExt;
    let not_regular = || anyhow::anyhow!("{} is not a regular file", path.display());
    let failed = |e: std::io::Error| anyhow::anyhow!("writing {}: {e}", path.display());
    let file = match std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Err(e) if e.raw_os_error() == Some(libc::ENXIO) => return Err(not_regular()),
        opened => opened.map_err(failed)?,
    };
    if !file.metadata().map_err(failed)?.is_file() {
        return Err(not_regular());
    }
    fcntl(&file, FcntlArg::F_GETFL)
        .and_then(|flags| {
            let flags = OFlag::from_bits_retain(flags) - OFlag::O_NONBLOCK;
            fcntl(&file, FcntlArg::F_SETFL(flags))
        })
        .map_err(|e| failed(e.into()))?;
    Ok(file)
}

/// The path the symbolic link `path` leads to when it leads to no file: the
/// first along its chain of links that does not exist, each link's target
/// read from the directory that holds the link. None when `path` is no
/// symbolic link, or its chain does not end.
fn missing_link_target(path: &Path) -> Option<PathBuf> {
    let mut at = path.to_path_buf();
    for _ in 0..40 {
        let Ok(to) = std::fs::read_link(&at) else {
            return (at != path).then_some(at);
        };
        at = match at.parent() {
            Some(dir) => dir.join(to),
            None => to,
        };
    }
    None
}

/// The text of the file `path`. Fails, naming the file, when it cannot be
/// read or is not UTF-8.
fn read_text(path: &Path) -> anyhow::Result<String> {
    std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))
}

/// `path` with symbolic links resolved, or as written when it does not
/// resolve, so two paths of one file compare equal.
fn same_file(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

/// The order a Gazelle target runs the generate languages in, as `aspect
/// setup generate` reads it: of `languages`, the target's, those in
/// `configured`, with `ported`, the languages ported in place from its
/// aspect-gazelle orion extension files, at the first place of
/// [`EXTENSION_HOST`], or after the rest when it lists none; each once.
fn target_order(languages: &[String], configured: &[String], ported: Vec<String>) -> Vec<String> {
    let mut ported = Some(ported);
    let mut order: Vec<String> = Vec::new();
    for l in languages {
        if l == EXTENSION_HOST {
            order.extend(ported.take().into_iter().flatten());
        } else if configured.contains(l) {
            order.push(l.clone());
        }
    }
    order.extend(ported.into_iter().flatten());
    let mut seen = std::collections::HashSet::new();
    order.retain(|l| seen.insert(l.clone()));
    order
}

/// The run order `aspect setup generate` writes: `now`, the order the
/// languages run in now (the root's `generate_language_order` when it names
/// each once, declaration order otherwise), with the places of the languages
/// of `reference`, the Gazelle target's order, refilled in that order. The
/// languages the target does not run keep their places.
fn language_order(now: Vec<String>, reference: &[String]) -> Vec<String> {
    let mut next = reference.iter();
    now.into_iter()
        .map(|name| {
            if reference.contains(&name) {
                next.next()
                    .expect("one place per reference language")
                    .clone()
            } else {
                name
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// The ported extensions take the place of the first `orion` the
    /// target lists, wherever it stands, or come last without one; a
    /// language the target runs that no module in use declares is left out.
    #[test]
    fn the_ported_extensions_run_where_the_target_lists_orion() {
        let configured = names(&["go", "proto"]);
        let order =
            |languages: &[&str]| target_order(&names(languages), &configured, names(&["p1", "p2"]));
        assert_eq!(
            order(&["orion", "proto", "go"]),
            names(&["p1", "p2", "proto", "go"])
        );
        assert_eq!(
            order(&["proto", "orion", "go"]),
            names(&["proto", "p1", "p2", "go"])
        );
        assert_eq!(
            order(&["proto", "go", "orion"]),
            names(&["proto", "go", "p1", "p2"])
        );
        assert_eq!(
            order(&["proto", "go", "js"]),
            names(&["proto", "go", "p1", "p2"])
        );
        assert_eq!(
            order(&["proto", "orion", "go", "orion", "proto"]),
            names(&["proto", "p1", "p2", "go"])
        );
        assert_eq!(order(&[]), names(&["p1", "p2"]));
        assert_eq!(
            target_order(&names(&["orion", "go"]), &configured, Vec::new()),
            names(&["go"])
        );
    }

    /// The names in the directory `dir`, sorted.
    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A file that cannot be opened for writing (here a directory, which no
    /// user can write as a file) leaves every file as it was and makes none:
    /// the one made for a missing file before it is removed. The error names
    /// the file and why.
    #[test]
    fn writes_every_file_or_none() {
        let tmp = tempfile::tempdir().unwrap();
        let (existing, new, blocked) = (
            tmp.path().join("MODULE.aspect"),
            tmp.path().join("BUILD.bazel"),
            tmp.path().join("BUILD"),
        );
        std::fs::write(&existing, "old text\n").unwrap();
        std::fs::create_dir(&blocked).unwrap();
        let writes = |paths: &[&PathBuf]| -> Vec<(PathBuf, String)> {
            paths
                .iter()
                .map(|p| ((*p).clone(), "new\n".to_owned()))
                .collect()
        };
        let err = write_all(&writes(&[&existing, &new, &blocked]))
            .unwrap_err()
            .to_string();
        let cause = std::fs::OpenOptions::new()
            .write(true)
            .open(&blocked)
            .unwrap_err();
        assert_eq!(
            err,
            format!(
                "writing {}: {cause}. Nothing was written.",
                blocked.display()
            )
        );
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "old text\n");
        assert_eq!(listing(tmp.path()), ["BUILD", "MODULE.aspect"]);
        write_all(&writes(&[&existing, &new])).unwrap();
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "new\n");
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "new\n");
        assert_eq!(
            listing(tmp.path()),
            ["BUILD", "BUILD.bazel", "MODULE.aspect"]
        );
    }

    /// A file is written in place, a shorter text replacing all of a longer
    /// one: it stays the same file, so it keeps its permissions and a hard
    /// link to it sees the new text, and a symbolic link to it, here in
    /// another directory, stays one.
    #[test]
    fn a_file_is_written_in_place() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("real")).unwrap();
        let (file, hard, link) = (
            tmp.path().join("real/BUILD.bazel"),
            tmp.path().join("real/BUILD"),
            tmp.path().join("BUILD.bazel"),
        );
        std::fs::write(&file, "old text\n").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::fs::hard_link(&file, &hard).unwrap();
        std::os::unix::fs::symlink("real/BUILD.bazel", &link).unwrap();
        let before = std::fs::metadata(&file).unwrap();
        write_all(&[(link.clone(), "new\n".to_owned())]).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new\n");
        assert_eq!(std::fs::read_to_string(&hard).unwrap(), "new\n");
        let after = std::fs::metadata(&file).unwrap();
        assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
        assert_eq!(after.permissions().mode() & 0o777, 0o640);
    }

    /// A file that cannot be read, here one that is not UTF-8, fails with an
    /// error that names it.
    #[test]
    fn a_file_that_cannot_be_read_is_named() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("BUILD.bazel");
        std::fs::write(&file, b"\xff\n").unwrap();
        let cause = std::fs::read_to_string(&file).unwrap_err();
        assert_eq!(
            read_text(&file).unwrap_err().to_string(),
            format!("reading {}: {cause}", file.display())
        );
    }

    /// A write that fails partway names the files already written and says
    /// the failing file, when it existed, may be cut short; a file created
    /// for the write and not written, the failing one among them, is
    /// removed. Here a file opened only for reading stands in for one whose
    /// write fails.
    #[test]
    fn a_failed_write_says_what_was_written() {
        let tmp = tempfile::tempdir().unwrap();
        let (module, build) = (
            tmp.path().join("MODULE.aspect"),
            tmp.path().join("BUILD.bazel"),
        );
        let read_only = |path: &Path| std::fs::File::open(path).unwrap();
        let opened = |path, file, created| Opened {
            path,
            text: "new\n",
            file,
            created,
        };

        std::fs::write(&module, "old\n").unwrap();
        let cause = read_only(&module).set_len(0).unwrap_err();
        std::fs::write(&build, "").unwrap();
        let err = write_opened(vec![
            opened(&module, open_for_writing(&module).unwrap().0, false),
            opened(&build, read_only(&build), true),
        ])
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "writing {}: {} ({} was already written)",
                build.display(),
                cause,
                module.display()
            )
        );
        assert_eq!(std::fs::read_to_string(&module).unwrap(), "new\n");
        assert_eq!(listing(tmp.path()), ["MODULE.aspect"]);

        std::fs::write(&module, "old\n").unwrap();
        std::fs::write(&build, "").unwrap();
        let err = write_opened(vec![
            opened(&module, read_only(&module), false),
            opened(&build, open_for_writing(&build).unwrap().0, true),
        ])
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "writing {}: {} ({} may be cut short)",
                module.display(),
                cause,
                module.display()
            )
        );
        assert_eq!(std::fs::read_to_string(&module).unwrap(), "old\n");
        assert_eq!(listing(tmp.path()), ["MODULE.aspect"]);

        std::fs::write(&build, "").unwrap();
        let err = write_opened(vec![
            opened(&build, read_only(&build), true),
            opened(&module, open_for_writing(&module).unwrap().0, false),
        ])
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "writing {}: {}. Nothing was written.",
                build.display(),
                cause
            )
        );
        assert_eq!(std::fs::read_to_string(&module).unwrap(), "old\n");
        assert_eq!(listing(tmp.path()), ["MODULE.aspect"]);
    }

    /// Every stop of setup before a write ends saying nothing was written:
    /// after the last sentence of a one-line message, and on a line of its
    /// own after a message of several lines, such as an extension's
    /// traceback, which ends with a newline.
    #[test]
    fn nothing_written_ends_every_message() {
        let ended = |message: &str| nothing_written(anyhow::anyhow!("{message}")).to_string();
        assert_eq!(ended("no rule"), "no rule. Nothing was written.");
        assert_eq!(ended("no rule."), "no rule. Nothing was written.");
        assert_eq!(
            ended("error: bad call\n --> x.axl:2:7\n  |\n"),
            "error: bad call\n --> x.axl:2:7\n  |\nNothing was written."
        );
        assert_eq!(
            nothing_written(anyhow::anyhow!("cause").context("reading x")).to_string(),
            "reading x: cause. Nothing was written."
        );
    }

    /// A regular file is opened blocking, as a write expects, though it is
    /// opened without waiting on a FIFO.
    #[test]
    fn a_regular_file_is_written_blocking() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("BUILD.bazel");
        std::fs::write(&file, "").unwrap();
        let opened = open_regular(&file).unwrap();
        let flags = nix::fcntl::fcntl(&opened, nix::fcntl::FcntlArg::F_GETFL).unwrap();
        assert!(
            !nix::fcntl::OFlag::from_bits_retain(flags).contains(nix::fcntl::OFlag::O_NONBLOCK)
        );
    }

    /// A symbolic link that leads to no file, directly or through another
    /// link, or a FIFO, which opening for writing would wait on, stops the
    /// write with an error that says so, naming the path that does not
    /// exist as read from each link's directory, leaving every file as it
    /// was and making none.
    #[test]
    fn a_link_to_no_file_or_a_fifo_is_not_written() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("sub")).unwrap();
        let (new, link, chained, fifo) = (
            tmp.path().join("MODULE.aspect"),
            tmp.path().join("BUILD.bazel"),
            tmp.path().join("BUILD"),
            tmp.path().join("sub/BUILD"),
        );
        std::os::unix::fs::symlink("gone/BUILD.bazel", &link).unwrap();
        std::os::unix::fs::symlink("sub/next", &chained).unwrap();
        std::os::unix::fs::symlink("../gone", tmp.path().join("sub/next")).unwrap();
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let writes = |path: &PathBuf| {
            [
                (new.clone(), "new\n".to_owned()),
                (path.clone(), "new\n".to_owned()),
            ]
        };
        for (path, missing) in [
            (&link, tmp.path().join("gone/BUILD.bazel")),
            (&chained, tmp.path().join("sub/../gone")),
        ] {
            assert_eq!(
                write_all(&writes(path)).unwrap_err().to_string(),
                format!(
                    "{} is a symbolic link that leads to {}, which does not exist. Nothing was written.",
                    path.display(),
                    missing.display()
                )
            );
        }
        assert_eq!(
            write_all(&writes(&fifo)).unwrap_err().to_string(),
            format!(
                "{} is not a regular file. Nothing was written.",
                fifo.display()
            )
        );
        assert_eq!(listing(tmp.path()), ["BUILD", "BUILD.bazel", "sub"]);
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    }

    /// A FIFO put where a regular file was looked up is refused when it is
    /// opened, not waited on: with no reader, opening it fails at once, and
    /// with one, it opens and is no regular file.
    #[test]
    fn a_fifo_is_refused_when_it_is_opened() {
        use std::os::unix::fs::OpenOptionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let fifo = tmp.path().join("BUILD.bazel");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let refused = format!("{} is not a regular file", fifo.display());
        let open = |fifo: PathBuf| {
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _ = tx.send(open_regular(&fifo).map(drop).map_err(|e| e.to_string()));
            });
            rx.recv_timeout(std::time::Duration::from_secs(30))
                .expect("opening the FIFO waits")
        };
        assert_eq!(open(fifo.clone()), Err(refused.clone()));
        let _reader = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        assert_eq!(open(fifo.clone()), Err(refused));
    }

    #[test]
    fn the_targets_languages_take_its_order_and_the_rest_keep_their_places() {
        assert_eq!(
            language_order(
                names(&["ext", "other", "go", "proto"]),
                &names(&["proto", "go", "ext"])
            ),
            names(&["proto", "other", "go", "ext"])
        );
        assert_eq!(
            language_order(names(&["a", "b"]), &names(&["a", "b"])),
            names(&["a", "b"])
        );
    }

    /// An edit passes the check only when the CLI loads the edited
    /// `MODULE.aspect` with the flag set on the dependency and nothing else
    /// changed, however it is formatted: not with a doubled comma, which the
    /// syntax tree the edit is made on accepts, nor with the flag on another
    /// dependency or on none, nor with any other field of a dependency, the
    /// order of the dependencies, a `use_*` call or the run order changed.
    #[test]
    fn an_auto_use_edit_must_load_with_the_flag_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for dir in ["go", "py"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        let text = "axl_local_dep(name = \"go\", path = \"go\")\naxl_local_dep(name = \"py\", path = \"py\")\n";
        let check = |edited: &str| check_auto_use_edit(text, edited, "go", root);
        check("axl_local_dep(name = \"go\", path = \"go\", auto_use_generate_languages = True)\naxl_local_dep(name = \"py\", path = \"py\")\n").unwrap();
        check("# c\naxl_local_dep(\n    path = \"./go\",  # c\n    auto_use_generate_languages = True,\n    name = \"go\",\n)\naxl_local_dep(name = \"py\", path = \"py\")\n").unwrap();
        let doubled = "axl_local_dep(name = \"go\", path = \"go\", , auto_use_generate_languages = True)\naxl_local_dep(name = \"py\", path = \"py\")\n";
        let e = check(doubled).unwrap_err().to_string();
        assert!(
            e.starts_with("setup's edit of the root MODULE.aspect to set auto_use_generate_languages = True on it would not load; set auto_use_generate_languages = True yourself. The edited file fails with error: Parse error"),
            "{e}"
        );
        for edited in [
            "axl_local_dep(name = \"go\", path = \"go\")\naxl_local_dep(name = \"py\", path = \"py\", auto_use_generate_languages = True)\n",
            "axl_local_dep(name = \"go\", path = \"go\", auto_use_generate_languages = True, auto_use_tasks = True)\naxl_local_dep(name = \"py\", path = \"py\")\n",
            "axl_local_dep(name = \"go\", path = \"go\", auto_use_generate_languages = True)\n",
            "axl_local_dep(name = \"go\", path = \"go\")  # edited\naxl_local_dep(name = \"py\", path = \"py\")\n",
            "axl_local_dep(name = \"go\", path = \"py\", auto_use_generate_languages = True)\naxl_local_dep(name = \"py\", path = \"py\")\n",
            "axl_local_dep(name = \"py\", path = \"py\")\naxl_local_dep(name = \"go\", path = \"go\", auto_use_generate_languages = True)\n",
            "axl_local_dep(name = \"go\", path = \"go\", auto_use_generate_languages = True)\naxl_local_dep(name = \"py\", path = \"py\")\nuse_task(\"t.axl\", \"t\")\n",
            "axl_local_dep(name = \"go\", path = \"go\", auto_use_generate_languages = True)\naxl_local_dep(name = \"py\", path = \"py\")\ngenerate_language_order([])\n",
        ] {
            assert_eq!(
                check(edited).unwrap_err().to_string(),
                "setup's edit of the root MODULE.aspect would not set auto_use_generate_languages = True on it alone; set auto_use_generate_languages = True yourself",
                "{edited}"
            );
        }
        let archive = |field: &str| {
            format!(
                "axl_archive_dep(name = \"go\", urls = [\"https://x/a.tar.gz\"], strip_prefix = \"a\", dev = True, {field})\n"
            )
        };
        let integrity = "integrity = \"sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=\"";
        let text = archive(integrity);
        let flag = format!("{integrity}, auto_use_generate_languages = True");
        check_auto_use_edit(&text, &archive(&flag), "go", root).unwrap();
        for edited in [
            archive(&flag).replace("a.tar.gz", "b.tar.gz"),
            archive(&flag).replace("strip_prefix = \"a\"", "strip_prefix = \"b\""),
            archive("auto_use_generate_languages = True"),
        ] {
            assert!(
                check_auto_use_edit(&text, &edited, "go", root).is_err(),
                "{edited}"
            );
        }
    }

    /// Setting `auto_use_generate_languages` gives a root `MODULE.aspect`
    /// that the CLI loads with the flag on the dependency, or nothing: over
    /// comments in the call and after its last argument, with a trailing
    /// comma or none, on one line or several, with tabs, CRLF, a line
    /// continuation, strings holding `)` or `#`, and text that is not
    /// ASCII. Arguments that may set it, or an explicit `False`, stop it.
    #[test]
    fn auto_use_edits_load_with_the_flag_or_stop() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for dir in ["go", "py", "g)#ö"] {
            std::fs::create_dir(root.join(dir)).unwrap();
        }
        let loads = [
            "axl_local_dep(name = \"go\", path = \"go\")\n",
            "axl_local_dep(name = \"go\", path = \"go\",)\n",
            "axl_local_dep(name = \"go\", path = \"go\")  # c)\n",
            "axl_local_dep(name = \"go\", path = \"go\" # c\n)\n",
            "axl_local_dep(name = \"go\", path = \"go\" # c\n,)\n",
            "axl_local_dep(name = \"go\", # a, )\n    path = \"go\")\n",
            "axl_local_dep(\n    name = \"go\",\n    path = \"go\"\n)\n",
            "axl_local_dep(\n    name = \"go\",\n    path = \"go\",\n)\n",
            "axl_local_dep(\n    name = \"go\",\n    path = \"go\",  # c, )\n)\n",
            "axl_local_dep(\n    name = \"go\",\n    path = \"go\"  # c\n    # d\n    ,\n    # e\n)\n",
            "axl_local_dep(\n    name = \"go\",\n    path = \"go\"\n    # after\n)\n",
            "axl_local_dep(\r\n    name = \"go\",\r\n    path = \"go\"  # c\r\n)\r\n",
            "axl_local_dep(name = \"go\", path = \"go\")\r\n",
            "axl_local_dep(name = \"go\", \\\n    path = \"go\")\n",
            "axl_local_dep(\n    name = \"go\",\n    path = \"go\" \\\n)\n",
            "axl_local_dep(\n    name = \"go\",\n    path = \\\n        \"go\"\n)\n",
            "axl_local_dep(name = \"py\", path = \"g)#ö\")\naxl_local_dep(\n    name = \"go\",  # ö)\n    path = \"g)#ö\"\n)\n",
            "# héllo ✓\naxl_local_dep(name = \"go\", path = \"go\", auto_use_tasks = True)  # ✓\n",
            "axl_local_dep(name = \"go\", path = \"go\"); axl_local_dep(name = \"py\", path = \"py\")\n",
            "axl_local_dep(name = \"go\", path = \"go\", auto_use_generate_languages = True)\n",
            "axl_archive_dep(\n    name = \"go\",\n    urls = [\"https://x/a.tar.gz\"],\n    dev = True\n)\n",
        ];
        let mut failed = Vec::new();
        for text in loads {
            let edited = match with_auto_use(text, "go", root) {
                Ok(t) => t,
                Err(e) => {
                    failed.push(format!("{text:?}: {e:#}"));
                    continue;
                }
            };
            let m = ModEvaluator::new(root.to_path_buf())
                .evaluate_source(
                    AXL_ROOT_MODULE_NAME.to_owned(),
                    root.to_path_buf(),
                    edited.clone(),
                )
                .unwrap_or_else(|e| panic!("{edited:?}: {e}"));
            let flags: Vec<(String, bool)> = m
                .deps
                .iter()
                .map(|d| (d.name().clone(), d.auto_use().generate_languages))
                .collect();
            assert!(flags.contains(&("go".to_owned(), true)), "{edited:?}");
            assert!(!flags.contains(&("py".to_owned(), true)), "{edited:?}");
        }
        assert!(failed.is_empty(), "{}", failed.join("\n"));
        for text in [
            "axl_local_dep(name = \"go\", path = \"go\", **{})\n",
            "axl_local_dep(*[], name = \"go\", path = \"go\")\n",
            "axl_local_dep(name = \"go\", path = \"go\", auto_use_generate_languages = False)\n",
        ] {
            assert!(with_auto_use(text, "go", root).is_err(), "{text:?}");
        }
    }
}
