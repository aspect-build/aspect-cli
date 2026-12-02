//! `ctx.aspect.orion`: the Rust entry point of the `aspect orion` task.
//!
//! It loads the Orion extensions the run's modules declare with
//! `use_orion_language` (see [`crate::engine::store::Env::orion_extensions`])
//! and runs orion-core's pipeline with them over the repository, from the
//! process's working directory. The run's output comes back to the task,
//! which prints it.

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

use orion_core::{Index, Mode, Options, Recursive};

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

#[starlark_module]
fn orion_methods(registry: &mut MethodsBuilder) {
    /// Generate and update BUILD files with the configured Orion languages.
    /// Returns a struct with the run's `exit_code`, `stdout` (files printed,
    /// diffs) and `stderr` (messages). Fails when an extension does not load
    /// or `lang` names a language none declares.
    fn run<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named)] mode: &str,
        #[starlark(require = named)] index: &str,
        #[starlark(require = named)] recursive: &str,
        #[starlark(require = named, default = UnpackList::default())] lang: UnpackList<String>,
        #[starlark(require = named, default = false)] strict: bool,
        #[starlark(require = named, default = false)] fix: bool,
        #[starlark(require = named, default = UnpackList::default())] dirs: UnpackList<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::Value<'v>> {
        let env = Env::from_eval(eval)?;
        let extensions = orion_axl::load(&env.orion_extensions)?;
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
            ..Options::default()
        };
        let out = orion_core::run(&specs, &options);
        let heap = eval.heap();
        let mut stderr = String::new();
        for line in extensions.prints {
            stderr.push_str(&line);
            stderr.push('\n');
        }
        stderr.push_str(&out.stderr);
        Ok(heap.alloc(AllocStruct([
            ("exit_code", heap.alloc(out.exit_code)),
            ("stdout", heap.alloc(String::from_utf8_lossy(&out.stdout).into_owned())),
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
