//! `orion/parity/corpus.json`: every parity case, with what runs it and how it is
//! judged. The schema is `orion/parity/schema/corpus.schema.json`; the crate docs
//! describe each field. [`Corpus::validate`] checks what the schema cannot, and
//! [`Corpus::check_documented`] that `docs/orion/plan.md` lists every known
//! difference with its fixtures ([`read_plan`], [`check_plan_names`]).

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
    /// also carries the [`REFERENCE_SKEW_TAG`] tag, and the reference engine skips
    /// it, so `settle` refuses it. An imported case's expected output stays the
    /// upstream suite's; a hand-authored case's is Orion's, for a difference the
    /// plan's known differences document ([`ReferenceSkew::Difference`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_skew: Option<ReferenceSkew>,
    /// What feature beyond the references the case tests, for a case of the
    /// [`ORION_ONLY_SUITE`], which every case of that suite has and no
    /// other case does. No reference generator has the feature, so the
    /// expected output is Orion's own, taken from an Orion run and checked by
    /// hand against the plan; the reference engine skips the case, and
    /// `settle` refuses it. `reference` still names the core behaviour the
    /// case runs Orion with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orion_only: Option<String>,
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
    /// The diagnostic classes whose stderr mismatches the case allows, and
    /// why ([`crate::stderr`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_skew: Option<StderrSkew>,
}

/// Diagnostic classes a case's messages may differ in from the
/// reference's, with the reason.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StderrSkew {
    pub reason: String,
    pub classes: Vec<String>,
}

impl Case {
    /// Whether the case's expected stderr is the reference's, so its
    /// messages are held to it by cause ([`crate::stderr`]): the reference
    /// checks stdio, and the expected output is not Orion's own (an
    /// `orion_only` case, or a known difference's).
    pub fn compares_stderr(&self) -> bool {
        self.check_stdio
            && self.orion_only.is_none()
            && !matches!(self.reference_skew, Some(ReferenceSkew::Difference(_)))
    }
}

/// Why the pinned reference does not reproduce a case's expected output.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ReferenceSkew {
    /// The generator an imported suite runs differs from the pinned reference,
    /// so the suite's expected output is not the reference's.
    Reason(String),
    /// Orion deliberately differs from the reference, which is wrong in this
    /// case; `docs/orion/plan.md` lists it under Known differences.
    Difference(KnownDifference),
}

/// A deliberate difference from the reference that a case pins, recorded so
/// the list of differences can be audited and reported upstream.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct KnownDifference {
    /// What Orion does in this case, and why.
    pub reason: String,
    /// What the reference does instead, and why that is wrong.
    pub reference: String,
    /// The aspect-gazelle issue or pull request about the difference, or
    /// exactly [`NONE_FILED`], or [`NONE_FILED`] naming the repository of a
    /// difference in another reference, as `none filed yet (bazel-gazelle)`.
    pub upstream: String,
    /// The ids of the cases of the nearest inputs where Orion still matches
    /// the reference, which pin the boundary of the difference: at least one,
    /// each a tier-1 case of the corpus that `run` runs (not retired) and
    /// without a `reference_skew`.
    pub matching: Vec<String>,
}

/// The tag every case with a `reference_skew` carries.
pub const REFERENCE_SKEW_TAG: &str = "reference-skew";

/// The heading of the plan section that lists the known differences.
pub const KNOWN_DIFFERENCES_HEADING: &str = "### Known differences";

/// The `upstream` of a [`KnownDifference`] nobody has reported yet.
pub const NONE_FILED: &str = "none filed yet";

/// Whether `upstream` is [`NONE_FILED`] alone or followed by the name of
/// the repository the difference belongs to, in parentheses.
fn none_filed(upstream: &str) -> bool {
    let Some(rest) = upstream.strip_prefix(NONE_FILED) else {
        return false;
    };
    rest.is_empty()
        || rest
            .strip_prefix(" (")
            .and_then(|r| r.strip_suffix(')'))
            .is_some_and(|repo| {
                !repo.is_empty()
                    && repo
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            })
}

/// The URL prefixes an `upstream` link may have.
const UPSTREAM_PREFIXES: [&str; 2] = [
    "https://github.com/aspect-build/aspect-gazelle/issues/",
    "https://github.com/aspect-build/aspect-gazelle/pull/",
];

impl ReferenceSkew {
    /// The text the engines report for a skipped case.
    pub fn reason(&self) -> &str {
        match self {
            ReferenceSkew::Reason(r) => r,
            ReferenceSkew::Difference(d) => &d.reason,
        }
    }

