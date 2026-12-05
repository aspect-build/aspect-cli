//! The interface between the harness and a BUILD file generator under test, and
//! the engines this crate provides: Orion itself ([`crate::orion`]),
//! [`StubEngine`] and the reference generators ([`crate::reference`]).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Result, bail};

use crate::corpus::Oracle;

/// One case as an engine sees it.
pub struct EngineInput<'a> {
    /// The case's input tree, a private temporary copy in a directory named after
    /// the case's fixture directory, as the reference test runners name it. A
    /// `tree` run writes its BUILD files here, as a generator writes into a
    /// workspace.
    pub root: &'a Path,
    /// Generator arguments, Gazelle style, as the reference received them.
    pub arguments: &'a [String],
    /// Environment the reference ran with. Engines read it from here, never from
    /// the process environment.
    pub env: &'a BTreeMap<String, String>,
    /// Orion languages enabled for the case.
    pub languages: &'a [String],
    /// The case root's `MODULE.aspect`, which declares the extensions the case
    /// carries (see [`crate::fixture::MODULE`]).
    pub module: Option<&'a str>,
    /// The reference whose core behaviour the case pins, such as `gazelle-v1`.
    pub reference: &'a str,
    /// The case's recorded reason the reference binary does not reproduce its
    /// expected output, if any.
    pub reference_skew: Option<&'a str>,
    /// What Orion-only feature the case tests, which no reference has, if it
    /// is such a case (see [`crate::corpus::Case::orion_only`]).
    pub orion_only: Option<&'a str>,
    pub oracle: Oracle,
}

/// What an engine reports back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EngineOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    /// For the `generated_rules` oracle: each directory's generated rules (relative
    /// path, `""` for the root), rendered alone into an empty BUILD file with loads
    /// fixed and formatted. Ignored for `tree` runs.
    pub generated: BTreeMap<String, String>,
    /// The failure codes of the engine's errors (`orion_core::failure`),
    /// sorted; none for an engine that has no codes, such as a reference.
    pub failure_codes: Vec<String>,
    /// The engine's coded messages (`orion_core::failure::Diagnostic`); None
    /// for an engine that has none, whose stderr the reference recognisers
    /// read instead ([`crate::stderr`]).
    pub diagnostics: Option<Vec<orion_core::failure::Diagnostic>>,
}

/// A BUILD file generator the harness can score. Engines are called from several
/// threads at once, one case per call.
pub trait Engine: Sync {
    fn name(&self) -> &str;

    /// Why this engine cannot run the case, if it cannot. The case is then
    /// recorded as skipped, which never counts as passing.
    fn skip_reason(&self, _input: &EngineInput<'_>) -> Option<String> {
        None
    }

    fn run(&self, input: &EngineInput<'_>) -> EngineOutput;
}

/// An engine that changes nothing and succeeds silently. It scores the
/// expectations themselves: a case passes on it only when the reference leaves the
/// tree as it was and prints nothing.
pub struct StubEngine;

impl Engine for StubEngine {
    fn name(&self) -> &str {
        "stub"
    }

    fn run(&self, _input: &EngineInput<'_>) -> EngineOutput {
        EngineOutput::default()
    }
}

/// The engine named `name`. `parity_dir` is the `orion/parity` directory, which
/// the orion engine finds its languages through and the reference engine its
/// toolchain.
pub fn by_name(name: &str, parity_dir: &Path) -> Result<Box<dyn Engine>> {
    match name {
        "orion" => Ok(Box::new(crate::orion::OrionEngine::new(parity_dir))),
        "orion-parallel" => Ok(Box::new(crate::orion::OrionEngine::parallel(parity_dir))),
        "stub" => Ok(Box::new(StubEngine)),
        "reference" => Ok(Box::new(crate::reference::ReferenceEngine::locate(
            parity_dir,
        )?)),
        _ => bail!("unknown engine {name:?}"),
    }
}

/// Names accepted by [`by_name`].
pub const NAMES: &[&str] = &["orion", "orion-parallel", "stub", "reference"];

/// The engine the branch scores: what `run` uses without `--engine`, and so what
/// `orion/ci.sh` and the agent loop score with. Switching the branch to another
/// engine is this one line.
pub const DEFAULT: &str = "orion";

/// The environment variable that overrides [`DEFAULT`] for one run.
pub const ENV: &str = "ORION_PARITY_ENGINE";

/// The engine to score with when none is named: `ORION_PARITY_ENGINE` if set
/// and not empty, else [`DEFAULT`].
pub fn default_name() -> String {
    std::env::var(ENV)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT.to_string())
}
