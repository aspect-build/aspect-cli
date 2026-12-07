//! `ctx.aspect.orion`: the Rust entry point of the `aspect configure` task.
//!
//! It loads the Orion extensions the run's modules declare with
//! `use_orion_language` (see [`crate::engine::store::Env::orion_extensions`])
//! and runs orion-core's pipeline with them over the repository, from the
//! process's working directory: the AXL driver `fix_update` of
//! `@orion//driver.axl`, or a driver of the repository's own. BUILD files
//! format with the AXL formatting profile the task passes, converted once
//! before the run, unless the root BUILD file pins a builtin one. The run's output comes back to the task, which prints it.
//! `run` starts listing the repository ([`orion_core::Prefetch`]) before it
//! loads the extensions, so the two overlap.
//!
//! Extraction results are cached per checkout (see [`extract_cache`]): in
//! memory for every run in the process, and on disk across processes.
//!
//! With `ORION_TIMINGS` set, the run's stderr ends with how long loading the
//! extensions, each stage and the callbacks took ([`orion_axl::timing`]).
//!
//! `ctx.aspect.orion.setup` migrates a repository's Gazelle target once
//! ([`orion_core::gazelle::migrate`]), for `aspect setup configure`.
//!
//! `ctx.aspect.orion.watch` sets up a watch session ([`OrionWatch`], an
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
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use starlark::StarlarkResultExt;
use starlark::values::{Heap, Trace, ValueLike};

use orion_core::{Index, Loaded, Mode, Options, Recursive};
use orion_extract::Cache;

use crate::engine::store::Env;

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<aspect.Orion>")]
pub struct Orion {}

starlark_simple_value!(Orion);

#[starlark_value(type = "aspect.Orion")]
impl<'v> values::StarlarkValue<'v> for Orion {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("orion_methods", orion_methods);
        Some(RES.methods())
    }
}

/// The languages to run: every configured one, or those `lang` names. Fails
/// when `lang` names one no extension declares.
fn select(
    languages: Vec<orion_axl::LoadedLanguage>,
    lang: &[String],
) -> anyhow::Result<Vec<orion_axl::LanguageSpec>> {
    let configured: Vec<&str> = languages.iter().map(|l| l.spec.name.as_str()).collect();
    for name in lang {
        if !configured.contains(&name.as_str()) {
            anyhow::bail!(
                "--lang={name}: no configured Orion language is named `{name}` (configured: {})",
                if configured.is_empty() {
                    "none".to_owned()
                } else {
                    configured.join(", ")
                }
            );
        }
    }
    Ok(languages.into_iter().map(|l| l.spec).collect())
}

/// The driver `driver` names: `fix_update` of `@orion//driver.axl` when it
/// is empty, else `"<file>.axl:<function>"`, a file relative to the
/// repository root `root`, whose loads reach `@orion//` and the repository's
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
            "driver {driver:?}: name a function of a .axl file in the repository, as \"tools/orion.axl:run\""
        ),
    }
}

