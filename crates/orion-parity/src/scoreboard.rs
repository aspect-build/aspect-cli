//! `orion/parity/scoreboard.json` and the ratchet.
//!
//! The scoreboard maps every corpus case id to `pass` or `fail`, sorted, one case
//! per line, so a change shows as a few-line diff. The ratchet holds the branch to
//! it: a case recorded as passing must pass in every later run, and the scoreboard
//! must list exactly the cases an unfiltered run ran.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::runner::{Results, Status};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Score {
    Pass,
    Fail,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Scoreboard {
    pub cases: BTreeMap<String, Score>,
}

impl Scoreboard {
    /// Reads `path`; a missing file is an empty scoreboard.
    pub fn load(path: &Path) -> Result<Scoreboard> {
        if !path.exists() {
            return Ok(Scoreboard::default());
        }
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        fs::write(path, serde_json::to_string_pretty(self)? + "\n")
            .with_context(|| format!("writing {}", path.display()))
    }

    pub fn passing(&self) -> usize {
        self.cases.values().filter(|s| **s == Score::Pass).count()
    }
}

/// What the ratchet found comparing a run with the scoreboard.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Ratchet {
    /// Recorded as passing, did not pass.
    pub regressions: Vec<String>,
    /// Ran but not on the scoreboard.
    pub unrecorded: Vec<String>,
    /// On the scoreboard but not run by an unfiltered run.
    pub missing: Vec<String>,
    /// Recorded as failing, now pass. Not a violation.
    pub improvements: Vec<String>,
}

impl Ratchet {
    pub fn ok(&self) -> bool {
        self.regressions.is_empty() && self.unrecorded.is_empty() && self.missing.is_empty()
    }
}

/// Compares `results` with `board`.
pub fn ratchet(board: &Scoreboard, results: &Results) -> Ratchet {
    let mut r = Ratchet::default();
    for case in &results.cases {
        match (board.cases.get(&case.id), case.status) {
            (None, _) => r.unrecorded.push(case.id.clone()),
            (Some(Score::Pass), Status::Fail | Status::Error | Status::Skip) => {
                r.regressions.push(case.id.clone())
            }
            (Some(Score::Fail), Status::Pass) => r.improvements.push(case.id.clone()),
            _ => {}
        }
    }
    if !results.filtered {
        let ran: std::collections::BTreeSet<&str> =
            results.cases.iter().map(|c| c.id.as_str()).collect();
        r.missing = board
            .cases
            .keys()
            .filter(|id| !ran.contains(id.as_str()))
            .cloned()
            .collect();
    }
    r
}

/// The scoreboard after recording `results`: an unfiltered run replaces it, a
/// filtered run updates only the cases it ran. Refuses, returning the regressed
/// ids, when a case recorded as passing did not pass.
pub fn update(
    board: &Scoreboard,
    results: &Results,
) -> std::result::Result<Scoreboard, Vec<String>> {
    let regressions = ratchet(board, results).regressions;
    if !regressions.is_empty() {
        return Err(regressions);
    }
    let mut next = if results.filtered {
        board.clone()
    } else {
        Scoreboard::default()
    };
    for case in &results.cases {
        let score = if case.status == Status::Pass {
            Score::Pass
        } else {
            Score::Fail
        };
        next.cases.insert(case.id.clone(), score);
    }
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::CaseResult;

    fn result(id: &str, status: Status) -> CaseResult {
        CaseResult {
            id: id.into(),
            suite: id.split('/').next().unwrap().into(),
            languages: vec![],
            reference: "r".into(),
            status,
            mismatches: vec![],
            stdout_match: None,
            stderr_match: None,
            directives: vec![],
            error: None,
            failure_codes: Vec::new(),
            stderr_mismatches: Vec::new(),
            millis: 0,
        }
    }

    fn results(filtered: bool, cases: &[(&str, Status)]) -> Results {
        Results {
            engine: "stub".into(),
            filtered,
            cases: cases.iter().map(|(id, s)| result(id, *s)).collect(),
        }
    }

    fn board(cases: &[(&str, Score)]) -> Scoreboard {
        Scoreboard {
            cases: cases.iter().map(|(id, s)| (id.to_string(), *s)).collect(),
        }
    }

    #[test]
    fn ratchet_flags_regressions_and_drift() {
        let b = board(&[
            ("s/a", Score::Pass),
            ("s/b", Score::Fail),
            ("s/gone", Score::Fail),
        ]);
        let r = ratchet(
            &b,
            &results(
                false,
                &[
                    ("s/a", Status::Error),
                    ("s/b", Status::Pass),
                    ("s/new", Status::Fail),
                ],
            ),
        );
        assert_eq!(r.regressions, vec!["s/a"]);
        assert_eq!(r.improvements, vec!["s/b"]);
        assert_eq!(r.unrecorded, vec!["s/new"]);
        assert_eq!(r.missing, vec!["s/gone"]);
        assert!(!r.ok());
    }

    #[test]
    fn filtered_runs_check_only_what_ran() {
        let b = board(&[("s/a", Score::Pass), ("t/b", Score::Pass)]);
        let r = ratchet(&b, &results(true, &[("s/a", Status::Pass)]));
        assert!(r.ok(), "{r:?}");
    }

    #[test]
    fn all_failing_scoreboard_passes_the_ratchet() {
        let b = board(&[("s/a", Score::Fail), ("s/b", Score::Fail)]);
        assert!(
            ratchet(
                &b,
                &results(false, &[("s/a", Status::Fail), ("s/b", Status::Fail)])
            )
            .ok()
        );
    }

    #[test]
    fn update_merges_or_replaces_and_refuses_regressions() {
        let b = board(&[
            ("s/a", Score::Fail),
            ("t/b", Score::Pass),
            ("u/gone", Score::Fail),
        ]);
        let merged = update(&b, &results(true, &[("s/a", Status::Pass)])).unwrap();
        assert_eq!(
            merged,
            board(&[
                ("s/a", Score::Pass),
                ("t/b", Score::Pass),
                ("u/gone", Score::Fail)
            ])
        );

        let replaced = update(
            &b,
            &results(false, &[("s/a", Status::Fail), ("t/b", Status::Pass)]),
        )
        .unwrap();
        assert_eq!(
            replaced,
            board(&[("s/a", Score::Fail), ("t/b", Score::Pass)])
        );

        assert_eq!(
            update(&b, &results(true, &[("t/b", Status::Fail)])),
            Err(vec!["t/b".to_string()])
        );
    }

    #[test]
    fn saves_sorted_one_case_per_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scoreboard.json");
        board(&[("z/a", Score::Fail), ("a/b", Score::Pass)])
            .save(&path)
            .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(
            text,
            "{\n  \"cases\": {\n    \"a/b\": \"pass\",\n    \"z/a\": \"fail\"\n  }\n}\n"
        );
        assert_eq!(Scoreboard::load(&path).unwrap().passing(), 1);
    }
}
