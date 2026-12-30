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
//!   optionally `reference_skew`, the id of the tier-1 case of the known
//!   difference the finding shows ([`Manifest::check_reference_skews`]),
//!   whose expected output is then the engine under test's, which `tier2
//!   settle` records, and which the plan's known differences must name too;
//!   and optionally `note`, what is known of the finding's cause.
//! - `stderr_diagnostics` is the reference's messages by cause, from its
//!   stderr ([`crate::stderr`]), and `stderr_unread` the lines of it no
//!   recogniser reads, which `tier2 settle` records with `expected` (and
//!   `tier2 settle --resettle` again after the recognisers change); `tier2
//!   run` holds the engine's messages to the first and the second to the
//!   table's `unclassified` list. A case may carry `stderr_skew`, the
//!   classes in which its messages may differ, with why.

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
    pub reference_skew: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The reference's messages by cause ([`crate::stderr`]), which `tier2
    /// settle` records; absent until it does, and for a case whose expected
    /// output is not the reference's (a `reference_skew`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_diagnostics: Option<Vec<crate::stderr::Diagnostic>>,
    /// The lines of the reference's stderr no recogniser reads, recorded
    /// with `stderr_diagnostics`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stderr_unread: Vec<String>,
    /// The diagnostic classes whose stderr mismatches the case allows, and
    /// why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_skew: Option<crate::corpus::StderrSkew>,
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
    /// with an `accepted` difference or a `reference_skew` in its known
    /// differences ([`crate::corpus::check_plan_names`]). An accepted case
    /// records output of the reference that varies between runs, so unlike a
    /// tier-1 known difference it has no matching case: no settled reference
    /// output pins its boundary. A case with a `reference_skew` is an instance
    /// of a tier-1 known difference, whose matching cases pin the boundary.
    pub fn check_documented(&self, plan: &str) -> Result<()> {
        let ids: Vec<&str> = self
            .repos
            .iter()
            .flat_map(|r| &r.cases)
            .filter(|c| c.accepted.is_some() || c.reference_skew.is_some())
            .map(|c| c.id.as_str())
            .collect();
        crate::corpus::check_plan_names(plan, &ids)
    }

    /// Checks that each case's `reference_skew` names a tier-1 case of
    /// `corpus` that records a known difference, and that no case is both
    /// `accepted` and a known difference.
    pub fn check_reference_skews(&self, corpus: &crate::corpus::Corpus) -> Result<()> {
        for c in self.repos.iter().flat_map(|r| &r.cases) {
            let Some(skew) = &c.reference_skew else {
                continue;
            };
            if c.accepted.is_some() {
                bail!("{}: a case is either accepted or a known difference", c.id);
            }
            let known = corpus.cases.iter().any(|k| {
                &k.id == skew
                    && matches!(
                        k.reference_skew,
                        Some(crate::corpus::ReferenceSkew::Difference(_))
                    )
            });
            if !known {
                bail!(
                    "{}: reference_skew {skew} is no tier-1 case of a known difference",
                    c.id
                );
            }
        }
        Ok(())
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
        let skew = manifest(r#","reference_skew":"s/known""#);
        assert!(skew.check_documented(&plan("- `r/fuzz/s1-2`")).is_ok());
        assert!(skew.check_documented(&plan("- `s/known`")).is_err());
    }

    #[test]
    fn a_reference_skew_names_a_known_difference() {
        let corpus: crate::corpus::Corpus = serde_json::from_str(
            r#"{"version":1,"cases":[
            {"id":"s/match","tier":1,"source":{"fixture":"m"},"languages":["js"],"reference":"r","arguments":[]},
            {"id":"s/known","tier":1,"source":{"fixture":"f"},"languages":["js"],"reference":"r","arguments":[],
             "reference_skew":{"reason":"a","reference":"b","upstream":"none filed yet","matching":["s/match"]},
             "tags":["reference-skew"]},
            {"id":"s/older","tier":1,"source":{"fixture":"o"},"languages":["js"],"reference":"r","arguments":[],
             "reference_skew":"older core","tags":["reference-skew"]}]}"#,
        )
        .unwrap();
        let check = |extra: &str| manifest(extra).check_reference_skews(&corpus);
        assert!(check("").is_ok());
        assert!(check(r#","reference_skew":"s/known""#).is_ok());
        for (extra, why) in [
            (
                r#","reference_skew":"s/match""#,
                "no tier-1 case of a known difference",
            ),
            (
                r#","reference_skew":"s/older""#,
                "no tier-1 case of a known difference",
            ),
            (
                r#","reference_skew":"s/none""#,
                "no tier-1 case of a known difference",
            ),
            (
                r#","reference_skew":"s/known","accepted":"varies""#,
                "either accepted or a known difference",
            ),
        ] {
            let err = check(extra).unwrap_err().to_string();
            assert!(err.contains(why), "{extra}: {err}");
        }
    }
}
