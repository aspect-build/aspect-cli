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
//!   a ctx built from Rust input, and returns what it emitted as Rust values.
//! - [`api`] holds the extension API version and the `api` check.
//! - [`plan`] reports what an `aspect orion` run would do, for the task's
//!   skeleton.
//!
//! This crate depends on starlark-rust only, so it builds and tests without
//! the task runtime.

pub mod api;
pub mod generate;
pub mod language;
pub mod loader;
pub mod namespace;
pub mod plan;
pub mod values;

pub use generate::{
    AttrValue, CallbackError, GenerateOutput, GenerateRequest, Target, Worker, generate,
    with_worker,
};
pub use language::{Callback, Hook, LanguageSpec};
pub use loader::{ExtensionRef, Extensions, LoadedLanguage, load};

#[cfg(test)]
mod tests;
