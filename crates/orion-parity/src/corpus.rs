//! `orion/parity/corpus.json`: every parity case, with what runs it and how it is
//! judged. The schema is `orion/parity/schema/corpus.schema.json`; the crate docs
//! describe each field.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// The corpus file format version this crate reads.
pub const VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Corpus {
    pub version: u32,
    pub cases: Vec<Case>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Case {
    /// `<suite>/<case path>`, unique in the corpus.
    pub id: String,
    pub tier: u8,
    pub source: Source,
    /// The Orion languages the case runs with, in the reference's order.
    pub languages: Vec<String>,
    /// The reference generator whose behaviour the case pins, such as `gazelle-v2`.
    pub reference: String,
    #[serde(default)]
    pub oracle: Oracle,
    /// The generator arguments, Gazelle style.
    pub arguments: Vec<String>,
    /// Environment the reference ran with.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub tags: Vec<String>,
    /// Held-out cases report only pass or fail to fixing agents.
    #[serde(default)]
    pub holdout: bool,
    /// Why the reference binary pinned in `orion/parity/reference/versions.json`
    /// does not reproduce this case's expected output, when it does not. The case
    /// also carries the `reference-skew` tag, and the reference engine skips it,
    /// so `settle` refuses it. An imported case's expected output stays the
    /// upstream suite's; a hand-authored case's is Orion's, for a difference the
    /// plan's known differences document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_skew: Option<String>,
    /// Why this imported case's expected output is the pinned reference's,
    /// which `orion-parity settle` wrote, rather than the upstream suite's:
    /// how the generator the suite runs differs from the reference. The
    /// importer keeps the settled output; the inputs stay the upstream ones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settled: Option<String>,
    /// Why the case no longer runs: it tests only a behaviour Orion
    /// deliberately does not have, such as a detail of aspect-gazelle's
    /// Starlark orion API that Orion's AXL API drops, a non-goal or a
    /// documented difference. A retired case stays in the corpus, its fixture as imported, and
    /// `run` leaves it out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retired: Option<String>,
    /// Whether the reference checks stdout and stderr for this case.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub check_stdio: bool,
}

fn default_true() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged, deny_unknown_fields)]
pub enum Source {
    /// A fixture directory, relative to `orion/parity`.
    Fixture { fixture: String },
    /// A repository pinned at a commit (tier 2 and 3).
    Repo { repo: String, commit: String },
}

/// What a case's expected output is compared with.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Oracle {
    /// The files on disk after a full generator run.
    #[default]
    Tree,
    /// Each directory's generated rules rendered alone into an empty file with
    /// loads fixed, compared with that directory's `BUILD.want`.
    GeneratedRules,
}

impl Case {
    /// The suite: the first component of the id.
    pub fn suite(&self) -> &str {
        self.id.split('/').next().unwrap_or(&self.id)
    }
}

impl Corpus {
    /// Reads and validates `path`.
    pub fn load(path: &Path) -> Result<Corpus> {
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let corpus: Corpus =
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        corpus
            .validate()
            .with_context(|| format!("validating {}", path.display()))?;
        Ok(corpus)
    }

    /// Checks the invariants the schema cannot express.
    pub fn validate(&self) -> Result<()> {
        if self.version != VERSION {
            bail!(
                "unsupported corpus version {} (want {VERSION})",
                self.version
            );
        }
        let mut ids = BTreeSet::new();
        for case in &self.cases {
            if !ids.insert(case.id.as_str()) {
                bail!("duplicate case id {}", case.id);
            }
            if case.id.is_empty() || case.id.starts_with('/') || case.id.ends_with('/') {
                bail!("bad case id {:?}", case.id);
            }
            if !(1..=3).contains(&case.tier) {
                bail!("{}: tier must be 1, 2 or 3", case.id);
            }
            if case.languages.is_empty() {
                bail!("{}: no languages", case.id);
            }
            if case.reference.is_empty() {
                bail!("{}: no reference", case.id);
            }
            match &case.source {
                Source::Fixture { fixture } => {
                    if case.tier != 1 {
                        bail!("{}: only tier-1 cases come from fixtures", case.id);
                    }
                    if fixture.starts_with('/') || fixture.split('/').any(|c| c == "..") {
                        bail!("{}: fixture path must stay below orion/parity", case.id);
                    }
                }
                Source::Repo { repo, commit } => {
                    if case.tier == 1 {
                        bail!("{}: tier-1 cases come from fixtures", case.id);
                    }
                    if !repo.starts_with("https://") {
                        bail!("{}: repo must be an https URL", case.id);
                    }
                    if !is_sha(commit) {
                        bail!("{}: commit must be a full 40-character SHA", case.id);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Whether `s` is a full lowercase hex git SHA-1.
pub fn is_sha(s: &str) -> bool {
    s.len() == 40
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Result<Corpus> {
        let c: Corpus = serde_json::from_str(json)?;
        c.validate()?;
        Ok(c)
    }

    #[test]
    fn parses_tier1_case_with_defaults() {
        let c = parse(
            r#"{"version":1,"cases":[{"id":"s/a","tier":1,"source":{"fixture":"fixtures/s/a"},
            "languages":["go"],"reference":"gazelle-v2","arguments":[]}]}"#,
        )
        .unwrap();
        let case = &c.cases[0];
        assert_eq!(case.suite(), "s");
        assert_eq!(case.oracle, Oracle::Tree);
        assert!(case.check_stdio);
        assert!(!case.holdout);
    }

    #[test]
    fn rejects_bad_cases() {
        let base = |extra: &str| {
            format!(
                r#"{{"version":1,"cases":[{{"id":"s/a","tier":1,"source":{{"fixture":"fixtures/s/a"}},
                "languages":["go"],"reference":"r","arguments":[]{extra}}}]}}"#
            )
        };
        assert!(parse(&base(r#","unknown":1"#)).is_err());
        assert!(parse(&base(r#","oracle":"bogus""#)).is_err());
        let dup = r#"{"version":1,"cases":[
            {"id":"s/a","tier":1,"source":{"fixture":"f"},"languages":["go"],"reference":"r","arguments":[]},
            {"id":"s/a","tier":1,"source":{"fixture":"f"},"languages":["go"],"reference":"r","arguments":[]}]}"#;
        assert!(parse(dup).is_err());
        let escape = r#"{"version":1,"cases":[
            {"id":"s/a","tier":1,"source":{"fixture":"../x"},"languages":["go"],"reference":"r","arguments":[]}]}"#;
        assert!(parse(escape).is_err());
        let tier2_fixture = r#"{"version":1,"cases":[
            {"id":"s/a","tier":2,"source":{"fixture":"f"},"languages":["go"],"reference":"r","arguments":[]}]}"#;
        assert!(parse(tier2_fixture).is_err());
    }

    #[test]
    fn repo_sources_need_a_full_sha() {
        let case = |commit: &str| {
            format!(
                r#"{{"version":1,"cases":[{{"id":"r/a","tier":2,
                "source":{{"repo":"https://github.com/o/r","commit":"{commit}"}},
                "languages":["go"],"reference":"r","arguments":[]}}]}}"#
            )
        };
        assert!(parse(&case(&"a".repeat(40))).is_ok());
        assert!(parse(&case("abc123")).is_err());
    }
}
