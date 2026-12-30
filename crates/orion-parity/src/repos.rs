//! `orion/parity/repos.json`: the tier-2 repository manifest. The schema is
//! `orion/parity/schema/repos.schema.json`; the crate docs describe each field.
//!
//! The harness loads and validates the manifest; [`crate::tier2`] generates and
//! runs the tier-2 cases from it.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::corpus::is_sha;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Repos {
    pub repos: Vec<Repo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Repo {
    /// Unique id, used as the tier-2 case id prefix.
    pub id: String,
    /// `https://` clone URL.
    pub url: String,
    /// Full SHA of a commit where the repository's generator check passed.
    pub commit: String,
    /// Orion languages the repository's generator covers.
    pub languages: Vec<String>,
    pub generator: Generator,
    pub evidence: Evidence,
    pub size: Size,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub holdout: bool,
}

/// The generator the repository's CI enforces.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Generator {
    /// The reference id, as in corpus.json, such as `gazelle-v2` or `aspect-gazelle`.
    pub reference: String,
    /// The generator version the repository pins.
    pub version: String,
    /// The command its CI runs in check mode.
    pub command: String,
}

/// Where the passing generator check at `commit` was read from.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Evidence {
    pub workflow: String,
    pub job: String,
    pub run_url: String,
    /// The check's conclusion from the GitHub checks API; must be `success`.
    pub check_conclusion: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Size {
    pub build_files: u64,
    pub source_files: u64,
}

impl Repos {
    /// Reads and validates `path`, or returns `None` when it does not exist.
    pub fn load_if_present(path: &Path) -> Result<Option<Repos>> {
        if !path.exists() {
            return Ok(None);
        }
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let repos: Repos =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        repos
            .validate()
            .with_context(|| format!("validating {}", path.display()))?;
        Ok(Some(repos))
    }

    pub fn validate(&self) -> Result<()> {
        let mut ids = BTreeSet::new();
        for r in &self.repos {
            if r.id.is_empty() || r.id.contains('/') {
                bail!("bad repo id {:?}", r.id);
            }
            if !ids.insert(r.id.as_str()) {
                bail!("duplicate repo id {}", r.id);
            }
            if !r.url.starts_with("https://") {
                bail!("{}: url must be an https URL", r.id);
            }
            if !is_sha(&r.commit) {
                bail!("{}: commit must be a full 40-character SHA", r.id);
            }
            if r.languages.is_empty() {
                bail!("{}: no languages", r.id);
            }
            if r.generator.reference.is_empty() || r.generator.command.is_empty() {
                bail!("{}: generator needs a reference and a command", r.id);
            }
            if r.evidence.check_conclusion != "success" {
                bail!(
                    "{}: evidence.check_conclusion is {:?}; only a passing check pins a commit",
                    r.id,
                    r.evidence.check_conclusion
                );
            }
            if !r.evidence.run_url.starts_with("https://") {
                bail!("{}: evidence.run_url must be an https URL", r.id);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_json(id: &str, commit: &str, conclusion: &str) -> String {
        format!(
            r#"{{"id":"{id}","url":"https://github.com/o/{id}","commit":"{commit}",
            "languages":["go"],
            "generator":{{"reference":"gazelle-v2","version":"0.47.0","command":"bazel run //:gazelle -- -mode=diff"}},
            "evidence":{{"workflow":"ci.yaml","job":"gazelle","run_url":"https://github.com/o/r/actions/runs/1","check_conclusion":"{conclusion}"}},
            "size":{{"build_files":10,"source_files":100}},"tags":["go"],"holdout":false}}"#
        )
    }

    fn parse(repos: &[String]) -> Result<Repos> {
        let r: Repos = serde_json::from_str(&format!(r#"{{"repos":[{}]}}"#, repos.join(",")))?;
        r.validate()?;
        Ok(r)
    }

    #[test]
    fn accepts_a_valid_manifest() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let r = parse(&[
            repo_json("a", sha, "success"),
            repo_json("b", sha, "success"),
        ])
        .unwrap();
        assert_eq!(r.repos.len(), 2);
    }

    #[test]
    fn rejects_bad_entries() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert!(parse(&[repo_json("a", "main", "success")]).is_err());
        assert!(parse(&[repo_json("a", sha, "failure")]).is_err());
        assert!(
            parse(&[
                repo_json("a", sha, "success"),
                repo_json("a", sha, "success")
            ])
            .is_err()
        );
        let extra = repo_json("a", sha, "success").replacen('{', r#"{"stars":5,"#, 1);
        assert!(parse(&[extra]).is_err());
    }

    #[test]
    fn missing_manifest_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            Repos::load_if_present(&dir.path().join("repos.json"))
                .unwrap()
                .is_none()
        );
    }
}
