//! Orion's core: the language-agnostic half of BUILD file generation, a port
//! of Gazelle v2's stages around language extensions written in AXL
//! (`orion-axl`). [`run`] sets a run up and calls its AXL driver, which
//! composes the stages; `docs/orion/plan.md` is the design.
//!
//! - [`walk`] lists directories and decides which are visited and updated;
//!   [`config`] builds each directory's configuration from its directives
//!   ([`directive`]); [`glob`], from orion-extract, matches the walk's
//!   patterns, and [`gitignore`] the `.gitignore` files it may honour, which
//!   leave out only what git does not track (`tracked`).
//! - [`rule`] edits BUILD files rule by rule on top of `bazel-starlark`;
//!   [`kind_change`] reconciles an existing rule with a generated rule of
//!   another kind before [`merge`] and [`merger`] merge generated rules into
//!   them and fix their loads; [`label`] reads and writes labels.
//! - [`language`] holds the run's languages and their kinds; [`index`]
//!   stores and looks up the rules resolution finds, [`provides`] decides
//!   which of a generated rule's `provides` its merged rule backs, and [`lookup`]
//!   answers `ctx.find`, resolving deferred providers; [`pool`] runs callbacks
//!   on worker threads; [`repos`] reads the repository configuration,
//!   which [`go_deps`] rebuilds under Bzlmod;
//!   [`diff`] prints unified diffs, and `errno` words OS errors as Go does.
//! - [`gazelle`] reads what a repository's Gazelle target runs and migrates
//!   its arguments to directives.
//! - [`failure`] names the cause of each error a run reports with a
//!   failure code.
//! - [`watch`] runs the pipeline again after each batch of file changes,
//!   redoing only what the changes reach; `snapshot` records what its first
//!   cycle listed, so it can tell a late report of an earlier write.

pub mod config;
pub mod diff;
pub mod directive;
mod errno;
pub mod failure;
pub mod gazelle;
pub mod gitignore;
pub mod go_deps;
pub mod index;
pub mod kind_change;
pub mod label;
pub mod language;
pub mod lookup;
pub mod merge;
pub mod merger;
pub mod pool;
pub mod provides;
pub mod repos;
pub mod rule;
pub mod run;
mod snapshot;
mod tracked;
pub mod walk;
pub mod watch;

pub use orion_extract::glob;

pub use config::{Index, Mode, Options, Recursive};
pub use run::{Output, Prefetch, run};
pub use watch::{Cycle, Load, Loaded, Watch};
