//! Holding a run's messages to the reference's by cause, not by wording.
//!
//! Each run's stderr becomes a set of [`Diagnostic`]s: a severity (`error`
//! or `warning`), a class naming the cause (such as `unresolved-import`)
//! and, where the message names one, the directory it is about. Both sides
//! come from `orion/parity/stderr.json` ([`Tables`]):
//!
//! - The reference's, from its stderr, by the recognisers of the components
//!   its binary holds (`binaries`): one table per reference generator
//!   (`references`), each a list of patterns with the severity and class a
//!   matching line has and how to read the subject from it (`subject`: a
//!   `path`, a file or directory, or a `label`). A `header` pattern sets the
//!   severity (and subject) of the `context` lines after it, as a validation
//!   block lists its errors under one line saying whether they fail the run.
//!   Lines no pattern matches are not compared: they are free-form logs, or
//!   causes not compared yet (`unclassified` says which and why).
//! - Orion's, from the run's structured diagnostics
//!   ([`orion_core::failure::Diagnostic`]), never its text: the class of each
//!   code (`orion`, where `*/<name>` stands for any language), an error,
//!   failing or critical error being `error`, and a warning or a coded `info`
//!   line (what Gazelle's `log.Print` lines are) `warning`. A code without a
//!   class is not compared.
//!
//! [`compare`] fails a case on a severity and class one side has and the
//! other does not, and, where both sides name subjects for it, on a subject
//! one side names and the other does not: an `stderr-missing` mismatch for
//! what only the reference reports, `stderr-extra` for what only Orion
//! reports. `known_differences` in the table allows a severity and class on
//! one side for a reference binary, with the reason, and a case's
//! `stderr_skew` the classes it names, with the reason.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::compare::{Mismatch, Shape};

/// The table file, under `orion/parity`.
pub const FILE: &str = "stderr.json";

/// How serious a diagnostic is.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
        }
    }
}

/// One message, by cause.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Diagnostic {
    pub severity: Severity,
    pub class: String,
    /// The directory the message is about, relative to the case root (`""`
    /// for the root), when it names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
}

/// Whether stderr mismatches fail a case or are only listed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Mode {
    /// List them in the results without failing the case, to diagnose them.
    Report,
    /// Fail the case on them: what the branch gates on.
    #[default]
    Enforce,
}

/// The comparison a run makes: the tables and the mode.
pub struct Check {
    pub tables: Tables,
    pub mode: Mode,
}

impl Check {
    pub fn load(parity_dir: &Path, mode: Mode) -> Result<Check> {
        Ok(Check {
            tables: Tables::load(parity_dir)?,
            mode,
        })
    }
}

/// What a recogniser reads a line's subject as.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum SubjectKind {
    /// A file or directory path, absolute under the case root or relative
    /// to it.
    Path,
    /// A Bazel label, whose package is the subject.
    Label,
}

/// A line's severity in a recogniser: its own, or the last header's.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum LineSeverity {
    Error,
    Warning,
    Context,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleSpec {
    pattern: String,
    #[serde(default)]
    severity: Option<LineSeverity>,
    #[serde(default)]
    class: Option<String>,
    /// A header's severity, for the `context` lines after it.
    #[serde(default)]
    header: Option<Severity>,
    #[serde(default)]
    subject: Option<SubjectKind>,
}

/// A reference line that no recogniser reads, and why.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Unclassified {
    reference: String,
    example: String,
    why: String,
}

/// A severity and class one side reports for a reference binary that the
/// other does not, allowed with its reason.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KnownDifference {
    pub reference: String,
    /// `orion` or `reference`: the side that reports it.
    pub side: Side,
    pub severity: Severity,
    pub class: String,
    pub reason: String,
}

/// Which side of a comparison reports a diagnostic.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Orion,
    Reference,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TableFile {
    version: u32,
    classes: BTreeMap<String, String>,
    orion: BTreeMap<String, String>,
    references: BTreeMap<String, Vec<RuleSpec>>,
    binaries: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    unclassified: Vec<Unclassified>,
    #[serde(default)]
    known_differences: Vec<KnownDifference>,
}

