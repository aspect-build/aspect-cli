#![allow(clippy::new_without_default)]

// Self-alias so the `service_server` proc-macro (which emits
// `::axl_runtime::...` paths) resolves when invoked from this crate.
extern crate self as axl_runtime;

pub mod agent;
pub mod banner;
pub mod builtins;
pub mod ci;
pub mod color;
pub mod config_json;
pub mod console;
pub mod diag;
pub mod docs;
pub mod engine;
pub mod eval;
pub mod links;
pub mod module;
pub mod out;
pub mod project_root;
mod settings;
mod ssh;
pub mod startup;
pub mod suggest;
pub mod theme;
pub mod trace;
mod user_config;

pub use eval::TaskExit;

pub use engine::cancellation::{Kind as SignalKind, Origin as SignalOrigin, Signals};

#[cfg(test)]
pub mod test;

#[cfg(test)]
#[macro_export]
macro_rules! axl_eval {
    ($code:expr $(,)?) => {
        $crate::test::eval($code).with_loader().repr()
    };
}

#[cfg(test)]
#[macro_export]
macro_rules! axl_check {
    ($code:expr $(,)?) => {
        $crate::test::eval($code).check()
    };
}

/// The first line of a test that changes what is process-wide: it runs the
/// test it is in again, alone, in a process of its own, and asserts that it
/// passed there ([`test::in_own_process`]). In that process the test goes
/// on past this line; in the test run's process it returns here. The test's
/// path is derived from a fn nested in it, so the line cannot name another
/// test; written anywhere but directly in the test's body, or in an async
/// test, whose body an attribute such as `#[tokio::test]` moves into an
/// async block, it names no test, and the run in a process of its own
/// fails.
#[cfg(test)]
#[macro_export]
macro_rules! assert_passes_in_own_process {
    () => {{
        fn here() {}
        let here = ::std::any::type_name_of_val(&here);
        if !$crate::test::in_own_process(here.strip_suffix("::here").unwrap()) {
            return;
        }
    }};
}
