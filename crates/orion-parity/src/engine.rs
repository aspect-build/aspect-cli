//! The interface between the harness and a BUILD file generator under test.

use std::collections::BTreeMap;
use std::path::Path;

use crate::corpus::Oracle;

/// One case as an engine sees it.
pub struct EngineInput<'a> {
    /// The case's input tree, a private temporary copy. A `tree` run writes its
    /// BUILD files here, as a generator writes into a workspace.
    pub root: &'a Path,
    /// Generator arguments, Gazelle style, as the reference received them.
    pub arguments: &'a [String],
    /// Environment the reference ran with. Engines read it from here, never from
    /// the process environment.
    pub env: &'a BTreeMap<String, String>,
    /// Orion languages enabled for the case.
    pub languages: &'a [String],
    /// The reference whose core behaviour the case pins, such as `gazelle-v1`.
    pub reference: &'a str,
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
}

/// A BUILD file generator the harness can score. Engines run in-process and are
/// called from several threads at once, one case per call.
pub trait Engine: Sync {
    fn name(&self) -> &str;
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

/// The engines this binary can run, by name.
pub fn by_name(name: &str) -> Option<Box<dyn Engine>> {
    match name {
        "stub" => Some(Box::new(StubEngine)),
        _ => None,
    }
}

/// Names accepted by [`by_name`].
pub const NAMES: &[&str] = &["stub"];
