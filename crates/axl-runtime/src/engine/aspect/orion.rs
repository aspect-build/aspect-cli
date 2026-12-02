//! `ctx.aspect.orion`: the Rust entry point of the `aspect configure` task.
//!
//! It loads the Orion extensions the run's modules declare with
//! `use_orion_language` (see [`crate::engine::store::Env::orion_extensions`])
//! and runs orion-core's pipeline with them over the repository, from the
//! process's working directory: the AXL driver `fix_update` of
//! `@orion//driver.axl`, or a driver of the repository's own. BUILD files
//! format with the AXL formatting profile the task passes, converted once
//! before the run. The run's output comes back to the task, which prints it.
//!
//! Extraction results are cached per checkout (see [`extract_cache`]): in
//! memory for every run in the process, and on disk across processes.
//!
//! With `ORION_TIMINGS` set, the run's stderr ends with how long loading the
//! extensions, each stage and the callbacks took ([`orion_axl::timing`]).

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

use std::collections::HashMap;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use orion_core::{Index, Mode, Options, Recursive};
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

#[starlark_module]
fn orion_methods(registry: &mut MethodsBuilder) {
    /// Generate and update BUILD files with the configured Orion languages.
    /// `driver`, `"<file>.axl:<function>"` with the file relative to the
    /// repository root, names an AXL driver that composes the run's stages
    /// (an `orion.Run`) in place of `fix_update` of `@orion//driver.axl`.
    /// `format_profile` is the `Profile` (from
    /// `@aspect//starlark_format/profile.axl`) BUILD files format with;
    /// without it, buildtools 2eb4fccefb52's, the Gazelle v2 reference's.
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
        #[starlark(require = named, default = UnpackList::default())] dirs: UnpackList<String>,
        #[starlark(require = named, default = "")] driver: &str,
        #[starlark(require = named)] format_profile: Option<values::Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::Value<'v>> {
        let profile = format_profile
            .map(|p| bazel_starlark_profile::profile_from_value(p, eval.heap()))
            .transpose()?;
        let env = Env::from_eval(eval)?;
        let loading = orion_axl::timing::stage("load");
        let extensions = orion_axl::load(&env.orion_extensions)?;
        drop(loading);
        let specs = select(extensions.languages, &lang.items)?;
        let options = Options {
            mode: Mode::parse(mode)?,
            index: Index::parse(index)?,
            recursive: Recursive::parse(recursive)?,
            langs: lang.items,
            strict,
            fix,
            dirs: dirs.items,
            work_dir: std::env::current_dir()?,
            repo_root: Some(env.bazel_root_dir.clone()),
            extract_cache: Some(extract_cache(&env.bazel_root_dir)),
            driver: self::driver(&env.bazel_root_dir, driver)?,
            ..Options::default()
        };
        let options = match profile {
            Some(profile) => Options { profile, ..options },
            None => options,
        };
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
}

#[starlark_module]
fn register_types(globals: &mut GlobalsBuilder) {
    const Orion: StarlarkValueAsType<Orion> = StarlarkValueAsType::new();
}

pub fn register_globals(globals: &mut GlobalsBuilder) {
    register_types(globals);
}
