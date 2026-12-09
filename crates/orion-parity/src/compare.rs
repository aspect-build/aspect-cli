//! Judging an engine's output against a fixture, and describing each mismatch so
//! failures can be grouped by cause.
//!
//! Gating follows the reference's own test runner:
//!
//! - `tree` oracle: every expected file must exist and equal its expected content
//!   after Gazelle's `normalizeSpace` (CRLF to LF, surrounding whitespace trimmed),
//!   the comparison `gazelle_generation_test` and the rules_python and skylib
//!   runners make. Files the fixture does not list are not checked.
//! - `generated_rules` oracle: each directory's rendering must equal its
//!   `BUILD.want` byte for byte, CRLF in the expected file made LF.
//! - The exit code must match.
//!
//! Stdout and stderr bytes are compared after Gazelle's `cleanOutput` and
//! recorded, but do not gate; the messages gate by cause ([`crate::stderr`]),
//! as the [`Shape::StderrMissing`], [`Shape::StderrExtra`] and
//! [`Shape::StderrUnclassified`] mismatches the runner adds.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::build_file::{self, Call, Stmt};
use crate::corpus::{Case, Oracle};
use crate::engine::EngineOutput;
use crate::fixture::{BUILD_WANT, Fixture, clean_output, normalize_space};

/// What kind of difference a mismatch is.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum Shape {
    /// The exit code differs; `attr` is `<expected>-><actual>`.
    ExitCode,
    /// An expected file does not exist after the run.
    FileMissing,
    /// An expected rule of kind `kind` is absent.
    RuleMissing,
    /// A rule of kind `kind` is present but not expected.
    RuleExtra,
    /// Rule kind `kind` lacks attribute `attr`.
    AttrMissing,
    /// Rule kind `kind` has an unexpected attribute `attr`.
    AttrExtra,
    /// Attribute `attr` of rule kind `kind` has a different value.
    AttrDiffers,
    /// An expected `load` of module `attr` is absent.
    LoadMissing,
    /// A `load` of module `attr` is present but not expected.
    LoadExtra,
    /// The `load` of module `attr` loads different symbols.
    LoadDiffers,
    /// Rules, attributes and loads agree; order, comments, formatting or other
    /// statements differ.
    OtherDiffers,
    /// A BUILD file that could not be split into statements.
    Unparsed,
    /// A file that is not a BUILD file differs.
    ContentDiffers,
    /// The engine panicked; `attr` is the first line of the panic message.
    Panic,
    /// The reference reports a diagnostic the engine does not: `kind` is its
    /// class, `attr` its severity, `path` its subject ([`crate::stderr`]).
    StderrMissing,
    /// The engine reports a diagnostic the reference does not.
    StderrExtra,
    /// A line of the reference's stderr that no recogniser reads and no
    /// `unclassified` entry lists; `kind` is the line.
    StderrUnclassified,
}

impl Shape {
    pub fn as_str(self) -> &'static str {
        match self {
            Shape::ExitCode => "exit-code",
            Shape::FileMissing => "file-missing",
            Shape::RuleMissing => "rule-missing",
            Shape::RuleExtra => "rule-extra",
            Shape::AttrMissing => "attr-missing",
            Shape::AttrExtra => "attr-extra",
            Shape::AttrDiffers => "attr-differs",
            Shape::LoadMissing => "load-missing",
            Shape::LoadExtra => "load-extra",
            Shape::LoadDiffers => "load-differs",
            Shape::OtherDiffers => "other-differs",
            Shape::Unparsed => "unparsed",
            Shape::ContentDiffers => "content-differs",
            Shape::Panic => "panic",
            Shape::StderrMissing => "stderr-missing",
            Shape::StderrExtra => "stderr-extra",
            Shape::StderrUnclassified => "stderr-unclassified",
        }
    }
}

/// One gating difference.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Mismatch {
    pub shape: Shape,
    /// The file, relative to the case root; absent for the exit code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The rule kind involved, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// The attribute or loaded module involved, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attr: Option<String>,
}

/// The verdict on one run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Comparison {
    /// Gating differences, sorted and deduplicated; empty means pass.
    pub mismatches: Vec<Mismatch>,
    /// Whether stdout matched; `None` when the case does not check it.
    pub stdout_match: Option<bool>,
    pub stderr_match: Option<bool>,
}

