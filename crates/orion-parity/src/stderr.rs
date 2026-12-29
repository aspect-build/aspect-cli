//! Holding a run's messages to the reference's by cause, not by wording.
//!
//! Each run's stderr becomes a list of [`Diagnostic`]s, one per message: a
//! severity (`error` or `warning`), a class naming the cause (such as
//! `unresolved-import`) and, where the message names one, the directory it
//! is about. Both sides come from `orion/parity/stderr.json` ([`Tables`]):
//!
//! - The reference's, from its stderr, by the recognisers of the components
//!   its binary holds (`binaries`): one table per reference generator
//!   (`references`), each a list of patterns with the severity and class a
//!   matching line has and how to read the subject from it (`subject`: a
//!   `path`, a file or directory, or a `label`). A `header` pattern sets the
//!   severity (and subject) of the `context` lines after it, as a validation
//!   block lists its errors under one line saying whether they fail the run;
//!   the block ends at the first line that is not one of its items (a
//!   `context` line, a blank line, or an indented continuation line).
//! - Orion's, from the run's structured diagnostics
//!   ([`orion_core::failure::Diagnostic`]), never its text: the class of each
//!   code (`orion`, where `*/<name>` stands for any language), an error,
//!   failing or critical error being `error`, and a warning or a coded `info`
//!   line (what Gazelle's `log.Print` lines are) `warning`. A code without a
//!   class is not compared.
//!
//! [`Tables::compare`] fails a case on a severity and class one side has and
//! the other does not, and, where both sides name subjects for it, on a
//! directory one side names more often than the other: an `stderr-missing`
//! mismatch for what only the reference reports, `stderr-extra` for what
//! only Orion reports. `known_differences` in the table allows a severity
//! and class on one side for a reference binary, with the reason, and a
//! case's `stderr_skew` the classes it names, with the reason.
//!
//! A reference line no recogniser reads is either listed in `unclassified`,
//! a pattern with an example and the reason it is not compared (free-form
//! logs and advice, or causes Orion does not share), or fails the case as
//! `stderr-unclassified` ([`Tables::unclassified`]), so the list only grows
//! on purpose.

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

/// Reference lines that no recogniser reads, by a pattern, with a line it
/// matches and why they are not compared.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Unclassified {
    reference: String,
    pattern: String,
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
    /// The `unclassified` patterns, by reference generator.
    unclassified: BTreeMap<String, Vec<Regex>>,
    known: Vec<KnownDifference>,
}