struct Rule {
    re: Regex,
    spec: RuleSpec,
}

/// The loaded `stderr.json`.
pub struct Tables {
    classes: BTreeMap<String, String>,
    orion: BTreeMap<String, String>,
    references: BTreeMap<String, Vec<Rule>>,
    binaries: BTreeMap<String, Vec<String>>,
    known: Vec<KnownDifference>,
}

impl Tables {
    pub fn load(parity_dir: &Path) -> Result<Tables> {
        let path = parity_dir.join(FILE);
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        Tables::parse(&text).with_context(|| format!("in {}", path.display()))
    }

    /// The tables of `text`, checked: every class named is declared, every
    /// pattern compiles and is either a header or a line with a class and a
    /// severity, and every binary names tables that exist.
    fn parse(text: &str) -> Result<Tables> {
        let f: TableFile = serde_json::from_str(text)?;
        if f.version != 1 {
            bail!("version {} is not 1", f.version);
        }
        let class_ok = |c: &str| -> Result<()> {
            if !f.classes.contains_key(c) {
                bail!("class {c:?} is not declared in classes");
            }
            Ok(())
        };
        for c in f.orion.values() {
            class_ok(c)?;
        }
        for k in &f.known_differences {
            class_ok(&k.class)?;
            if !f.binaries.contains_key(&k.reference) {
                bail!(
                    "known difference for {:?}, which binaries does not list",
                    k.reference
                );
            }
        }
        let mut references = BTreeMap::new();
        for (name, specs) in &f.references {
            let mut rules = Vec::new();
            for spec in specs {
                match (&spec.header, &spec.class, &spec.severity) {
                    (Some(_), None, None) => {}
                    (None, Some(c), Some(_)) => class_ok(c)?,
                    _ => bail!(
                        "{name}: {:?} needs either a header severity or a class and a severity",
                        spec.pattern
                    ),
                }
                let re = Regex::new(&spec.pattern)
                    .with_context(|| format!("{name}: pattern {:?}", spec.pattern))?;
                if spec.subject.is_some() != re.capture_names().any(|n| n == Some("subject")) {
                    bail!(
                        "{name}: {:?} needs a subject group exactly when it reads a subject",
                        spec.pattern
                    );
                }
                rules.push(Rule {
                    re,
                    spec: spec.clone(),
                });
            }
            references.insert(name.clone(), rules);
        }
        for (binary, parts) in &f.binaries {
            for p in parts {
                if !references.contains_key(p) {
                    bail!("binary {binary:?} names {p:?}, which references does not have");
                }
            }
        }
        for u in &f.unclassified {
            if !references.contains_key(&u.reference) || u.why.is_empty() {
                bail!(
                    "unclassified {:?} needs a known reference and a why",
                    u.example
                );
            }
        }
        Ok(Tables {
            classes: f.classes,
            orion: f.orion,
            references,
            binaries: f.binaries,
            known: f.known_differences,
        })
    }

    /// The diagnostics of `stderr`, a run of the reference binary
    /// `reference` on the case rooted at `root`. Fails for a binary the
    /// tables do not list.
    pub fn reference(
        &self,
        reference: &str,
        stderr: &str,
        root: &Path,
    ) -> Result<BTreeSet<Diagnostic>> {
        let parts = self
            .binaries
            .get(reference)
            .with_context(|| format!("{FILE} lists no recognisers for {reference:?}"))?;
        let rules: Vec<&Rule> = parts.iter().flat_map(|p| &self.references[p]).collect();
        let mut out = BTreeSet::new();
        let mut context: (Severity, Option<String>) = (Severity::Error, None);
        for line in stderr.lines() {
            let Some((rule, caps)) = rules
                .iter()
                .find_map(|r| r.re.captures(line).map(|c| (r, c)))
            else {
                continue;
            };
            let subject = rule
                .spec
                .subject
                .zip(caps.name("subject"))
                .and_then(|(kind, m)| subject(kind, m.as_str(), root));
            if let Some(sev) = rule.spec.header {
                context = (sev, subject);
                continue;
            }
            let (severity, subject) = match rule.spec.severity.expect("checked at load") {
                LineSeverity::Error => (Severity::Error, subject),
                LineSeverity::Warning => (Severity::Warning, subject),
                LineSeverity::Context => (context.0, subject.or_else(|| context.1.clone())),
            };
            out.insert(Diagnostic {
                severity,
                class: rule.spec.class.clone().expect("checked at load"),
                subject,
            });
        }
        Ok(out)
    }