    /// Checks a [`KnownDifference`] on its own: every field set, and `upstream`
    /// either [`NONE_FILED`], alone or naming a repository, or an
    /// aspect-gazelle issue or pull request URL.
    /// [`Corpus::validate`] checks its `matching` cases against the corpus.
    fn validate(&self) -> Result<()> {
        match self {
            ReferenceSkew::Reason(r) if r.is_empty() => bail!("empty reference_skew"),
            ReferenceSkew::Reason(_) => Ok(()),
            ReferenceSkew::Difference(d) => {
                if d.reason.is_empty() || d.reference.is_empty() {
                    bail!("reference_skew needs a reason and what the reference does");
                }
                if d.matching.is_empty() {
                    bail!(
                        "reference_skew needs a matching case: the nearest input where Orion matches the reference, settled by it"
                    );
                }
                let numbered = UPSTREAM_PREFIXES.iter().any(|p| {
                    d.upstream
                        .strip_prefix(p)
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                });
                if !none_filed(&d.upstream) && !numbered {
                    bail!(
                        "reference_skew upstream {:?} must be an aspect-gazelle issue or pull request URL, or {NONE_FILED:?}, alone or followed by the repository in parentheses",
                        d.upstream
                    );
                }
                Ok(())
            }
        }
    }
}

/// The hand-authored suite, whose reference skews are all deliberate
/// differences and so must say what the reference does and whether it was
/// reported.
pub const REGRESSIONS_SUITE: &str = "orion-regressions";

/// The hand-authored suite of cases of features only Orion has, each with an
/// [`Case::orion_only`].
pub const ORION_ONLY_SUITE: &str = "orion-only";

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

    /// Checks the invariants the schema cannot express, among them that every
    /// case with a `reference_skew` carries [`REFERENCE_SKEW_TAG`], and that each
    /// case a [`KnownDifference`] names as `matching` exists, runs (a tier-1
    /// case not retired) and has no `reference_skew`.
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
            match (&case.orion_only, case.suite() == ORION_ONLY_SUITE) {
                (Some(f), true) if f.is_empty() => bail!("{}: empty orion_only", case.id),
                (Some(_), true) if case.reference_skew.is_some() => bail!(
                    "{}: an orion_only case has no reference to skew from; drop its reference_skew",
                    case.id
                ),
                (Some(_), true) | (None, false) => {}
                (None, true) => bail!(
                    "{}: a case of the {ORION_ONLY_SUITE} suite needs orion_only: the feature it tests",
                    case.id
                ),
                (Some(_), false) => bail!(
                    "{}: only cases of the {ORION_ONLY_SUITE} suite are orion_only",
                    case.id
                ),
            }
            if let Some(skew) = &case.reference_skew {
                skew.validate().with_context(|| case.id.clone())?;
                if !case.tags.iter().any(|t| t == REFERENCE_SKEW_TAG) {
                    bail!(
                        "{}: a case with a reference_skew needs the {REFERENCE_SKEW_TAG:?} tag",
                        case.id
                    );
                }
                if let ReferenceSkew::Difference(d) = skew {
                    for m in &d.matching {
                        match self.cases.iter().find(|c| &c.id == m) {
                            None => bail!("{}: matching case {m} is not in the corpus", case.id),
                            Some(c) if c.reference_skew.is_some() => bail!(
                                "{}: matching case {m} has a reference_skew; name a case settled by the reference",
                                case.id
                            ),
                            Some(c) if c.tier != 1 || c.retired.is_some() => bail!(
                                "{}: matching case {m} never runs, being retired or not tier 1; name a tier-1 case that `run` runs",
                                case.id
                            ),
                            Some(_) => {}
                        }
                    }
                }
                if case.suite() == REGRESSIONS_SUITE
                    && !matches!(skew, ReferenceSkew::Difference(_))
                {
                    bail!(
                        "{}: a hand-authored case's reference_skew must be a known difference: {{\"reason\", \"reference\", \"upstream\"}}",
                        case.id
                    );
                }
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

    /// Checks that `plan`, the text of `docs/orion/plan.md`, names each case of
    /// a [`KnownDifference`] and each of its `matching` cases in its
    /// [`KNOWN_DIFFERENCES_HEADING`] section, so no difference goes
    /// undocumented ([`check_plan_names`]).
    pub fn check_documented(&self, plan: &str) -> Result<()> {
        let mut ids: Vec<&str> = Vec::new();
        for case in &self.cases {
            if let Some(ReferenceSkew::Difference(d)) = &case.reference_skew {
                for id in std::iter::once(&case.id).chain(&d.matching) {
                    if !ids.contains(&id.as_str()) {
                        ids.push(id);
                    }
                }
            }
        }
        check_plan_names(plan, &ids)
    }
}