/// Compares `out`, and the tree the engine left under `root`, with `fixture`.
pub fn compare(case: &Case, fixture: &Fixture, root: &Path, out: &EngineOutput) -> Comparison {
    let mut mismatches = Vec::new();
    if out.exit_code != fixture.expected_exit_code {
        mismatches.push(Mismatch {
            shape: Shape::ExitCode,
            path: None,
            kind: None,
            attr: Some(format!("{}->{}", fixture.expected_exit_code, out.exit_code)),
        });
    }
    match case.oracle {
        Oracle::Tree => {
            for (path, want) in &fixture.expected {
                let want = String::from_utf8_lossy(want);
                match std::fs::read(root.join(path)) {
                    Ok(got) => {
                        let got = String::from_utf8_lossy(&got);
                        if normalize_space(&want) != normalize_space(&got) {
                            mismatches.extend(diff_file(path, &want, &got));
                        }
                    }
                    Err(_) => {
                        mismatches.push(Mismatch {
                            shape: Shape::FileMissing,
                            path: Some(path.clone()),
                            kind: None,
                            attr: None,
                        });
                        if is_build_file(path) {
                            mismatches.extend(diff_file(path, &want, ""));
                        }
                    }
                }
            }
        }
        Oracle::GeneratedRules => {
            for (dir, want) in fixture.wanted_renderings() {
                let want = String::from_utf8_lossy(&want).replace("\r\n", "\n");
                let got = out.generated.get(&dir).map(String::as_str).unwrap_or("");
                if want != got {
                    let path = if dir.is_empty() {
                        BUILD_WANT.to_string()
                    } else {
                        format!("{dir}/{BUILD_WANT}")
                    };
                    mismatches.extend(diff_build(&path, &want, got));
                }
            }
        }
    }
    mismatches.sort();
    mismatches.dedup();
    let stdio = |got: &str, want: &str| {
        case.check_stdio
            .then(|| clean_output(got, root) == normalize_space(want))
    };
    Comparison {
        mismatches,
        stdout_match: stdio(&out.stdout, &fixture.expected_stdout),
        stderr_match: stdio(&out.stderr, &fixture.expected_stderr),
    }
}

/// Whether `path` names a BUILD file: `BUILD` or `BUILD.<anything>`.
pub fn is_build_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name == "BUILD" || name.starts_with("BUILD.")
}

fn diff_file(path: &str, want: &str, got: &str) -> Vec<Mismatch> {
    if is_build_file(path) {
        diff_build(path, want, got)
    } else {
        vec![Mismatch {
            shape: Shape::ContentDiffers,
            path: Some(path.into()),
            kind: None,
            attr: None,
        }]
    }
}

/// Describes how two BUILD files that are known to differ differ, rule by rule.
pub fn diff_build(path: &str, want: &str, got: &str) -> Vec<Mismatch> {
    let m = |shape, kind: Option<&str>, attr: Option<&str>| Mismatch {
        shape,
        path: Some(path.to_string()),
        kind: kind.map(String::from),
        attr: attr.map(String::from),
    };
    let (Some(w), Some(g)) = (build_file::parse(want), build_file::parse(got)) else {
        return vec![m(Shape::Unparsed, None, None)];
    };
    let mut out = Vec::new();

    let (wl, gl) = (loads(&w), loads(&g));
    for (module, wargs) in &wl {
        match gl.iter().find(|(m, _)| m == module) {
            None => out.push(m(Shape::LoadMissing, None, Some(module))),
            Some((_, gargs)) if gargs != wargs => {
                out.push(m(Shape::LoadDiffers, None, Some(module)))
            }
            Some(_) => {}
        }
    }
    for (module, _) in &gl {
        if !wl.iter().any(|(m, _)| m == module) {
            out.push(m(Shape::LoadExtra, None, Some(module)));
        }
    }

    let (wr, gr) = (rules(&w), rules(&g));
    for (key, wc) in &wr {
        let Some((_, gc)) = gr.iter().find(|(k, _)| k == key) else {
            out.push(m(Shape::RuleMissing, Some(&wc.callee), None));
            continue;
        };
        let (wa, ga) = (args(wc), args(gc));
        for (k, v) in &wa {
            match ga.iter().find(|(gk, _)| gk == k) {
                None => out.push(m(Shape::AttrMissing, Some(&wc.callee), Some(k))),
                Some((_, gv)) if gv != v => {
                    out.push(m(Shape::AttrDiffers, Some(&wc.callee), Some(k)))
                }
                Some(_) => {}
            }
        }
        for (k, _) in &ga {
            if !wa.iter().any(|(wk, _)| wk == k) {
                out.push(m(Shape::AttrExtra, Some(&wc.callee), Some(k)));
            }
        }
    }
    for (key, gc) in &gr {
        if !wr.iter().any(|(k, _)| k == key) {
            out.push(m(Shape::RuleExtra, Some(&gc.callee), None));
        }
    }

    if out.is_empty() {
        out.push(m(Shape::OtherDiffers, None, None));
    }
    out
}

