//! AXL bindings for Orion, the native BUILD file generation behind
//! `aspect generate`: the `generate` namespace languages are written against,
//! the Rust-side [`LanguageSpec`] the core reads from a loaded extension, and
//! the calling convention that runs an extension's callbacks on worker
//! threads.
//!
//! - [`namespace`] registers `generate.language`, `generate.kind`,
//!   `generate.directive.*`, `generate.match.*`, `generate.extract.*`, the placeholder
//!   and index record types, and `generate.has`.
//! - [`loader`] evaluates extension files, which load the namespace with
//!   `load("@aspect//generate/api.axl", "generate")`, and turns their exported languages
//!   into [`LanguageSpec`]s, in run order.
//! - [`generate`] calls a `generate_rules` callback on a per-thread [`Worker`], with
//!   a ctx built from Rust input, and returns what it emitted as Rust values;
//!   [`hooks`] does the same for every other callback.
//! - [`view`] holds the views of BUILD files and rules callbacks get, the
//!   edits `fix` and `resolve` make, and the conversion between plain values
//!   and Starlark values; [`select`] the expression values `generate.Select`
//!   and `generate.Glob`.
//! - [`ownership`] holds the types of the ownership query (who manages an
//!   existing rule's attribute) and the `# keep` marks it reads.
//! - [`go_quote`] is orion-extract's Go `strconv.Quote`, behind `generate.go_quote`.
//! - [`report`] collects what callbacks print and report, and holds the
//!   `fail` that names a failure's cause with a failure code.
//! - [`host`] is how a callback asks the core questions about the whole run;
//!   [`fs`] holds the ctx methods that read the file system through it.
//! - [`stdlib`] is the engine's AXL library under `@aspect//generate/`: path,
//!   label and naming helpers, the default resolution chain and the driver.
//! - [`driver`] runs a driver, the AXL function that composes the core's
//!   stages ([`driver::Pipeline`]) into a run.
//! - [`api`] holds the extension API version and the `api` check.
//! - [`timing`] holds the opt-in stage and callback timings (`ASPECT_GENERATE_TIMINGS`).
//!
//! This crate depends on starlark-rust, starlark-cst and orion-extract only,
//! so it builds and tests without the task runtime.

pub mod api;
pub mod data;
pub mod data_file;
pub mod driver;
mod fs;
pub mod generate;
pub mod hooks;
pub mod host;
pub mod language;
pub mod loader;
pub mod namespace;
pub mod ownership;
pub mod report;
pub mod select;
pub mod stdlib;
pub mod timing;
pub mod values;
pub mod view;

pub use data::Data;
pub use driver::{DirInfo, Driver, Pipeline};
pub use generate::{
    AttrValue, CallbackError, Contribution, Empty, Extracted, Files, GenerateOutput,
    GenerateRequest, GeneratedDirs, GlobAttr, Provider, Target, Worker, generate, with_worker,
};
pub use hooks::{
    ConfigWrite, ConfigureOutput, ConfigureRequest, Finder, FixOutput, FixRequest, ImportsOutput,
    LifecycleOutput, LifecycleRequest, OtherConfigs, ResolveOutput, RuleRequest,
};
pub use host::{DirListing, FindAnswer, FindQuery, Found, Host, HostRef, NoHost};
pub use language::{Callback, Hook, LanguageSpec};
pub use loader::{
    Declarations, ExtensionRef, Extensions, LoadedLanguage, ModuleRoot, in_order, load,
};
pub use orion_extract::go_quote;
pub use report::{Message, Severity};
pub use view::{BuildFileView, ExprValue, FileEdit, LoadView, RuleView};

#[cfg(test)]
mod tests;
