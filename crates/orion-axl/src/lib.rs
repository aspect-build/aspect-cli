//! AXL bindings for Orion, native BUILD file generation: the `orion` namespace
//! language extensions are written against, the Rust-side [`LanguageSpec`] the
//! core reads from a loaded extension, and the calling convention that runs an
//! extension's callbacks on worker threads.
//!
//! - [`namespace`] registers `orion.language`, `orion.kind`,
//!   `orion.directive.*`, `orion.match.*`, `orion.extract.*`, the placeholder
//!   and index record types, and `orion.has`.
//! - [`loader`] evaluates extension files, which load the namespace with
//!   `load("@orion//orion.axl", "orion")`, and turns their exported languages
//!   into [`LanguageSpec`]s.
//! - [`generate`] calls a `generate` callback on a per-thread [`Worker`], with
//!   a ctx built from Rust input, and returns what it emitted as Rust values;
//!   [`hooks`] does the same for `configure`, `imports` and `resolve`.
//! - [`view`] holds the read-only views of BUILD files and rules callbacks
//!   get, and the conversion between plain values and Starlark values.
//! - [`host`] is how a callback asks the core questions about the whole run.
//! - [`api`] holds the extension API version and the `api` check.
//!
//! This crate depends on starlark-rust, starlark-cst and orion-extract only,
//! so it builds and tests without the task runtime.

pub mod api;
pub mod generate;
pub mod hooks;
pub mod host;
pub mod language;
pub mod loader;
pub mod namespace;
pub mod values;
pub mod view;

pub use generate::{
    AttrValue, CallbackError, ExistingEdit, Extracted, Files, GenerateOutput, GenerateRequest, Target, Worker,
    generate, with_worker,
};
pub use hooks::{ConfigureOutput, ConfigureRequest, ImportsOutput, ResolveOutput, RuleRequest};
pub use host::{Found, Host, HostRef, NoHost};
pub use view::{BuildFileView, ExprValue, LoadView, RuleView};
pub use language::{Callback, Hook, LanguageSpec};
pub use loader::{ExtensionRef, Extensions, LoadedLanguage, load};

#[cfg(test)]
mod tests;