/// The extraction cache of the checkout at `root`, one per checkout for the
/// whole process: saved in `${ASPECT_CLI_CACHE}/orion/extract/<sha256 of
/// root>` when that variable is set and non-empty, as the CLI's other caches
/// are, else under `${cache_dir()}/aspect/orion/extract`; in memory only on a
/// machine with no cache directory.
fn extract_cache(root: &Path) -> Arc<Cache> {
    static CACHES: OnceLock<Mutex<HashMap<PathBuf, Arc<Cache>>>> = OnceLock::new();
    let mut caches = CACHES.get_or_init(Default::default).lock().unwrap();
    caches
        .entry(root.to_path_buf())
        .or_insert_with(|| {
            let base = match std::env::var("ASPECT_CLI_CACHE") {
                Ok(val) if !val.is_empty() => Some(PathBuf::from(val).join("orion")),
                _ => dirs::cache_dir().map(|d| d.join("aspect").join("orion")),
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

/// A watch session: `aspect.OrionWatch`, from `ctx.aspect.orion.watch`.
#[derive(Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<aspect.OrionWatch>")]
pub struct OrionWatch {
    #[allocative(skip)]
    inner: RefCell<orion_core::Watch>,
    /// What extension files printed while loading, until a cycle reports it.
    #[allocative(skip)]
    prints: Arc<Mutex<Vec<String>>>,
}

impl std::fmt::Debug for OrionWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<aspect.OrionWatch>")
    }
}

impl<'v> values::AllocValue<'v> for OrionWatch {
    fn alloc_value(self, heap: Heap<'v>) -> values::Value<'v> {
        heap.alloc_complex_no_freeze(self)
    }
}

#[starlark_value(type = "aspect.OrionWatch")]
impl<'v> values::StarlarkValue<'v> for OrionWatch {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("orion_watch_methods", orion_watch_methods);
        Some(RES.methods())
    }
}

/// Loads the languages of `refs`, every one or those `lang` names, adding
/// what the files printed to `prints`.
fn load_languages(
    refs: &[orion_axl::ExtensionRef],
    lang: &[String],
    prints: &Mutex<Vec<String>>,
) -> anyhow::Result<Loaded> {
    let extensions = orion_axl::load(refs)?;
    prints.lock().unwrap().extend(extensions.prints);
    let files = extensions.files;
    Ok(Loaded {
        specs: select(extensions.languages, lang)?,
        files,
    })
}

/// A cycle as AXL sees it: see `cycle` of `aspect.OrionWatch`.
fn alloc_cycle<'v>(w: &OrionWatch, c: orion_core::Cycle, heap: Heap<'v>) -> values::Value<'v> {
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
fn orion_watch_methods(registry: &mut MethodsBuilder) {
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
        let w = this.downcast_ref_err::<OrionWatch>().into_anyhow_result()?;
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
        let w = this.downcast_ref_err::<OrionWatch>().into_anyhow_result()?;
        let c = w.inner.borrow_mut().rescan();
        Ok(match c {
            Some(c) => alloc_cycle(w, c, heap),
            None => values::Value::new_none(),
        })
    }
}

