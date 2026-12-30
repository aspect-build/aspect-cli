use crate::engine;
use starlark::environment::GlobalsBuilder;
use starlark::syntax::Dialect;

/// The globals of task files and `config.axl`: AXL's base globals
/// ([`axl_types::base::globals`]) and, on top of them, the task runtime's own
/// (`ctx` types, tasks, traits, features, `args`, `std`, ...).
pub fn get_globals() -> GlobalsBuilder {
    let mut globals = axl_types::base::globals();
    engine::register_globals(&mut globals);
    crate::trace::register_globals(&mut globals);
    globals
}

/// The dialect of task files and `config.axl`, AXL's
/// ([`axl_types::base::dialect`]).
pub fn dialect() -> Dialect {
    axl_types::base::dialect()
}

#[cfg(test)]
mod tests {
    /// Task files and `config.axl`, which both evaluate with these globals,
    /// see every one of AXL's base globals, which the generate engine's
    /// languages see too.
    #[test]
    fn task_globals_hold_the_base_globals() {
        let task = super::get_globals().build();
        let task: Vec<String> = task.names().map(|n| n.to_string()).collect();
        for name in axl_types::base::globals().build().names() {
            assert!(task.contains(&name.to_string()), "{name}");
        }
    }
}