    /// The class of Orion's code `code`: its own entry, else its language's
    /// wildcard `*/<name>`.
    fn class_of(&self, code: &str) -> Option<&String> {
        self.orion.get(code).or_else(|| {
            let (_, name) = code.split_once('/')?;
            self.orion.get(&format!("*/{name}"))
        })
    }

    /// The diagnostics of Orion's structured `diags`.
    pub fn orion(&self, diags: &[orion_core::failure::Diagnostic]) -> BTreeSet<Diagnostic> {
        use orion_core::failure::Level;
        diags
            .iter()
            .filter_map(|d| {
                Some(Diagnostic {
                    severity: match d.level {
                        Level::Error => Severity::Error,
                        Level::Warning | Level::Info => Severity::Warning,
                    },
                    class: self.class_of(&d.code)?.clone(),
                    subject: d.subject.clone(),
                })
            })
            .collect()
    }

    /// The mismatches between `want`, the reference's diagnostics for the
    /// reference binary `reference`, and `got`, the engine's, less those the
    /// table's known differences allow and those of the classes in `skewed`.
    /// Fails when `skewed` names a class the table does not declare.
    pub fn compare(
        &self,
        reference: &str,
        want: &BTreeSet<Diagnostic>,
        got: &BTreeSet<Diagnostic>,
        skewed: &[String],
    ) -> Result<Vec<Mismatch>> {
        if let Some(c) = skewed.iter().find(|c| !self.classes.contains_key(*c)) {
            bail!("stderr_skew names {c:?}, which {FILE} does not declare");
        }
        let allowed = |side: Side, d: &Diagnostic| {
            skewed.contains(&d.class)
                || self.known.iter().any(|k| {
                    k.reference == reference
                        && k.side == side
                        && k.severity == d.severity
                        && k.class == d.class
                })
        };
        Ok(compare(want, got)
            .into_iter()
            .filter(|(side, d)| !allowed(*side, d))
            .map(|(side, d)| Mismatch {
                shape: match side {
                    Side::Reference => Shape::StderrMissing,
                    Side::Orion => Shape::StderrExtra,
                },
                path: d.subject,
                kind: Some(d.class),
                attr: Some(d.severity.as_str().to_owned()),
            })
            .collect())
    }
}

/// Prints the stderr mismatches `cases` list apart (report mode): a line
/// per mismatch, then how many cases have one; nothing when none has.
pub fn print_report(cases: &[crate::runner::CaseResult]) {
    let with: Vec<&crate::runner::CaseResult> = cases
        .iter()
        .filter(|c| !c.stderr_mismatches.is_empty())
        .collect();
    if with.is_empty() {
        return;
    }
    for c in &with {
        for m in &c.stderr_mismatches {
            println!(
                "stderr: {}: {} {} {}{}",
                c.id,
                m.shape.as_str(),
                m.attr.as_deref().unwrap_or(""),
                m.kind.as_deref().unwrap_or(""),
                m.path
                    .as_deref()
                    .map(|p| format!(" in //{p}"))
                    .unwrap_or_default()
            );
        }
    }
    println!(
        "stderr: {} of {} cases report messages that differ by cause from the reference's (report only)",
        with.len(),
        cases.len()
    );
}

