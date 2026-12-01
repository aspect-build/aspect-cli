//! `ctx.aspect.orion`: the Rust entry point of the `aspect orion` task.
//!
//! It loads the Orion extensions the run's modules declare with
//! `use_orion_language` (see [`crate::engine::store::Env::orion_extensions`])
//! and reports what a run with the task's options would do. Generation does
//! not exist yet; the task prints the report and stops.

use allocative::Allocative;
use derive_more::Display;
use starlark::environment::{GlobalsBuilder, Methods, MethodsBuilder, MethodsStatic};
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::list::UnpackList;
use starlark::values::starlark_value_as_type::StarlarkValueAsType;
use starlark::values::{self, NoSerialize, ProvidesStaticType, starlark_value};

use orion_axl::plan::{Index, Mode, Options, Recursive};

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

#[starlark_module]
fn orion_methods(registry: &mut MethodsBuilder) {
    /// Load the configured Orion extensions and return a report of what a run
    /// with these options would do. Fails when an extension does not load or
    /// `lang` names a language none declares.
    fn plan<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named)] mode: &str,
        #[starlark(require = named)] index: &str,
        #[starlark(require = named)] recursive: &str,
        #[starlark(require = named, default = UnpackList::default())] lang: UnpackList<String>,
        #[starlark(require = named, default = false)] strict: bool,
        #[starlark(require = named, default = false)] fix: bool,
        #[starlark(require = named, default = false)] watch: bool,
        #[starlark(require = named, default = UnpackList::default())] dirs: UnpackList<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<String> {
        let options = Options {
            mode: Mode::parse(mode)?,
            index: Index::parse(index)?,
            recursive: Recursive::parse(recursive)?,
            langs: lang.items,
            strict,
            fix,
            watch,
            dirs: dirs.items,
        };
        let env = Env::from_eval(eval)?;
        let extensions = orion_axl::load(&env.orion_extensions)?;
        orion_axl::plan::report(&extensions, &options)
    }
}

#[starlark_module]
fn register_types(globals: &mut GlobalsBuilder) {
    const Orion: StarlarkValueAsType<Orion> = StarlarkValueAsType::new();
}

pub fn register_globals(globals: &mut GlobalsBuilder) {
    register_types(globals);
}
