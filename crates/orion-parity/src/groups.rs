//! Grouping failures by signature, so agents fix causes rather than cases.
//!
//! A signature is a tuple over chosen dimensions. Each mismatch of a failing case
//! (or `error` for a case that could not run; skipped cases are left out)
//! yields one signature, or one per directive when grouping by directive, and a
//! group counts the distinct cases that have its signature. Groups rank by case
//! count, then by signature.

use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;

use anyhow::{Result, bail};
use serde::Serialize;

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
    /// One value per dimension; `-` where the dimension does not apply.
    pub signature: Vec<String>,
    pub cases: usize,
    /// The first few case ids, sorted.
    pub examples: Vec<String>,
}

/// How many example ids a group keeps.
const EXAMPLES: usize = 3;

/// Ranks the failure groups of `results` by `dims`.
pub fn group(results: &[CaseResult], dims: &[Dim]) -> Vec<Group> {
    let mut by_sig: BTreeMap<Vec<String>, BTreeSet<&str>> = BTreeMap::new();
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
        .map(|(signature, ids)| Group {
            signature,
            cases: ids.len(),
            examples: ids.iter().take(EXAMPLES).map(|s| s.to_string()).collect(),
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
