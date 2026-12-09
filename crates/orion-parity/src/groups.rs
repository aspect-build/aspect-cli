//! Grouping failures by signature, so agents fix causes rather than cases.
//!
//! A signature is a tuple over chosen dimensions. Each mismatch of a failing case
//! (or `error` for a case that could not run; skipped cases are left out)
//! yields one signature, or one per directive when grouping by directive, and a
//! group counts the distinct cases that have its signature. Groups rank by case
//! count, then by signature.
//!
//! Each group has a stable id, [`group_id`] of its dimensions and signature, so
//! tools that track groups across runs (the agent loop in `orion/parity/loop/`)
//! can key on it: the same signature under the same dimensions always has the
//! same id, whichever cases it holds.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use anyhow::{Result, bail};
use serde::Serialize;

use crate::corpus::Corpus;
use crate::runner::{CaseResult, Status};

/// One dimension of a failure signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dim {
    /// The case's suite.
    Suite,
    /// The case's languages, joined with `+`.
    Language,
    /// The mismatch shape, such as `rule-missing`.
    Shape,
    /// The rule kind involved.
    Kind,
    /// The attribute or loaded module involved.
    Attr,
    /// A directive the case's input BUILD files use.
    Directive,
}

impl FromStr for Dim {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Dim> {
        Ok(match s {
            "suite" => Dim::Suite,
            "language" => Dim::Language,
            "shape" => Dim::Shape,
            "kind" => Dim::Kind,
            "attr" => Dim::Attr,
            "directive" => Dim::Directive,
            _ => bail!(
                "unknown dimension {s:?} (want suite, language, shape, kind, attr or directive)"
            ),
        })
    }
}

impl Dim {
    pub fn name(self) -> &'static str {
        match self {
            Dim::Suite => "suite",
            Dim::Language => "language",
            Dim::Shape => "shape",
            Dim::Kind => "kind",
            Dim::Attr => "attr",
            Dim::Directive => "directive",
        }
    }
}

/// Parses a comma-separated dimension list.
pub fn parse_dims(s: &str) -> Result<Vec<Dim>> {
    let dims: Vec<Dim> = s
        .split(',')
        .map(|d| d.trim().parse())
        .collect::<Result<_>>()?;
    if dims.is_empty() {
        bail!("no dimensions");
    }
    Ok(dims)
}

/// The default grouping: suite, shape, kind, attr.
pub const DEFAULT_DIMS: &str = "suite,shape,kind,attr";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Group {
    /// [`group_id`] of the dimensions and the signature.
    pub id: String,
    /// One value per dimension; `-` where the dimension does not apply.
    pub signature: Vec<String>,
    pub cases: usize,
    /// The first few case ids, sorted.
    pub examples: Vec<String>,
    /// Every case with the signature, sorted.
    pub members: Vec<String>,
    /// The members' suites, sorted and unique.
    pub suites: Vec<String>,
    /// The members' language lists, each joined with `+`, sorted and unique.
    pub languages: Vec<String>,
    /// The members' tiers, sorted and unique; empty until [`annotate`] fills it
    /// from the corpus.
    pub tiers: Vec<u8>,
    /// The held-out members, sorted; filled by [`annotate`].
    pub holdout: Vec<String>,
}