/// The text of `docs/orion/plan.md`, two levels above `parity_dir`, or an
/// empty string when there is none, which names no case.
pub fn read_plan(parity_dir: &Path) -> Result<String> {
    let path = parity_dir.join("../../docs/orion/plan.md");
    match fs::read_to_string(&path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(anyhow::Error::new(e).context(format!("reading {}", path.display()))),
    }
}

/// Checks that `plan`'s [`KNOWN_DIFFERENCES_HEADING`] section names each of
/// `ids`. A case id is named when it appears whole, as written in the corpus
/// or the tier-2 manifest, not as the start of a longer id.
pub fn check_plan_names(plan: &str, ids: &[&str]) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let section = known_differences_section(plan)
        .with_context(|| format!("the plan has no {KNOWN_DIFFERENCES_HEADING:?} section"))?;
    let missing: Vec<&str> = ids
        .iter()
        .copied()
        .filter(|id| !names(&section, id))
        .collect();
    if !missing.is_empty() {
        bail!(
            "the plan's known differences do not name {}; list each difference there with its fixtures",
            missing.join(", ")
        );
    }
    Ok(())
}

/// The lines of `plan`'s [`KNOWN_DIFFERENCES_HEADING`] section, up to the next
/// heading of its level or above.
fn known_differences_section(plan: &str) -> Option<String> {
    let mut lines = plan
        .lines()
        .skip_while(|l| l.trim_end() != KNOWN_DIFFERENCES_HEADING);
    lines.next()?;
    Some(
        lines
            .take_while(|l| !l.starts_with("## ") && !l.starts_with("### "))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// Whether `text` holds `id` whole, not as part of a longer id.
fn names(text: &str, id: &str) -> bool {
    let is_id = |c: char| c.is_ascii_alphanumeric() || "_-/".contains(c);
    text.match_indices(id).any(|(i, _)| {
        !text[..i].chars().next_back().is_some_and(is_id)
            && !text[i + id.len()..].chars().next().is_some_and(is_id)
    })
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

    /// A corpus of `s/match`, settled by the reference, and case `id` with
    /// `skew` as its `reference_skew` and `tags` as its tags.
    fn skewed(id: &str, skew: &str, tags: &str) -> String {
        format!(
            r#"{{"version":1,"cases":[
            {{"id":"s/match","tier":1,"source":{{"fixture":"m"}},"languages":["js"],"reference":"r","arguments":[]}},
            {{"id":"{id}","tier":1,"source":{{"fixture":"f"}},"languages":["js"],"reference":"r","arguments":[],
            "reference_skew":{skew},"tags":{tags}}}]}}"#
        )
    }

    fn case(id: &str, skew: &str) -> String {
        skewed(id, skew, r#"["reference-skew"]"#)
    }

    fn difference(upstream: &str, matching: &str) -> String {
        format!(
            r#"{{"reason":"Orion fails","reference":"writes a broken rule","upstream":"{upstream}","matching":{matching}}}"#
        )
    }

    #[test]
    fn reference_skews() {
        let matched = |upstream: &str| difference(upstream, r#"["s/match"]"#);
        let c = parse(&case("s/a", r#""older core""#)).unwrap();
        assert_eq!(
            c.cases[1].reference_skew.as_ref().unwrap().reason(),
            "older core"
        );
        let c = parse(&case("orion-regressions/a", &matched(NONE_FILED))).unwrap();
        assert_eq!(
            c.cases[1].reference_skew.as_ref().unwrap().reason(),
            "Orion fails"
        );
        for upstream in [
            "https://github.com/aspect-build/aspect-gazelle/issues/12",
            "https://github.com/aspect-build/aspect-gazelle/pull/3",
            "none filed yet (bazel-gazelle)",
        ] {
            assert!(
                parse(&case("s/a", &matched(upstream))).is_ok(),
                "{upstream}"
            );
        }
        for upstream in [
            "",
            "none",
            "none filed yet ()",
            "none filed yet (bazel gazelle)",
            "none filed yet(bazel-gazelle)",
            "none filed yet bazel-gazelle",
            "https://github.com/aspect-build/aspect-gazelle/issues/",
            "https://github.com/aspect-build/aspect-gazelle/issues/12#x",
            "https://github.com/other/repo/issues/12",
        ] {
            assert!(
                parse(&case("s/a", &matched(upstream))).is_err(),
                "{upstream}"
            );
        }
        assert!(parse(&case("orion-regressions/a", r#""free text""#)).is_err());
        assert!(parse(&case("s/a", r#""""#)).is_err());
        let missing =
            r#"{"reason":"Orion fails","upstream":"none filed yet","matching":["s/match"]}"#;
        assert!(parse(&case("s/a", missing)).is_err());
        let unknown = r#"{"reason":"a","reference":"b","upstream":"none filed yet","matching":["s/match"],"x":1}"#;
        assert!(parse(&case("s/a", unknown)).is_err());
    }

    #[test]
    fn orion_only_cases_are_the_orion_only_suite() {
        let case = |id: &str, extra: &str| {
            format!(
                r#"{{"version":1,"cases":[{{"id":"{id}","tier":1,"source":{{"fixture":"f"}},
                "languages":["test_glob"],"reference":"aspect-gazelle","arguments":[]{extra}}}]}}"#
            )
        };
        let only = r#","orion_only":"glob() values""#;
        let c = parse(&case("orion-only/a", only)).unwrap();
        assert_eq!(c.cases[0].orion_only.as_deref(), Some("glob() values"));
        for (id, extra, want) in [
            ("orion-only/a", "", "needs orion_only"),
            ("orion-only/a", r#","orion_only":"""#, "empty orion_only"),
            ("s/a", only, "only cases of the orion-only suite"),
            (
                "orion-only/a",
                r#","orion_only":"x","reference_skew":"y","tags":["reference-skew"]"#,
                "no reference to skew from",
            ),
        ] {
            let err = format!("{:#}", parse(&case(id, extra)).unwrap_err());
            assert!(err.contains(want), "{id} {extra}: {err}");
        }
    }

    #[test]
    fn reference_skews_carry_the_tag() {
        for skew in [r#""older core""#, &difference(NONE_FILED, r#"["s/match"]"#)] {
            assert!(parse(&skewed("s/a", skew, "[]")).is_err(), "{skew}");
            assert!(
                parse(&skewed("s/a", skew, r#"["other"]"#)).is_err(),
                "{skew}"
            );
        }
    }

    #[test]
    fn known_differences_name_a_matching_case() {
        let err = |matching: &str| {
            format!(
                "{:#}",
                parse(&case("s/a", &difference(NONE_FILED, matching))).unwrap_err()
            )
        };
        assert!(err("[]").contains("needs a matching case"));
        assert!(err(r#"["s/gone"]"#).contains("s/gone is not in the corpus"));
        assert!(err(r#"["s/a"]"#).contains("s/a has a reference_skew"));
        let retired = format!(
            r#"{{"version":1,"cases":[
            {{"id":"s/old","tier":1,"source":{{"fixture":"o"}},"languages":["js"],"reference":"r","arguments":[],"retired":"a dropped API"}},
            {{"id":"s/a","tier":1,"source":{{"fixture":"f"}},"languages":["js"],"reference":"r","arguments":[],
            "reference_skew":{},"tags":["reference-skew"]}}]}}"#,
            difference(NONE_FILED, r#"["s/old"]"#)
        );
        let e = format!("{:#}", parse(&retired).unwrap_err());
        assert!(e.contains("matching case s/old never runs"), "{e}");
        assert!(
            parse(&case(
                "s/a",
                &difference(NONE_FILED, r#"["s/match","s/match"]"#)
            ))
            .is_ok()
        );
        let no_matching = r#"{"reason":"a","reference":"b","upstream":"none filed yet"}"#;
        assert!(parse(&case("s/a", no_matching)).is_err());
    }

    #[test]
    fn plan_documents_each_known_difference() {
        let c = parse(&case("s/a", &difference(NONE_FILED, r#"["s/match"]"#))).unwrap();
        let plan = |section: &str| {
            format!(
                "# Plan\n\n### Known differences\n\n{section}\n\n### Scoreboard\n\n`s/a` `s/match`\n"
            )
        };
        assert!(
            c.check_documented(&plan("- **x.** `s/a`, and `s/match`."))
                .is_ok()
        );
        let err = c.check_documented(&plan("- **x.** `s/a`.")).unwrap_err();
        assert!(err.to_string().contains("do not name s/match"), "{err}");
        let err = c
            .check_documented(&plan("- **x.** `s/match`."))
            .unwrap_err();
        assert!(err.to_string().contains("do not name s/a"), "{err}");
        assert!(c.check_documented(&plan("`s/a_other` `s/match`")).is_err());
        assert!(c.check_documented(&plan("`x-s/a` `s/match`")).is_err());
        assert!(c.check_documented("`s/a` `s/match`").is_err());
        let plain = parse(&case("s/a", r#""older core""#)).unwrap();
        assert!(plain.check_documented("").is_ok());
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