#[starlark_module]
fn orion_methods(registry: &mut MethodsBuilder) {
    /// Generate and update BUILD files with the configured Orion languages.
    /// `driver`, `"<file>.axl:<function>"` with the file relative to the
    /// repository root, names an AXL driver that composes the run's stages
    /// (an `orion.Run`) in place of `fix_update` of `@orion//driver.axl`.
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
        let extensions = orion_axl::load(&env.orion_extensions)?;
        drop(loading);
        let specs = select(extensions.languages, &lang.items)?;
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
    /// `//:gazelle`) of the repository to `aspect configure`: the `# aspect:`
    /// directives that replace its arguments go into the root BUILD file
    /// (`BUILD.bazel` is created when there is none), formatted as the file
    /// was. Nothing is written when anything stands in the way: an argument
    /// with no equivalent, or languages the target runs that no module
    /// declares or that run in another order. A language the root module
    /// declares from one of the target's aspect-gazelle orion extension files
    /// (`extensions`, or `ORION_EXTENSIONS` in its `env`), as its port in
    /// place, counts as one the target runs. Returns a struct with
    /// `problems` (what stood in the way), `notes` (configured languages the
    /// target does not run, and where `aspect configure` behaves otherwise
    /// than the target's generator), `directives` (`key value` strings), `written`
    /// (the root BUILD file's path relative to the root, or None when it
    /// had every directive) and `flags` (the `aspect configure` flags and
    /// directories that replace the rest). Fails when the target's rule
    /// cannot be read or an extension does not load.
    fn setup<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named)] target: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::Value<'v>> {
        let env = Env::from_eval(eval)?;
        let root = env.bazel_root_dir.clone();
        let m = orion_core::gazelle::migrate(&root, target)?;
        let ported: Vec<(&str, &Path)> = env
            .orion_extensions
            .iter()
            .filter(|r| {
                same_dir(&r.root, &root)
                    && m.extension_files
                        .iter()
                        .any(|f| Path::new(f) == r.file.as_path())
            })
            .map(|r| (r.module.as_str(), r.file.as_path()))
            .collect();
        let loaded = orion_axl::load(&env.orion_extensions)?.languages;
        let runs_ported = |l: &orion_axl::LoadedLanguage| {
            ported
                .iter()
                .any(|(module, file)| l.module == *module && l.file == *file)
        };
        let configured: Vec<String> = loaded
            .iter()
            .filter(|l| !runs_ported(l))
            .map(|l| l.spec.name.clone())
            .collect();
        let mut problems = m.unsupported.clone();
        let missing: Vec<&str> = m
            .languages
            .iter()
            .filter(|l| !configured.contains(l))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            problems.push(format!(
                "{target} runs {}, which no module declares: declare the Orion extensions {} in MODULE.aspect, in this order",
                missing.join(", "),
                m.extensions.join(", ")
            ));
        }
        let ours: Vec<&String> = configured
            .iter()
            .filter(|l| m.languages.contains(l))
            .collect();
        let theirs: Vec<&String> = m
            .languages
            .iter()
            .filter(|l| configured.contains(l))
            .collect();
        if ours != theirs {
            problems.push(format!(
                "languages run in module order, which is {}; {target} runs them in the order {}: reorder the declarations",
                ours.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "),
                theirs.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
            ));
        }
        let mut notes: Vec<String> = configured
            .iter()
            .filter(|l| !m.languages.contains(l) && l.as_str() != "visibility")
            .map(|l| {
                format!("{l} is configured but {target} does not run it; aspect configure will")
            })
            .collect();
        notes.extend(m.notes.iter().cloned());
        let mut written = None;
        if problems.is_empty() && !m.directives.is_empty() {
            let names = orion_core::Options::default().build_file_names;
            let rel = names
                .iter()
                .find(|n| root.join(n).is_file())
                .unwrap_or(&names[0])
                .clone();
            let path = root.join(&rel);
            let text = if path.is_file() {
                std::fs::read_to_string(&path)?
            } else {
                String::new()
            };
            let profile = orion_core::config::pinned_profile(
                &root,
                &names,
                &bazel_starlark::profiles::default_profile(),
            )
            .map_err(anyhow::Error::msg)?;
            if let Some(new) =
                orion_core::gazelle::with_directives(&rel, &text, &m.directives, &profile)?
            {
                std::fs::write(&path, new)?;
                written = Some(rel);
            }
        }
        let heap = eval.heap();
        let strings = |v: Vec<String>| heap.alloc(values::list::AllocList(v));
        Ok(heap.alloc(AllocStruct([
            ("problems", strings(problems)),
            ("notes", strings(notes)),
            (
                "directives",
                strings(
                    m.directives
                        .iter()
                        .map(|(k, v)| format!("{k} {v}"))
                        .collect(),
                ),
            ),
            (
                "written",
                match written {
                    Some(w) => heap.alloc(w),
                    None => values::Value::new_none(),
                },
            ),
            ("flags", strings(m.flags)),
        ])))
    }

    /// Set up a watch session that runs as `run` does, with the same
    /// arguments, once per `cycle` (see `aspect.OrionWatch`). The languages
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
    ) -> anyhow::Result<OrionWatch> {
        let env = Env::from_eval(eval)?;
        let refs: Vec<orion_axl::ExtensionRef> = env.orion_extensions.to_vec();
        let prints = Arc::new(Mutex::new(Vec::new()));
        let started = std::time::SystemTime::now();
        let mut first = Some(load_languages(&refs, &lang.items, &prints)?);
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
            load_languages(&refs, &langs, &loading).map_err(|e| orion_core::Output {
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
        Ok(OrionWatch {
            inner: RefCell::new(orion_core::Watch::new(load, options).started_at(started)),
            prints,
        })
    }
}

#[starlark_module]
fn register_types(globals: &mut GlobalsBuilder) {
    const Orion: StarlarkValueAsType<Orion> = StarlarkValueAsType::new();
    const OrionWatch: StarlarkValueAsType<OrionWatch> = StarlarkValueAsType::new();
}

pub fn register_globals(globals: &mut GlobalsBuilder) {
    register_types(globals);
}

/// Whether `a` and `b` name the same directory, after resolving symbolic
/// links; paths that do not resolve compare as written.
fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}