fn loads(stmts: &[Stmt]) -> Vec<(String, Vec<String>)> {
    stmts
        .iter()
        .filter_map(|s| match s {
            Stmt::Call(c) => c.load_module().map(|module| {
                let mut symbols: Vec<String> =
                    c.args[1..].iter().map(|a| a.value.clone()).collect();
                symbols.sort();
                (module, symbols)
            }),
            Stmt::Other(_) => None,
        })
        .collect()
}

/// Rule calls keyed by `(callee, "<name>#<n>")`, where `n` counts earlier calls
/// with the same callee and name (empty for unnamed calls), so repeated calls
/// such as `exports_files` pair up by position.
fn rules(stmts: &[Stmt]) -> Vec<((String, String), &Call)> {
    let mut out: Vec<((String, String), &Call)> = Vec::new();
    let mut seen: Vec<(String, String)> = Vec::new();
    for s in stmts {
        let Stmt::Call(c) = s else { continue };
        if c.callee == "load" {
            continue;
        }
        let id = (c.callee.clone(), c.name().unwrap_or_default());
        let n = seen.iter().filter(|s| **s == id).count();
        seen.push(id.clone());
        out.push(((id.0, format!("{}#{n}", id.1)), c));
    }
    out
}

/// Arguments keyed by keyword, or `#i` for the i-th positional argument.
fn args(c: &Call) -> Vec<(String, String)> {
    let mut positional = 0;
    c.args
        .iter()
        .map(|a| match &a.key {
            Some(k) => (k.clone(), a.value.clone()),
            None => {
                positional += 1;
                (format!("#{}", positional - 1), a.value.clone())
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn shapes(ms: &[Mismatch]) -> Vec<(String, Option<String>, Option<String>)> {
        ms.iter()
            .map(|m| (m.shape.as_str().to_string(), m.kind.clone(), m.attr.clone()))
            .collect()
    }

    fn s(
        shape: &str,
        kind: Option<&str>,
        attr: Option<&str>,
    ) -> (String, Option<String>, Option<String>) {
        (
            shape.to_string(),
            kind.map(String::from),
            attr.map(String::from),
        )
    }

    #[test]
    fn rule_level_differences() {
        let want = r#"load("@rules_go//go:def.bzl", "go_library", "go_test")

go_library(
    name = "a",
    srcs = ["a.go"],
    importpath = "example.com/a",
    deps = ["//b"],
)

go_test(
    name = "a_test",
    srcs = ["a_test.go"],
)
"#;
        let got = r#"load("@rules_go//go:def.bzl", "go_library")

go_library(
    name = "a",
    srcs = ["a.go", "c.go"],
    importpath = "example.com/a",
    visibility = ["//visibility:public"],
)

filegroup(name = "x")
"#;
        let ms = diff_build("BUILD.bazel", want, got);
        assert_eq!(
            shapes(&ms),
            vec![
                s("load-differs", None, Some("@rules_go//go:def.bzl")),
                s("attr-differs", Some("go_library"), Some("srcs")),
                s("attr-missing", Some("go_library"), Some("deps")),
                s("attr-extra", Some("go_library"), Some("visibility")),
                s("rule-missing", Some("go_test"), None),
                s("rule-extra", Some("filegroup"), None),
            ]
        );
        assert!(ms.iter().all(|m| m.path.as_deref() == Some("BUILD.bazel")));
    }

    #[test]
    fn formatting_and_order_are_other() {
        let want = "a(name = \"x\")\n\nb(name = \"y\")\n";
        let got = "b(name = \"y\")\n\na(\n    name = \"x\",\n)\n";
        assert_eq!(
            shapes(&diff_build("BUILD", want, got)),
            vec![s("other-differs", None, None)]
        );
        assert_eq!(
            shapes(&diff_build("BUILD", "x(\n", "")),
            vec![s("unparsed", None, None)]
        );
    }

    #[test]
    fn unnamed_calls_are_keyed_by_position() {
        let want = "package(default_visibility = [\"//a\"])\nexports_files([\"a\"])\nexports_files([\"b\"])\n";
        let got = "package(default_visibility = [\"//b\"])\nexports_files([\"a\"])\n";
        assert_eq!(
            shapes(&diff_build("BUILD", want, got)),
            vec![
                s("attr-differs", Some("package"), Some("default_visibility")),
                s("rule-missing", Some("exports_files"), None),
            ]
        );
    }

    fn case(oracle: Oracle, check_stdio: bool) -> Case {
        Case {
            id: "s/c".into(),
            tier: 1,
            source: crate::corpus::Source::Fixture {
                fixture: "f".into(),
            },
            languages: vec!["go".into()],
            reference: "gazelle-v2".into(),
            oracle,
            arguments: vec![],
            env: BTreeMap::new(),
            tags: vec![],
            holdout: false,
            reference_skew: None,
            orion_only: None,
            settled: None,
            retired: None,
            check_stdio,
            stderr_skew: None,
        }
    }

    #[test]
    fn tree_oracle_gates_on_files_and_exit_code_only() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("BUILD.bazel"), "x(name = \"a\")\n\n\n").unwrap();
        let mut fixture = Fixture::default();
        fixture
            .expected
            .insert("BUILD.bazel".into(), b"\nx(name = \"a\")".to_vec());
        fixture.expected_stderr = "warning\n".into();
        let out = EngineOutput::default();

        let c = compare(&case(Oracle::Tree, true), &fixture, root.path(), &out);
        assert!(c.mismatches.is_empty(), "{:?}", c.mismatches);
        assert_eq!(c.stdout_match, Some(true));
        assert_eq!(c.stderr_match, Some(false));

        let c = compare(&case(Oracle::Tree, false), &fixture, root.path(), &out);
        assert_eq!(c.stderr_match, None);

        fixture.expected_exit_code = 1;
        fixture
            .expected
            .insert("sub/BUILD".into(), b"y(name = \"b\")\n".to_vec());
        let c = compare(&case(Oracle::Tree, true), &fixture, root.path(), &out);
        assert_eq!(
            shapes(&c.mismatches),
            vec![
                s("exit-code", None, Some("1->0")),
                s("file-missing", None, None),
                s("rule-missing", Some("y"), None),
            ]
        );
    }

    #[test]
    fn generated_rules_oracle_is_exact() {
        let root = tempfile::tempdir().unwrap();
        let mut fixture = Fixture::default();
        fixture
            .inputs
            .insert("lib/BUILD.want".into(), b"x(name = \"a\")\r\n".to_vec());
        let mut out = EngineOutput::default();
        out.generated
            .insert("lib".into(), "x(name = \"a\")\n".into());
        let c = compare(
            &case(Oracle::GeneratedRules, false),
            &fixture,
            root.path(),
            &out,
        );
        assert!(c.mismatches.is_empty());

        out.generated
            .insert("lib".into(), "x(name = \"a\")\n\n".into());
        let c = compare(
            &case(Oracle::GeneratedRules, false),
            &fixture,
            root.path(),
            &out,
        );
        assert_eq!(shapes(&c.mismatches), vec![s("other-differs", None, None)]);
        assert_eq!(c.mismatches[0].path.as_deref(), Some("lib/BUILD.want"));

        out.generated.clear();
        let c = compare(
            &case(Oracle::GeneratedRules, false),
            &fixture,
            root.path(),
            &out,
        );
        assert_eq!(
            shapes(&c.mismatches),
            vec![s("rule-missing", Some("x"), None)]
        );
    }

    #[test]
    fn non_build_files_differ_by_content() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a.go"), "package b\n").unwrap();
        let mut fixture = Fixture::default();
        fixture
            .expected
            .insert("a.go".into(), b"package a\n".to_vec());
        let c = compare(
            &case(Oracle::Tree, true),
            &fixture,
            root.path(),
            &EngineOutput::default(),
        );
        assert_eq!(
            shapes(&c.mismatches),
            vec![s("content-differs", None, None)]
        );
    }
}
