//! Orion's extraction engine: what language extensions learn from source
//! files without parsing them in AXL.
//!
//! - [`registry`] holds every kind of extraction, each with an id and a
//!   versioned result schema, and compiles the extractions an extension
//!   declares (`generate.extract.*`). Native extractors and query kinds plug in
//!   there without touching the rest.
//! - [`grammar`] holds the tree-sitter grammars, one per language, that
//!   every extraction parses through, and [`Source`], a file whose trees its
//!   extractions share; native extractors walk those trees.
//! - [`go`] is the `go_file` native extractor, over the Go grammar; [`cc`]
//!   `c_preprocess` (gazelle_cc's lexer and preprocessor parser ported);
//!   [`proto`] the `proto_file` native extractor, [`js`] `js_module`
//!   (aspect-gazelle's oxc import extractor), [`python`] `python_module`
//!   (rules_python's import parser over the shared `python` grammar),
//!   [`kotlin`] `kotlin_file` (aspect-gazelle's Kotlin parser over the
//!   shared `kotlin` grammar), [`json`] `jsonc` and `json_document`, [`yaml`] `yaml_document`,
//!   [`toml`] `toml_document`,
//!   [`pnpm`] `pnpm_lock` and [`starlark`] `starlark_loads` (over
//!   `starlark-cst`, the formatter's parser); [`query`] holds the `regex` and `raw` query kinds, and [`ast`]
//!   the `ast` query kind, a tree-sitter query over a shared grammar.
//! - [`engine`] runs extractions over many files in parallel.
//! - [`cache`] keeps results by content hash and extraction, in memory
//!   across runs and on disk with bincode.
//! - [`glob`] matches paths with doublestar globs, for extraction filters
//!   and the walk's patterns; [`bazel_glob`] reads, matches and expands a
//!   BUILD file's `glob()` as Bazel does.
//! - [`go_quote`] is Go's `strconv.Quote`, for errors that quote what they
//!   refuse as a reference generator does.
//! - [`value`] is the plain data an extraction returns.
//!
//! The crate has no starlark-rust dependency; `orion-axl` turns [`Value`]s into
//! Starlark values and `orion-core` schedules extraction in its pipeline.
//! `docs/orion/plan.md` is the design.

pub mod ast;
pub mod bazel_glob;
pub mod cache;
pub mod cc;
pub mod engine;
pub mod glob;
pub mod go;
pub mod go_quote;
pub mod grammar;
pub mod js;
pub mod json;
pub mod kotlin;
pub mod pnpm;
pub mod proto;
pub mod python;
pub mod query;
pub mod registry;
pub mod starlark;
pub mod toml;
pub mod value;
pub mod yaml;

pub use cache::{Cache, Outcome};
pub use engine::{FileJob, extract};
pub use grammar::{GRAMMARS, Grammar, Source};
pub use registry::{Compiled, Context, Kind, Registry, Run, Spec};
pub use value::{Float, Value, go_float};