/// The stable id of the group with `signature` under `dims`: the 64-bit FNV-1a
/// hash of the dimension names joined with `,`, a newline, and the signature
/// values joined with newlines, as 16 lowercase hex digits.
/// `orion/parity/loop/loop.py` computes formatter group ids the same way.
pub fn group_id(dims: &[Dim], signature: &[String]) -> String {
    let names: Vec<&str> = dims.iter().map(|d| d.name()).collect();
    let text = format!("{}\n{}", names.join(","), signature.join("\n"));
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Fills each group's `tiers` and `holdout` from `corpus`. Members the corpus
/// does not list are left out of both.
pub fn annotate(groups: &mut [Group], corpus: &Corpus) {
    let cases: BTreeMap<String, (u8, bool)> = corpus
        .cases
        .iter()
        .map(|c| (c.id.clone(), (c.tier, c.holdout)))
        .collect();
    annotate_with(groups, &cases);
}

/// Fills each group's `tiers` and `holdout` from `cases`, case id to tier and
/// whether it is held out. Members `cases` does not list are left out of both.
pub fn annotate_with(groups: &mut [Group], cases: &BTreeMap<String, (u8, bool)>) {
    for g in groups {
        let mut tiers = BTreeSet::new();
        g.holdout.clear();
        for m in &g.members {
            if let Some(&(tier, holdout)) = cases.get(m) {
                tiers.insert(tier);
                if holdout {
                    g.holdout.push(m.clone());
                }
            }
        }
        g.tiers = tiers.into_iter().collect();
    }
}

/// How many example ids a group keeps.
const EXAMPLES: usize = 3;

/// Ranks the failure groups of `results` by `dims`.
pub fn group(results: &[CaseResult], dims: &[Dim]) -> Vec<Group> {
    let mut by_sig: BTreeMap<Vec<String>, BTreeSet<&str>> = BTreeMap::new();
    let by_id: BTreeMap<&str, &CaseResult> = results.iter().map(|c| (c.id.as_str(), c)).collect();
    for case in results
        .iter()
        .filter(|c| matches!(c.status, Status::Fail | Status::Error))
    {
        let directives: Vec<&str> = if dims.contains(&Dim::Directive) && !case.directives.is_empty()
        {
            case.directives.iter().map(String::as_str).collect()
        } else {
            vec!["-"]
        };
        let mismatches: Vec<(&str, Option<&str>, Option<&str>)> = if case.status == Status::Error {
            vec![("error", None, None)]
        } else {
            case.mismatches
                .iter()
                .map(|m| (m.shape.as_str(), m.kind.as_deref(), m.attr.as_deref()))
                .collect()
        };
        for (shape, kind, attr) in mismatches {
            for directive in &directives {
                let sig = dims
                    .iter()
                    .map(|d| match d {
                        Dim::Suite => case.suite.clone(),
                        Dim::Language => case.languages.join("+"),
                        Dim::Shape => shape.to_string(),
                        Dim::Kind => kind.unwrap_or("-").to_string(),
                        Dim::Attr => attr.unwrap_or("-").to_string(),
                        Dim::Directive => directive.to_string(),
                    })
                    .collect();
                by_sig.entry(sig).or_default().insert(&case.id);
            }
        }
    }
    let mut groups: Vec<Group> = by_sig
        .into_iter()
        .map(|(signature, ids)| {
            let members: Vec<&CaseResult> = ids.iter().map(|id| by_id[id]).collect();
            let unique = |f: &dyn Fn(&CaseResult) -> String| -> Vec<String> {
                let set: BTreeSet<String> = members.iter().map(|c| f(c)).collect();
                set.into_iter().collect()
            };
            Group {
                id: group_id(dims, &signature),
                cases: ids.len(),
                examples: ids.iter().take(EXAMPLES).map(|s| s.to_string()).collect(),
                members: ids.iter().map(|s| s.to_string()).collect(),
                suites: unique(&|c| c.suite.clone()),
                languages: unique(&|c| c.languages.join("+")),
                tiers: Vec::new(),
                holdout: Vec::new(),
                signature,
            }
        })
        .collect();
    groups.sort_by(|a, b| {
        b.cases
            .cmp(&a.cases)
            .then_with(|| a.signature.cmp(&b.signature))
    });
    groups
}

/// Renders `groups` as a ranked, aligned text table.
pub fn table(groups: &[Group], dims: &[Dim]) -> String {
    let mut header: Vec<String> = vec!["#".into(), "cases".into()];
    header.extend(dims.iter().map(|d| d.name().to_string()));
    header.push("examples".into());
    let rows: Vec<Vec<String>> = groups
        .iter()
        .enumerate()
        .map(|(i, g)| {
            let mut row = vec![(i + 1).to_string(), g.cases.to_string()];
            row.extend(g.signature.iter().cloned());
            row.push(g.examples.join(" "));
            row
        })
        .collect();
    let widths: Vec<usize> = (0..header.len())
        .map(|c| {
            rows.iter()
                .map(|r| r[c].len())
                .chain([header[c].len()])
                .max()
                .unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for row in std::iter::once(&header).chain(rows.iter()) {
        let cells: Vec<String> = row
            .iter()
            .enumerate()
            .map(|(c, v)| {
                if c + 1 == row.len() {
                    v.clone()
                } else {
                    format!("{v:<w$}", w = widths[c])
                }
            })
            .collect();
        out.push_str(cells.join("  ").trim_end());
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compare::{Mismatch, Shape};

    fn mismatch(shape: Shape, kind: Option<&str>, attr: Option<&str>) -> Mismatch {
        Mismatch {
            shape,
            path: Some("BUILD".into()),
            kind: kind.map(String::from),
            attr: attr.map(String::from),
        }
    }

    fn case(
        id: &str,
        status: Status,
        mismatches: Vec<Mismatch>,
        directives: &[&str],
    ) -> CaseResult {
        CaseResult {
            id: id.into(),
            suite: id.split('/').next().unwrap().into(),
            languages: vec!["proto".into(), "go".into()],
            reference: "r".into(),
            status,
            mismatches,
            stdout_match: None,
            stderr_match: None,
            directives: directives.iter().map(|d| d.to_string()).collect(),
            error: None,
            failure_codes: Vec::new(),
            stderr_mismatches: Vec::new(),
            millis: 0,
        }
    }

    fn sample() -> Vec<CaseResult> {
        let lib = || mismatch(Shape::RuleMissing, Some("go_library"), None);
        vec![
            case("go/a", Status::Fail, vec![lib(), lib()], &["prefix"]),
            case(
                "go/b",
                Status::Fail,
                vec![
                    lib(),
                    mismatch(Shape::AttrDiffers, Some("go_test"), Some("deps")),
                ],
                &[],
            ),
            case("go/c", Status::Fail, vec![lib()], &["prefix", "resolve"]),
            case("go/d", Status::Pass, vec![], &["prefix"]),
            case("py/e", Status::Error, vec![], &[]),
        ]
    }

    #[test]
    fn ranks_by_distinct_cases() {
        let g = group(&sample(), &parse_dims(DEFAULT_DIMS).unwrap());
        assert_eq!(
            g[0].signature,
            vec!["go", "rule-missing", "go_library", "-"]
        );
        assert_eq!(g[0].cases, 3);
        assert_eq!(g[0].examples, vec!["go/a", "go/b", "go/c"]);
        let sigs: Vec<_> = g.iter().map(|g| (g.signature.join(" "), g.cases)).collect();
        assert_eq!(
            sigs[1..],
            [
                ("go attr-differs go_test deps".to_string(), 1),
                ("py error - -".to_string(), 1)
            ]
        );
    }

    #[test]
    fn groups_by_directive_and_language() {
        let dims = parse_dims("language,directive").unwrap();
        let g = group(&sample(), &dims);
        let sigs: Vec<_> = g.iter().map(|g| (g.signature.join(" "), g.cases)).collect();
        assert_eq!(
            sigs,
            [
                ("proto+go -".to_string(), 2),
                ("proto+go prefix".to_string(), 2),
                ("proto+go resolve".to_string(), 1),
            ]
        );
    }

    #[test]
    fn groups_carry_members_and_stable_ids() {
        let dims = parse_dims(DEFAULT_DIMS).unwrap();
        let g = group(&sample(), &dims);
        assert_eq!(g[0].members, vec!["go/a", "go/b", "go/c"]);
        assert_eq!(g[0].suites, vec!["go"]);
        assert_eq!(g[0].languages, vec!["proto+go"]);
        assert_eq!(g[0].id, group_id(&dims, &g[0].signature));
        let fewer = group(&sample()[..1], &dims);
        assert_eq!(fewer[0].signature, g[0].signature);
        assert_eq!(
            fewer[0].id, g[0].id,
            "the id does not depend on the members"
        );
        let other = parse_dims("suite,shape").unwrap();
        assert_ne!(group(&sample(), &other)[0].id, g[0].id);
    }

    /// The same value `orion/parity/loop/test_loop.py` expects of its own
    /// implementation, so the two stay in step.
    #[test]
    fn group_id_is_fnv1a_of_dims_and_signature() {
        let dims = parse_dims("suite,shape").unwrap();
        let sig = vec!["go".to_string(), "rule-missing".to_string()];
        assert_eq!(group_id(&dims, &sig), "f03298bafe431d1f");
    }

    #[test]
    fn annotate_fills_tiers_and_holdout() {
        let corpus: Corpus = serde_json::from_str(
            r#"{"version":1,"cases":[
            {"id":"go/a","tier":1,"source":{"fixture":"f"},"languages":["go"],"reference":"r","arguments":[]},
            {"id":"go/b","tier":1,"source":{"fixture":"f"},"languages":["go"],"reference":"r","arguments":[],"holdout":true}]}"#,
        )
        .unwrap();
        let mut g = group(&sample(), &parse_dims(DEFAULT_DIMS).unwrap());
        annotate(&mut g, &corpus);
        assert_eq!(g[0].tiers, vec![1]);
        assert_eq!(g[0].holdout, vec!["go/b"]);
        let py = g.iter().find(|g| g.suites == ["py"]).unwrap();
        assert!(py.tiers.is_empty() && py.holdout.is_empty());
    }

    #[test]
    fn rejects_unknown_dims() {
        assert!(parse_dims("suite,colour").is_err());
    }

    #[test]
    fn table_aligns_columns() {
        let dims = parse_dims("suite,shape").unwrap();
        let t = table(&group(&sample(), &dims), &dims);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines[0], "#  cases  suite  shape         examples");
        assert_eq!(lines[1], "1  3      go     rule-missing  go/a go/b go/c");
    }
}