/// What only one side of `want` (the reference's) and `got` (the engine's)
/// reports, with the side: every diagnostic of a severity and class the
/// other side lacks, and, where both sides name subjects for a severity and
/// class, each subject only one side names.
pub fn compare(want: &BTreeSet<Diagnostic>, got: &BTreeSet<Diagnostic>) -> Vec<(Side, Diagnostic)> {
    let group = |set: &'_ BTreeSet<Diagnostic>| {
        let mut m: BTreeMap<(Severity, String), Vec<Diagnostic>> = BTreeMap::new();
        for d in set {
            m.entry((d.severity, d.class.clone()))
                .or_default()
                .push(d.clone());
        }
        m
    };
    let (w, g) = (group(want), group(got));
    let keys: BTreeSet<&(Severity, String)> = w.keys().chain(g.keys()).collect();
    let mut out = Vec::new();
    for key in keys {
        let (wd, gd) = (w.get(key), g.get(key));
        match (wd, gd) {
            (Some(wd), None) => out.extend(wd.iter().map(|d| (Side::Reference, d.clone()))),
            (None, Some(gd)) => out.extend(gd.iter().map(|d| (Side::Orion, d.clone()))),
            (Some(wd), Some(gd)) => {
                let subjects = |ds: &[Diagnostic]| -> BTreeSet<String> {
                    ds.iter().filter_map(|d| d.subject.clone()).collect()
                };
                let (ws, gs) = (subjects(wd), subjects(gd));
                if ws.is_empty() || gs.is_empty() {
                    continue;
                }
                let at = |side, s: &String| {
                    (
                        side,
                        Diagnostic {
                            severity: key.0,
                            class: key.1.clone(),
                            subject: Some(s.clone()),
                        },
                    )
                };
                out.extend(ws.difference(&gs).map(|s| at(Side::Reference, s)));
                out.extend(gs.difference(&ws).map(|s| at(Side::Orion, s)));
            }
            (None, None) => unreachable!("a key comes from one side"),
        }
    }
    out
}