/// What the tables read in a reference's stderr.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Read {
    /// Its diagnostics, sorted, a line per diagnostic.
    pub diagnostics: Vec<Diagnostic>,
    /// The non-blank lines no recogniser reads, in order and without
    /// repeats, with the case root written as `%WORKSPACEPATH%`.
    pub unread: Vec<String>,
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
        let mut unclassified: BTreeMap<String, Vec<Regex>> = BTreeMap::new();
        for u in &f.unclassified {
            if !references.contains_key(&u.reference) || u.why.is_empty() {
                bail!(
                    "unclassified {:?} needs a known reference and a why",
                    u.pattern
                );
            }
            let re = Regex::new(&u.pattern)
                .with_context(|| format!("unclassified pattern {:?}", u.pattern))?;
            if !re.is_match(&u.example) {
                bail!(
                    "unclassified pattern {:?} does not match its example {:?}",
                    u.pattern,
                    u.example
                );
            }
            unclassified
                .entry(u.reference.clone())
                .or_default()
                .push(re);
        }
        Ok(Tables {
            classes: f.classes,
            orion: f.orion,
            references,
            binaries: f.binaries,
            unclassified,
            known: f.known_differences,
        })
    }

    /// The recognisers of the reference binary `reference`, in order.
    fn rules(&self, reference: &str) -> Result<Vec<&Rule>> {
        let parts = self
            .binaries
            .get(reference)
            .with_context(|| format!("{FILE} lists no recognisers for {reference:?}"))?;
        Ok(parts.iter().flat_map(|p| &self.references[p]).collect())
    }

    /// What the tables read in `stderr`, a run of the reference binary
    /// `reference` on the case rooted at `root`. Fails for a binary the
    /// tables do not list.
    pub fn reference(&self, reference: &str, stderr: &str, root: &Path) -> Result<Read> {
        let rules = self.rules(reference)?;
        let root_text = root.display().to_string();
        let mut out = Read::default();
        let mut seen = BTreeSet::new();
        let no_block: (Severity, Option<String>) = (Severity::Error, None);
        let mut context = no_block.clone();
        for line in stderr.lines() {
            let found = rules
                .iter()
                .find_map(|r| r.re.captures(line).map(|c| (r, c)));
            let in_block = line.trim().is_empty()
                || line.starts_with(char::is_whitespace)
                || found
                    .as_ref()
                    .is_some_and(|(r, _)| r.spec.severity == Some(LineSeverity::Context));
            if !in_block {
                context = no_block.clone();
            }
            let Some((rule, caps)) = found else {
                if !line.trim().is_empty() {
                    let unread = line.replace(&root_text, crate::fixture::WORKSPACE_PATH);
                    if seen.insert(unread.clone()) {
                        out.unread.push(unread);
                    }
                }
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
            out.diagnostics.push(Diagnostic {
                severity,
                class: rule.spec.class.clone().expect("checked at load"),
                subject,
            });
        }
        out.diagnostics.sort();
        Ok(out)
    }

    /// The `stderr-unclassified` mismatches of `unread`, lines of a run of
    /// the reference binary `reference` that no recogniser read: one per
    /// line that no `unclassified` pattern of the binary's components
    /// matches either. Fails when a recogniser reads one of them, which
    /// means `unread` was recorded with older tables and its case needs
    /// settling again.
    pub fn unclassified(&self, reference: &str, unread: &[String]) -> Result<Vec<Mismatch>> {
        let rules = self.rules(reference)?;
        let listed: Vec<&Regex> = self.binaries[reference]
            .iter()
            .flat_map(|p| self.unclassified.get(p).into_iter().flatten())
            .collect();
        let mut out = Vec::new();
        for line in unread {
            if rules.iter().any(|r| r.re.is_match(line)) {
                bail!(
                    "a recogniser of {FILE} reads the recorded unread line {line:?}; settle the case again"
                );
            }
            if !listed.iter().any(|re| re.is_match(line)) {
                out.push(Mismatch {
                    shape: Shape::StderrUnclassified,
                    path: None,
                    kind: Some(line.clone()),
                    attr: None,
                });
            }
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

    /// The diagnostics of Orion's structured `diags`, sorted.
    pub fn orion(&self, diags: &[orion_core::failure::Diagnostic]) -> Vec<Diagnostic> {
        use orion_core::failure::Level;
        let mut out: Vec<Diagnostic> = diags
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
            .collect();
        out.sort();
        out
    }

    /// The mismatches between `want`, the reference's diagnostics for the
    /// reference binary `reference`, and `got`, the engine's, less those the
    /// table's known differences allow and those of the classes in `skewed`.
    /// Fails when `skewed` names a class the table does not declare.
    pub fn compare(
        &self,
        reference: &str,
        want: &[Diagnostic],
        got: &[Diagnostic],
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
/// class, each subject as many times as one side names it more often than
/// the other.
pub fn compare(want: &[Diagnostic], got: &[Diagnostic]) -> Vec<(Side, Diagnostic)> {
    let group = |ds: &[Diagnostic]| {
        let mut m: BTreeMap<(Severity, String), Vec<Diagnostic>> = BTreeMap::new();
        for d in ds {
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
                let counts = |ds: &[Diagnostic]| -> BTreeMap<String, usize> {
                    let mut m = BTreeMap::new();
                    for s in ds.iter().filter_map(|d| d.subject.clone()) {
                        *m.entry(s).or_default() += 1;
                    }
                    m
                };
                let (wc, gc) = (counts(wd), counts(gd));
                if wc.is_empty() || gc.is_empty() {
                    continue;
                }
                let subjects: BTreeSet<&String> = wc.keys().chain(gc.keys()).collect();
                for s in subjects {
                    let (n, m) = (
                        wc.get(s).copied().unwrap_or(0),
                        gc.get(s).copied().unwrap_or(0),
                    );
                    let side = if n > m { Side::Reference } else { Side::Orion };
                    let d = Diagnostic {
                        severity: key.0,
                        class: key.1.clone(),
                        subject: Some(s.clone()),
                    };
                    out.extend(std::iter::repeat_n((side, d), n.abs_diff(m)));
                }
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
          {"pattern": "^gazelle: Error running gazelle: Import .* is an unknown dependency$", "severity": "error", "class": "import"},
          {"pattern": "^Failed to validate dependencies for target (?P<subject>\\S+):$", "header": "error", "subject": "label"},
          {"pattern": "^Warning: Failed to validate dependencies for target (?P<subject>\\S+):$", "header": "warning", "subject": "label"},
          {"pattern": "^Import .* is an unknown dependency$", "severity": "context", "class": "import"}
        ]
      },
      "binaries": {"ref": ["g"]},
      "unclassified": [{"reference": "g", "pattern": "^gazelle: free-form", "example": "gazelle: free-form log", "why": "w"}],
      "known_differences": [{"reference": "ref", "side": "orion", "severity": "warning", "class": "import", "reason": "r"}]
    }"#;

    #[test]
    fn reads_reference_lines_by_class_with_headers_and_subjects() {
        let t = Tables::parse(TABLE).unwrap();
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("a/b")).unwrap();
        let stderr = format!(
            "gazelle: %WORKSPACEPATH%/a/b/BUILD.bazel:3.4-3.9: could not merge expression\n\
             gazelle: free-form log\n\
             Failed to validate dependencies for target \"//x:y\":\n\
             \n\
             Import \"z\" from \"a.ts\" is an unknown dependency\n\
             \n\
             Import \"w\" from \"a.ts\" is an unknown dependency\n\
             gazelle: {}/a/BUILD:1.1-1.2: could not merge expression\n\
             gazelle: something new at {}/a\n\
             gazelle: something new at {}/a\n",
            root.path().display(),
            root.path().display(),
            root.path().display()
        );
        let got = t.reference("ref", &stderr, root.path()).unwrap();
        assert_eq!(
            got.diagnostics,
            [
                d(Severity::Error, "import", Some("x")),
                d(Severity::Error, "import", Some("x")),
                d(Severity::Warning, "merge", Some("a")),
                d(Severity::Warning, "merge", Some("a/b")),
            ]
        );
        assert_eq!(
            got.unread,
            [
                "gazelle: free-form log",
                "gazelle: something new at %WORKSPACEPATH%/a"
            ]
        );
        assert!(t.reference("other", "", root.path()).is_err());
    }

    /// A block ends at a line that is not one of its items, so an error
    /// line after a warning block, or an item with no header before it, is
    /// not read with the block's severity.
    #[test]
    fn a_block_ends_at_a_line_that_is_not_one_of_its_items() {
        let t = Tables::parse(TABLE).unwrap();
        let root = tempfile::tempdir().unwrap();
        let stderr = "Warning: Failed to validate dependencies for target \"//w\":\n\
                      \n\
                      Import \"a\" from \"w/m.ts\" is an unknown dependency\n\
                      gazelle: Error running gazelle: Import \"b\" from \"m.ts\" is an unknown dependency\n\
                      Warning: Failed to validate dependencies for target \"//v\":\n\
                      gazelle: free-form log\n\
                      Import \"c\" from \"m.ts\" is an unknown dependency\n";
        assert_eq!(
            t.reference("ref", stderr, root.path()).unwrap().diagnostics,
            [
                d(Severity::Error, "import", None),
                d(Severity::Error, "import", None),
                d(Severity::Warning, "import", Some("w")),
            ]
        );
    }

    #[test]
    fn an_unread_line_no_entry_lists_is_unclassified() {
        let t = Tables::parse(TABLE).unwrap();
        let unread = [
            "gazelle: free-form log".to_owned(),
            "gazelle: new".to_owned(),
        ];
        let found = t.unclassified("ref", &unread).unwrap();
        assert_eq!(
            found
                .into_iter()
                .map(|m| (m.shape, m.kind))
                .collect::<Vec<_>>(),
            [(Shape::StderrUnclassified, Some("gazelle: new".to_owned()))]
        );
        let readable = ["Import \"a\" from \"m.ts\" is an unknown dependency".to_owned()];
        assert!(
            t.unclassified("ref", &readable).is_err(),
            "a recorded line the recognisers read now means the case needs settling again"
        );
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
            o(Level::Error, "js/unknown-dependency"),
        ]);
        assert_eq!(
            got,
            [
                d(Severity::Error, "import", Some("a")),
                d(Severity::Error, "import", Some("a")),
                d(Severity::Warning, "merge", Some("a")),
            ]
        );
    }

    fn shapes(ms: Vec<Mismatch>) -> Vec<(Shape, Option<String>, Option<String>, Option<String>)> {
        ms.into_iter()
            .map(|m| (m.shape, m.path, m.kind, m.attr))
            .collect()
    }

    #[test]
    fn fails_on_a_class_or_subject_one_side_lacks() {
        let t = Tables::parse(TABLE).unwrap();
        let want = [
            d(Severity::Error, "import", None),
            d(Severity::Warning, "merge", Some("a")),
        ];
        let same_class_no_subject = [
            d(Severity::Error, "import", Some("q")),
            d(Severity::Warning, "merge", None),
        ];
        assert!(
            t.compare("ref", &want, &same_class_no_subject, &[])
                .unwrap()
                .is_empty()
        );

        let got = [
            d(Severity::Warning, "import", None),
            d(Severity::Warning, "merge", Some("b")),
        ];
        let s = |v: &str| Some(v.to_owned());
        assert_eq!(
            shapes(t.compare("ref", &want, &got, &[]).unwrap()),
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

    /// A directory named more often on one side is a mismatch per extra
    /// message, so a missing second message about it is caught.
    #[test]
    fn counts_the_messages_about_each_directory() {
        let t = Tables::parse(TABLE).unwrap();
        let a = d(Severity::Warning, "merge", Some("a"));
        let b = d(Severity::Warning, "merge", Some("b"));
        let s = |v: &str| Some(v.to_owned());
        assert_eq!(
            shapes(
                t.compare(
                    "ref",
                    &[a.clone(), a.clone(), a.clone(), b.clone()],
                    &[a.clone(), b.clone(), b.clone()],
                    &[]
                )
                .unwrap()
            ),
            [
                (Shape::StderrMissing, s("a"), s("merge"), s("warning")),
                (Shape::StderrMissing, s("a"), s("merge"), s("warning")),
                (Shape::StderrExtra, s("b"), s("merge"), s("warning")),
            ]
        );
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
        let bad = TABLE.replacen("\"subject\": \"label\"", "", 1);
        assert!(Tables::parse(&bad).is_err());
        let bad = TABLE.replace(
            "\"example\": \"gazelle: free-form log\"",
            "\"example\": \"other\"",
        );
        assert!(
            Tables::parse(&bad).is_err(),
            "an example its pattern does not match"
        );
    }

    #[test]
    fn the_branch_table_loads() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../orion/parity");
        Tables::load(&dir).unwrap();
    }

    /// Gazelle v2 reports a value it cannot merge as an error with its
    /// reason, a rule's errors on the lines of one message, the later ones
    /// without the log prefix; Gazelle v1, as aspect-gazelle runs it, logs
    /// a line without the reason.
    #[test]
    fn the_branch_table_reads_merge_errors_of_both_cores() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../orion/parity");
        let t = Tables::load(&dir).unwrap();
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("a")).unwrap();
        let why =
            "expression could not be matched: callee other than select or wrong number of args";
        let v2 = format!(
            "gazelle: %WORKSPACEPATH%/a/BUILD.bazel:3.4-3.9: could not merge expression: {why}\n\
             %WORKSPACEPATH%/a/BUILD.bazel:4.4-4.9: could not merge expression: {why}\n"
        );
        let got = t.reference("gazelle-v2", &v2, root.path()).unwrap();
        assert_eq!(
            got.diagnostics,
            [
                d(Severity::Error, "unmergeable-expression", Some("a")),
                d(Severity::Error, "unmergeable-expression", Some("a")),
            ]
        );
        assert!(got.unread.is_empty(), "{:?}", got.unread);
        let v1 =
            "aspect-gazelle: %WORKSPACEPATH%/a/BUILD.bazel:3.4-3.9: could not merge expression\n";
        let got = t.reference("aspect-gazelle", v1, root.path()).unwrap();
        assert_eq!(
            got.diagnostics,
            [d(Severity::Warning, "unmergeable-expression", Some("a"))]
        );
    }
}
