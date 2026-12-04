//! `orion/parity/tier2/cases.json`: the tier-2 case recipes.
//!
//! ```json
//! {
//!   "version": 1,
//!   "seed": 1,
//!   "budgets": {"tiny": 20, "small": 8, "medium": 5, "large": 3},
//!   "repos": [{
//!     "id": "<repos.json id>",
//!     "commit": "<the pinned commit>",
//!     "reference": "gazelle-v2",
//!     "languages": ["visibility", "proto", "go"],
//!     "arguments": ["update", "-bzlmod", "-repo_config", "../inputs/go_repository_config"],
//!     "env": {},
//!     "repo_config": true,
//!     "budget": 8,
//!     "hand_written": [{"path": "BUILD.bazel", "kind": "go_binary", "name": "x"}],
//!     "eligible": {"blank-attributes": 30, "remove-rules": 30, "remove-build-file": 12},
//!     "cases": [{"id": "<repo>/blank-attributes/pkg/BUILD.bazel", "mutation": "blank-attributes",
//!                "path": "pkg/BUILD.bazel", "input": "<digest>", "expected": "checked-in"}]
//!   }]
//! }
//! ```
//!
//! - `reference`, `languages`, `arguments`, `env` and `repo_config` are the
//!   repository's own generator invocation, translated ([`super::invocation`]).
//! - `budget` is the size class's budget: how many files each per-file mutation
//!   samples. `eligible` counts the files each could apply to; the sample is
//!   reproducible from `seed`, the repository id and the mutation, and
//!   `tier2 cases --full` lists every eligible case.
//! - `hand_written`: the rules of generated kinds the reference leaves out when
//!   it regenerates the whole repository; no mutation touches them.
//! - Per case: `input` is a digest of the mutated files, so a change in how a
//!   recipe applies (a printer change, say) shows up as a stale case rather than
//!   a silently different input. `expected` is `checked-in` when the reference
//!   restores the checked-in BUILD files, or the path under `orion/parity` of the
//!   baseline patch from them to its output; absent until the case is settled.
//!   `exit_code` is the reference's, when not 0.
//! - A tier-3 case ([`crate::tier3`]) has the mutation `fuzz`, and its `path` is
//!   the case's name: its input is the patch [`fuzz_input_path`] names, applied
//!   to the checkout, and `extra_arguments`, when present, are appended to the
//!   repository's `arguments` (a partial run's). It also records `signature`, the triage signature of the
//!   finding it was minimised from; `origin`, the `orion-parity fuzz` command that
//!   replays that finding; optionally `accepted`, why the reference's output
//!   varies between runs, which makes `tier2 run` skip the case and which
//!   the plan's known differences must name ([`Manifest::check_documented`]);
//!   and optionally `note`, what is known about an open finding.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::mutate::{Mutation, RuleRef};

pub const VERSION: u32 = 1;

/// `expected` for a case whose reference run restores the checked-in files.
pub const CHECKED_IN: &str = "checked-in";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: u32,
    pub seed: u64,
    /// Per size class, how many files each per-file mutation samples.
    pub budgets: BTreeMap<String, usize>,
    pub repos: Vec<RepoCases>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RepoCases {
    pub id: String,
    pub commit: String,
    pub reference: String,
    pub languages: Vec<String>,
    pub arguments: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub repo_config: bool,
    pub budget: usize,
    #[serde(default)]
    pub hand_written: Vec<RuleRef>,
    #[serde(default)]
    pub eligible: BTreeMap<String, usize>,
    pub cases: Vec<CaseRecipe>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CaseRecipe {
    pub id: String,
    pub mutation: Mutation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub input: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_arguments: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub exit_code: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

fn is_zero(n: &i32) -> bool {
    *n == 0
}

impl Manifest {
    /// Reads `path`, or returns an empty manifest with the default seed and
    /// budgets when it does not exist.
    pub fn load(path: &Path) -> Result<Manifest> {
        if !path.exists() {
            return Ok(Manifest {
                version: VERSION,
                seed: 1,
                budgets: BTreeMap::from([
                    ("tiny".to_string(), 20),
                    ("small".to_string(), 8),
                    ("medium".to_string(), 5),
                    ("large".to_string(), 3),
                ]),
                repos: Vec::new(),
            });
        }
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let m: Manifest =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if m.version != VERSION {
            bail!("{}: unsupported version {}", path.display(), m.version);
        }
        Ok(m)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, serde_json::to_string_pretty(self)? + "\n")
            .with_context(|| format!("writing {}", path.display()))
    }

    pub fn repo(&self, id: &str) -> Option<&RepoCases> {
        self.repos.iter().find(|r| r.id == id)
    }

    /// Checks that `plan`, the text of `docs/orion/plan.md`, names each case
    /// with an `accepted` difference in its known differences
    /// ([`crate::corpus::check_plan_names`]). An accepted case records output
    /// of the reference that varies between runs, so unlike a tier-1 known
    /// difference it has no matching case: no settled reference output pins
    /// its boundary.
    pub fn check_documented(&self, plan: &str) -> Result<()> {
        let ids: Vec<&str> = self
            .repos
            .iter()
            .flat_map(|r| &r.cases)
            .filter(|c| c.accepted.is_some())
            .map(|c| c.id.as_str())
            .collect();
        crate::corpus::check_plan_names(plan, &ids)
    }

    /// Replaces or adds `repo`, keeping the repositories sorted by id.
    pub fn put(&mut self, repo: RepoCases) {
        self.repos.retain(|r| r.id != repo.id);
        self.repos.push(repo);
        self.repos.sort_by(|a, b| a.id.cmp(&b.id));
    }
}

/// A case id: `<repo>/<mutation>` or `<repo>/<mutation>/<path>`.
pub fn case_id(repo: &str, mutation: Mutation, path: Option<&str>) -> String {
    match path {
        Some(p) => format!("{repo}/{}/{p}", mutation.as_str()),
        None => format!("{repo}/{}", mutation.as_str()),
    }
}

/// Where a case's baseline patch lives, relative to `orion/parity`.
pub fn baseline_path(case_id: &str) -> String {
    format!("baselines/{case_id}.patch")
}

/// Where a tier-3 case's input patch lives, relative to `orion/parity`.
pub fn fuzz_input_path(repo: &str, name: &str) -> String {
    format!("tier3/{repo}/{name}.patch")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(accepted: &str) -> Manifest {
        serde_json::from_str(&format!(
            r#"{{"version":1,"seed":1,"budgets":{{}},"repos":[{{"id":"r","commit":"c",
            "reference":"x","languages":["go"],"arguments":[],"budget":1,"cases":[
            {{"id":"r/fuzz/s1-2","mutation":"fuzz","path":"s1-2","input":"d"{accepted}}},
            {{"id":"r/fuzz/s1-3","mutation":"fuzz","path":"s1-3","input":"d"}}]}}]}}"#
        ))
        .unwrap()
    }

    #[test]
    fn plan_names_each_accepted_case() {
        let plan = |section: &str| {
            format!("### Known differences\n\n{section}\n\n### Scoreboard\n\n`r/fuzz/s1-2`\n")
        };
        let m = manifest(r#","accepted":"varies between runs""#);
        assert!(m.check_documented(&plan("- `r/fuzz/s1-2`")).is_ok());
        let err = m.check_documented(&plan("- `r/fuzz/s1-20`")).unwrap_err();
        assert!(err.to_string().contains("do not name r/fuzz/s1-2"), "{err}");
        assert!(m.check_documented("`r/fuzz/s1-2`").is_err());
        assert!(manifest("").check_documented("").is_ok());
    }
}