/// The directory a reference line's subject `text` names, of `kind`, in the
/// case rooted at `root`; None when it is outside the case.
fn subject(kind: SubjectKind, text: &str, root: &Path) -> Option<String> {
    let text = text.trim_matches('"').trim_end_matches(':');
    match kind {
        SubjectKind::Label => {
            let rest = match text.split_once("//") {
                Some((_, rest)) => rest,
                None if text.starts_with('@') => "",
                None => return None,
            };
            Some(rest.split_once(':').map_or(rest, |(pkg, _)| pkg).to_owned())
        }
        SubjectKind::Path => {
            let root_text = root.display().to_string();
            let rel = if let Some(r) = text.strip_prefix(crate::fixture::WORKSPACE_PATH) {
                r
            } else if let Some(r) = text.strip_prefix(root_text.as_str()) {
                r
            } else if text.starts_with('/') {
                return None;
            } else {
                text
            };
            let rel = rel.trim_start_matches('/').trim_end_matches('/');
            Some(orion_core::failure::subject_of(root, rel))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(severity: Severity, class: &str, subject: Option<&str>) -> Diagnostic {
        Diagnostic {
            severity,
            class: class.into(),
            subject: subject.map(str::to_owned),
        }
    }

    const TABLE: &str = r#"{
      "version": 1,
      "classes": {"merge": "m", "import": "i"},
      "orion": {"core/unmergeable-expression": "merge", "*/unknown-dependency": "import"},
      "references": {
        "g": [
          {"pattern": "^gazelle: (?P<subject>\\S+):\\d+\\.\\d+-\\d+\\.\\d+: could not merge expression$", "severity": "warning", "class": "merge", "subject": "path"},
          {"pattern": "^(?:Warning: )?Failed to validate dependencies for target (?P<subject>\\S+):$", "header": "error", "subject": "label"},
          {"pattern": "^Warning: Failed", "header": "warning"},
          {"pattern": "is an unknown dependency$", "severity": "context", "class": "import"}
        ]
      },
      "binaries": {"ref": ["g"]},
      "known_differences": [{"reference": "ref", "side": "orion", "severity": "warning", "class": "import", "reason": "r"}]
    }"#;

    #[test]
    fn reads_reference_lines_by_class_with_headers_and_subjects() {
        let t = Tables::parse(TABLE).unwrap();
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("a/b")).unwrap();
        let stderr = format!(
            "gazelle: %WORKSPACEPATH%/a/b/BUILD.bazel:3.4-3.9: could not merge expression\n\
             gazelle: something free-form\n\
             Failed to validate dependencies for target \"//x:y\":\n\
             \n\
             Import \"z\" from \"a.ts\" is an unknown dependency\n\
             gazelle: {}/a/BUILD:1.1-1.2: could not merge expression\n",
            root.path().display()
        );
        let got = t.reference("ref", &stderr, root.path()).unwrap();
        assert_eq!(
            got.into_iter().collect::<Vec<_>>(),
            [
                d(Severity::Error, "import", Some("x")),
                d(Severity::Warning, "merge", Some("a")),
                d(Severity::Warning, "merge", Some("a/b")),
            ]
        );
        assert!(t.reference("other", "", root.path()).is_err());
    }

    #[test]
    fn reads_orion_diagnostics_by_code_never_text() {
        use orion_core::failure::{Diagnostic as O, Level};
        let t = Tables::parse(TABLE).unwrap();
        let o = |level, code: &str| O {
            level,
            code: code.into(),
            subject: Some("a".into()),
        };
        let got = t.orion(&[
            o(Level::Info, "core/unmergeable-expression"),
            o(Level::Error, "js/unknown-dependency"),
            o(Level::Error, "js/name-clash"),
        ]);
        assert_eq!(
            got.into_iter().collect::<Vec<_>>(),
            [
                d(Severity::Error, "import", Some("a")),
                d(Severity::Warning, "merge", Some("a")),
            ]
        );
    }

    #[test]
    fn fails_on_a_class_or_subject_one_side_lacks() {
        let t = Tables::parse(TABLE).unwrap();
        let want = BTreeSet::from([
            d(Severity::Warning, "merge", Some("a")),
            d(Severity::Error, "import", None),
        ]);
        let same_class_no_subject = BTreeSet::from([
            d(Severity::Warning, "merge", None),
            d(Severity::Error, "import", Some("q")),
        ]);
        assert!(
            t.compare("ref", &want, &same_class_no_subject, &[])
                .unwrap()
                .is_empty()
        );

        let got = BTreeSet::from([
            d(Severity::Warning, "merge", Some("b")),
            d(Severity::Warning, "import", None),
        ]);
        let shapes: Vec<(Shape, Option<String>, Option<String>, Option<String>)> = t
            .compare("ref", &want, &got, &[])
            .unwrap()
            .into_iter()
            .map(|m| (m.shape, m.path, m.kind, m.attr))
            .collect();
        let s = |v: &str| Some(v.to_owned());
        assert_eq!(
            shapes,
            [
                (Shape::StderrMissing, None, s("import"), s("error")),
                (Shape::StderrMissing, s("a"), s("merge"), s("warning")),
                (Shape::StderrExtra, s("b"), s("merge"), s("warning")),
            ],
            "the Orion-only warning import is a known difference"
        );
        assert_eq!(
            t.compare("ref", &want, &got, &["merge".into(), "import".into()])
                .unwrap(),
            []
        );
        assert!(t.compare("ref", &want, &got, &["nope".into()]).is_err());
    }

    #[test]
    fn refuses_a_table_with_undeclared_classes_or_bad_rules() {
        let bad = TABLE.replace(
            "\"class\": \"merge\", \"subject\"",
            "\"class\": \"nope\", \"subject\"",
        );
        assert!(Tables::parse(&bad).is_err());
        let bad = TABLE.replace(
            "\"header\": \"warning\"",
            "\"header\": \"warning\", \"class\": \"merge\"",
        );
        assert!(Tables::parse(&bad).is_err());
        let bad = TABLE.replace("\"subject\": \"label\"", "");
        assert!(Tables::parse(&bad).is_err());
    }

    #[test]
    fn the_branch_table_loads() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../orion/parity");
        Tables::load(&dir).unwrap();
    }
}
