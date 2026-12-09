//! Running corpus cases through an engine, in parallel, each in its own temporary
//! copy of the input tree, and the structured result of each case.
//!
//! With a keep directory ([`run_keeping`]), every case that ran also leaves its
//! output there, under `<keep>/<case id>/`:
//!
//! - `expected/`: the files the case checks, with their expected content (for a
//!   `generated_rules` case, each directory's `BUILD.want`);
//! - `actual/`: the tree after the run (for a `generated_rules` case, each
//!   directory's rendering as `<dir>/BUILD.want`);
//! - `stdout.txt`, `stderr.txt` and `exit_code.txt`: what the engine reported;
//!   `expected_stdout.txt`, `expected_stderr.txt` and `expected_exit_code.txt`:
//!   what the fixture expects.
//!
//! A mismatch's `path` names the same file under both directories.

use std::collections::BTreeSet;
use std::fs;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::build_file;
use crate::compare::{self, Mismatch, Shape, is_build_file};
use crate::corpus::{Case, Oracle, ReferenceSkew, Source};
use crate::engine::{Engine, EngineInput, EngineOutput};
use crate::fixture::{self, BUILD_WANT, Fixture};
use crate::stderr;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pass,
    Fail,
    /// The case could not be run: an unreadable fixture, or a corpus entry that
    /// disagrees with it. Counts as not passing.
    Error,
    /// The engine declined the case ([`Engine::skip_reason`]). Counts as not
    /// passing.
    Skip,
}

/// The structured result of one case.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CaseResult {
    pub id: String,
    pub suite: String,
    pub languages: Vec<String>,
    pub reference: String,
    pub status: Status,
    /// Gating differences; empty when the case passes.
    #[serde(default)]
    pub mismatches: Vec<Mismatch>,
    /// Whether stdout matched; absent when the case does not check it or did
    /// not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout_match: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_match: Option<bool>,
    /// Directive names in the case's input BUILD files, sorted and unique.
    #[serde(default)]
    pub directives: Vec<String>,
    /// Why the case errored or was skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The engine's failure codes (`orion_core::failure`), when it exited
    /// non-zero.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure_codes: Vec<String>,
    /// The engine's messages that differ by cause from the reference's
    /// ([`crate::stderr`]), when they are only reported; when they are
    /// enforced they are among `mismatches`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stderr_mismatches: Vec<Mismatch>,
    pub millis: u64,
}

impl CaseResult {
    /// Adds `found`, the case's stderr mismatches, as `check` says: among
    /// the mismatches, failing a passing case, when enforced, else listed
    /// apart.
    pub fn add_stderr(&mut self, check: &stderr::Check, found: Vec<Mismatch>) {
        match check.mode {
            stderr::Mode::Report => self.stderr_mismatches = found,
            stderr::Mode::Enforce if !found.is_empty() => {
                self.mismatches.extend(found);
                self.mismatches.sort();
                if self.status == Status::Pass {
                    self.status = Status::Fail;
                }
            }
            stderr::Mode::Enforce => {}
        }
    }
}

/// A run's results, as `run` writes them and `ratchet` and `groups` read them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Results {
    pub engine: String,
    /// Whether `--suite` or `--case` narrowed the run.
    pub filtered: bool,
    /// Sorted by id.
    pub cases: Vec<CaseResult>,
}

impl Results {
    pub fn load(path: &Path) -> Result<Results> {
        let text = fs::read_to_string(path).with_context(|| {
            format!("reading {} (run `orion-parity run` first)", path.display())
        })?;
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, serde_json::to_string_pretty(self)? + "\n")
            .with_context(|| format!("writing {}", path.display()))
    }
}

/// Runs `cases` (tier 1 only) with `engine` on `jobs` threads. Fixture paths
/// resolve against `parity_dir`.
pub fn run(
    engine: &dyn Engine,
    parity_dir: &Path,
    cases: &[&Case],
    jobs: usize,
) -> Vec<CaseResult> {
    run_keeping(engine, parity_dir, cases, jobs, None, None)
}

/// [`run`], also writing each case's output under `keep` when given (see the
/// module docs), and holding each case's messages to the reference's by
/// cause as `stderr` says, when given.
pub fn run_keeping(
    engine: &dyn Engine,
    parity_dir: &Path,
    cases: &[&Case],
    jobs: usize,
    keep: Option<&Path>,
    stderr: Option<&stderr::Check>,
) -> Vec<CaseResult> {
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(cases.len()));
    std::thread::scope(|scope| {
        for _ in 0..jobs.max(1) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(case) = cases.get(i) else { break };
                    let result = run_case_keeping(engine, parity_dir, case, keep, stderr);
                    results.lock().unwrap().push(result);
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap();
    results.sort_by(|a, b| a.id.cmp(&b.id));
    results
}

/// Runs one case. A bad fixture or corpus entry becomes an `error` result, a case
/// the engine declines a `skip` result, and an engine panic fails the case with a
/// `panic` mismatch.
pub fn run_case(engine: &dyn Engine, parity_dir: &Path, case: &Case) -> CaseResult {
    run_case_keeping(engine, parity_dir, case, None, None)
}

/// [`run_case`], also writing the case's output under `keep` when given, and
/// holding its messages to the reference's by cause as `stderr` says, when
/// given and the case's expected stderr is the reference's
/// ([`Case::compares_stderr`]). Failing to write the output or to read the
/// messages makes the case an `error`.
pub fn run_case_keeping(
    engine: &dyn Engine,
    parity_dir: &Path,
    case: &Case,
    keep: Option<&Path>,
    stderr: Option<&stderr::Check>,
) -> CaseResult {
    let start = Instant::now();
    let mut result = CaseResult {
        id: case.id.clone(),
        suite: case.suite().to_string(),
        languages: case.languages.clone(),
        reference: case.reference.clone(),
        status: Status::Error,
        mismatches: Vec::new(),
        stdout_match: None,
        stderr_match: None,
        directives: Vec::new(),
        error: None,
        failure_codes: Vec::new(),
        stderr_mismatches: Vec::new(),
        millis: 0,
    };
    match try_run_case(engine, parity_dir, case, &mut result, keep, stderr) {
        Ok(()) => {}
        Err(e) => {
            result.status = Status::Error;
            result.error = Some(format!("{e:#}"));
        }
    }
    result.millis = start.elapsed().as_millis() as u64;
    result
}

fn try_run_case(
    engine: &dyn Engine,
    parity_dir: &Path,
    case: &Case,
    result: &mut CaseResult,
    keep: Option<&Path>,
    stderr: Option<&stderr::Check>,
) -> Result<()> {
    let Source::Fixture { fixture } = &case.source else {
        bail!("tier-{} repository cases are not generated yet", case.tier);
    };
    let fixture_path = fixture.as_str();
    let fixture = Fixture::load(&parity_dir.join(fixture_path))?;
    if fixture.arguments != case.arguments {
        bail!(
            "corpus arguments {:?} disagree with the fixture's arguments.txt {:?}; re-run the importer",
            case.arguments,
            fixture.arguments
        );
    }
    let mut directives = BTreeSet::new();
    for (path, content) in &fixture.inputs {
        if is_build_file(path) {
            directives.extend(build_file::directives(&String::from_utf8_lossy(content)));
        }
    }
    result.directives = directives.into_iter().collect();

    let tmp = tempfile::Builder::new().prefix("orion-parity-").tempdir()?;
    // Canonical, so paths an engine prints match the redaction in clean_output.
    let root: PathBuf = tmp.path().canonicalize()?.join(root_name(fixture_path));
    fs::create_dir(&root)?;
    fixture.materialize(&root)?;
    let input = EngineInput {
        root: &root,
        arguments: &case.arguments,
        env: &case.env,
        languages: &case.languages,
        module: fixture.module.as_deref(),
        reference: &case.reference,
        reference_skew: case.reference_skew.as_ref().map(ReferenceSkew::reason),
        orion_only: case.orion_only.as_deref(),
        oracle: case.oracle,
    };
    if let Some(reason) = engine.skip_reason(&input) {
        result.status = Status::Skip;
        result.error = Some(reason);
        return Ok(());
    }
    let out = match std::panic::catch_unwind(AssertUnwindSafe(|| engine.run(&input))) {
        Ok(out) => out,
        Err(payload) => {
            result.status = Status::Fail;
            result.mismatches = vec![Mismatch {
                shape: Shape::Panic,
                path: None,
                kind: None,
                attr: Some(panic_message(payload.as_ref())),
            }];
            return Ok(());
        }
    };
    if let Some(keep) = keep {
        keep_output(&keep.join(&case.id), case, &fixture, &root, &out)
            .with_context(|| format!("keeping the output under {}", keep.display()))?;
    }
    if out.exit_code != 0 {
        result.failure_codes = out.failure_codes.clone();
    }
    let cmp = compare::compare(case, &fixture, &root, &out);
    result.status = if cmp.mismatches.is_empty() {
        Status::Pass
    } else {
        Status::Fail
    };
    result.mismatches = cmp.mismatches;
    result.stdout_match = cmp.stdout_match;
    result.stderr_match = cmp.stderr_match;
    if let Some(check) = stderr
        && case.compares_stderr()
    {
        let t = &check.tables;
        let want = t.reference(&case.reference, &fixture.expected_stderr, &root)?;
        let got = read_stderr(t, &case.reference, &out, &root)?;
        let skewed = case
            .stderr_skew
            .as_ref()
            .map_or(&[][..], |s| s.classes.as_slice());
        let mut found = t.compare(&case.reference, &want.diagnostics, &got.diagnostics, skewed)?;
        found.extend(t.unclassified(&case.reference, &want.unread)?);
        result.add_stderr(check, found);
    }
    Ok(())
}

/// What the tables read in `out`, an engine's run on the case rooted at
/// `root` of reference binary `reference`: its own diagnostics, or, for an
/// engine with none such as a reference, what the reference's recognisers
/// read in its stderr, with the lines they do not read.
pub fn read_stderr(
    t: &stderr::Tables,
    reference: &str,
    out: &EngineOutput,
    root: &Path,
) -> Result<stderr::Read> {
    match &out.diagnostics {
        Some(d) => Ok(stderr::Read {
            diagnostics: t.orion(d),
            unread: Vec::new(),
        }),
        None => t.reference(reference, &out.stderr, root),
    }
}

/// Writes one case's output under `dest`, replacing what was there; the layout is
/// in the module docs.
fn keep_output(
    dest: &Path,
    case: &Case,
    fixture: &Fixture,
    root: &Path,
    out: &EngineOutput,
) -> Result<()> {
    if dest.exists() {
        fs::remove_dir_all(dest)?;
    }
    let write = |rel: &str, content: &[u8]| -> Result<()> {
        let path = dest.join(rel);
        fs::create_dir_all(path.parent().expect("below dest"))?;
        fs::write(&path, content).with_context(|| format!("writing {}", path.display()))
    };
    let want_path = |dir: &str| {
        if dir.is_empty() {
            BUILD_WANT.to_string()
        } else {
            format!("{dir}/{BUILD_WANT}")
        }
    };
    match case.oracle {
        Oracle::Tree => {
            for (rel, content) in &fixture.expected {
                write(&format!("expected/{rel}"), content)?;
            }
            let mut files = Vec::new();
            fixture::walk(root, "", &mut files)?;
            for (rel, path) in files {
                write(&format!("actual/{rel}"), &fs::read(&path)?)?;
            }
        }
        Oracle::GeneratedRules => {
            for (dir, content) in fixture.wanted_renderings() {
                write(&format!("expected/{}", want_path(&dir)), &content)?;
            }
            for (dir, text) in &out.generated {
                write(&format!("actual/{}", want_path(dir)), text.as_bytes())?;
            }
        }
    }
    write("stdout.txt", out.stdout.as_bytes())?;
    write("stderr.txt", out.stderr.as_bytes())?;
    write("exit_code.txt", format!("{}\n", out.exit_code).as_bytes())?;
    write("expected_stdout.txt", fixture.expected_stdout.as_bytes())?;
    write("expected_stderr.txt", fixture.expected_stderr.as_bytes())?;
    write(
        "expected_exit_code.txt",
        format!("{}\n", fixture.expected_exit_code).as_bytes(),
    )?;
    Ok(())
}

/// The name of a case's root directory: the fixture directory's own name. The
/// reference test runners root each case in a directory named after it, and
/// generators derive names from it, such as rules_python's package-named
/// `py_library`.
pub(crate) fn root_name(fixture: &str) -> &str {
    fixture
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(fixture)
}

/// The first line of a panic payload, at most 120 characters, so panics with the
/// same message group together.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    let text = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic".to_string());
    text.lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(120)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::corpus::Oracle;
    use crate::engine::{EngineOutput, StubEngine};
    use std::collections::BTreeMap;

    fn case(id: &str, fixture: &str, arguments: &[&str]) -> Case {
        Case {
            id: id.into(),
            tier: 1,
            source: Source::Fixture {
                fixture: fixture.into(),
            },
            languages: vec!["go".into()],
            reference: "gazelle-v2".into(),
            oracle: Oracle::Tree,
            arguments: arguments.iter().map(|a| a.to_string()).collect(),
            env: BTreeMap::new(),
            tags: vec![],
            holdout: false,
            reference_skew: None,
            orion_only: None,
            settled: None,
            retired: None,
            check_stdio: true,
            stderr_skew: None,
        }
    }

    fn write(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    /// Writes `name = "<value of NAME in env>"` into BUILD.bazel, so a test can
    /// see that the engine ran in the temp copy with the case's environment.
    struct EchoEngine;
    impl Engine for EchoEngine {
        fn name(&self) -> &str {
            "echo"
        }
        fn run(&self, input: &EngineInput<'_>) -> EngineOutput {
            let name = input.env.get("NAME").cloned().unwrap_or_default();
            fs::write(
                input.root.join("BUILD.bazel"),
                format!("x(name = \"{name}\")\n"),
            )
            .unwrap();
            EngineOutput {
                stdout: format!(
                    "ran in {} named {}\n",
                    input.root.display(),
                    input.root.file_name().unwrap().to_string_lossy()
                ),
                ..Default::default()
            }
        }
    }

    #[test]
    fn stub_passes_noop_and_fails_generation() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "fixtures/s/noop/BUILD.bazel.in",
            "x(name = \"a\")\n",
        );
        write(
            dir.path(),
            "fixtures/s/noop/BUILD.bazel.out",
            "x(name = \"a\")\n",
        );
        write(
            dir.path(),
            "fixtures/s/gen/BUILD.bazel.out",
            "# gazelle:prefix p\nx(name = \"a\")\n",
        );
        write(
            dir.path(),
            "fixtures/s/gen/BUILD.bazel.in",
            "# gazelle:prefix p\n",
        );
        let cases = [
            case("s/noop", "fixtures/s/noop", &[]),
            case("s/gen", "fixtures/s/gen", &[]),
        ];
        let refs: Vec<&Case> = cases.iter().collect();
        let results = run(&StubEngine, dir.path(), &refs, 4);
        assert_eq!(
            results.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["s/gen", "s/noop"]
        );
        assert_eq!(results[0].status, Status::Fail);
        assert_eq!(results[0].directives, vec!["prefix"]);
        assert_eq!(results[1].status, Status::Pass);
        assert_eq!(results[1].stdout_match, Some(true));
    }

    #[test]
    fn engine_runs_in_a_private_copy_with_the_case_env() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "fixtures/s/a/BUILD.bazel.out",
            "x(name = \"hello\")\n",
        );
        write(
            dir.path(),
            "fixtures/s/a/expectedStdout.txt",
            "ran in %WORKSPACEPATH% named a\n",
        );
        let mut c = case("s/a", "fixtures/s/a", &[]);
        c.env.insert("NAME".into(), "hello".into());
        let r = run_case(&EchoEngine, dir.path(), &c);
        assert_eq!(r.status, Status::Pass, "{r:?}");
        assert_eq!(r.stdout_match, Some(true));
        assert!(!dir.path().join("fixtures/s/a/BUILD.bazel").exists());
    }

    #[test]
    fn keeps_expected_and_actual_output() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "fixtures/s/a/BUILD.bazel.in", "# in\n");
        write(
            dir.path(),
            "fixtures/s/a/BUILD.bazel.out",
            "x(name = \"want\")\n",
        );
        write(dir.path(), "fixtures/s/a/sub/a.go", "package a\n");
        let mut c = case("s/a", "fixtures/s/a", &[]);
        c.env.insert("NAME".into(), "got".into());
        let keep = dir.path().join("keep");
        std::fs::create_dir(&keep).unwrap();
        std::fs::create_dir_all(keep.join("s/a/actual/stale")).unwrap();
        let r = run_case_keeping(&EchoEngine, dir.path(), &c, Some(&keep), None);
        assert_eq!(r.status, Status::Fail, "{r:?}");
        let read = |rel: &str| fs::read_to_string(keep.join("s/a").join(rel)).unwrap();
        assert_eq!(read("expected/BUILD.bazel"), "x(name = \"want\")\n");
        assert_eq!(read("actual/BUILD.bazel"), "x(name = \"got\")\n");
        assert_eq!(read("expected/sub/a.go"), "package a\n");
        assert_eq!(read("actual/sub/a.go"), "package a\n");
        assert!(read("stdout.txt").starts_with("ran in "));
        assert_eq!(read("exit_code.txt"), "0\n");
        assert_eq!(read("expected_exit_code.txt"), "0\n");
        assert_eq!(read("expected_stderr.txt"), "");
        assert!(!keep.join("s/a/actual/stale").exists());
        let r = run_case(&EchoEngine, dir.path(), &c);
        assert_eq!(r.status, Status::Fail);
    }

    struct PanicEngine;
    impl Engine for PanicEngine {
        fn name(&self) -> &str {
            "panic"
        }
        fn run(&self, _input: &EngineInput<'_>) -> EngineOutput {
            panic!("unsupported directive: go_naming_convention\nmore detail");
        }
    }

    #[test]
    fn engine_panics_fail_the_case_with_the_message() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "fixtures/s/a/WORKSPACE", "");
        let r = run_case(&PanicEngine, dir.path(), &case("s/a", "fixtures/s/a", &[]));
        assert_eq!(r.status, Status::Fail);
        assert_eq!(r.mismatches[0].shape, Shape::Panic);
        assert_eq!(
            r.mismatches[0].attr.as_deref(),
            Some("unsupported directive: go_naming_convention")
        );
    }

    /// The stub engine reports nothing, so a reference warning it lacks is
    /// listed in report mode, fails the case in enforce mode, and passes
    /// it when the case's `stderr_skew` allows the class; a case that does
    /// not check stdio is not compared.
    #[test]
    fn messages_the_engine_lacks_are_reported_or_enforced() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "fixtures/s/a/WORKSPACE", "");
        write(
            dir.path(),
            "fixtures/s/a/expectedStderr.txt",
            "gazelle: %WORKSPACEPATH%/BUILD.bazel:1.1-1.9: could not merge expression\n",
        );
        write(
            dir.path(),
            crate::stderr::FILE,
            r#"{"version": 1, "classes": {"m": "merge"}, "orion": {},
                "references": {"g": [{"pattern": "could not merge expression$", "severity": "warning", "class": "m"}]},
                "binaries": {"gazelle-v2": ["g"]}}"#,
        );
        let check = |mode| crate::stderr::Check::load(dir.path(), mode).unwrap();
        let c = case("s/a", "fixtures/s/a", &[]);
        let run =
            |c: &Case, mode| run_case_keeping(&StubEngine, dir.path(), c, None, Some(&check(mode)));

        let r = run(&c, crate::stderr::Mode::Report);
        assert_eq!(r.status, Status::Pass);
        assert_eq!(r.stderr_mismatches.len(), 1);
        assert_eq!(r.stderr_mismatches[0].shape, Shape::StderrMissing);
        assert_eq!(r.stderr_mismatches[0].kind.as_deref(), Some("m"));

        let r = run(&c, crate::stderr::Mode::Enforce);
        assert_eq!(r.status, Status::Fail);
        assert_eq!(r.mismatches[0].shape, Shape::StderrMissing);
        assert!(r.stderr_mismatches.is_empty());

        let skewed = Case {
            stderr_skew: Some(crate::corpus::StderrSkew {
                reason: "why".into(),
                classes: vec!["m".into()],
            }),
            ..c.clone()
        };
        assert_eq!(
            run(&skewed, crate::stderr::Mode::Enforce).status,
            Status::Pass
        );
        let unchecked = Case {
            check_stdio: false,
            ..c.clone()
        };
        assert_eq!(
            run(&unchecked, crate::stderr::Mode::Enforce).status,
            Status::Pass
        );
    }

    /// A reference line no recogniser reads fails the case until the
    /// table's `unclassified` list names it.
    #[test]
    fn a_reference_line_no_table_entry_names_fails_the_case() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "fixtures/s/a/WORKSPACE", "");
        write(
            dir.path(),
            "fixtures/s/a/expectedStderr.txt",
            "gazelle: a new kind of line\n",
        );
        let table = |unclassified: &str| {
            format!(
                r#"{{"version": 1, "classes": {{}}, "orion": {{}}, "references": {{"g": []}},
                    "binaries": {{"gazelle-v2": ["g"]}}, "unclassified": [{unclassified}]}}"#
            )
        };
        let c = case("s/a", "fixtures/s/a", &[]);
        let run = || {
            let check =
                crate::stderr::Check::load(dir.path(), crate::stderr::Mode::Enforce).unwrap();
            run_case_keeping(&StubEngine, dir.path(), &c, None, Some(&check))
        };

        write(dir.path(), crate::stderr::FILE, &table(""));
        let r = run();
        assert_eq!(r.status, Status::Fail);
        assert_eq!(r.mismatches[0].shape, Shape::StderrUnclassified);
        assert_eq!(
            r.mismatches[0].kind.as_deref(),
            Some("gazelle: a new kind of line")
        );

        write(
            dir.path(),
            crate::stderr::FILE,
            &table(
                r#"{"reference": "g", "pattern": "^gazelle: a new", "example": "gazelle: a new kind of line", "why": "w"}"#,
            ),
        );
        assert_eq!(run().status, Status::Pass);
    }

    #[test]
    fn argument_drift_and_missing_fixtures_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "fixtures/s/a/arguments.txt", "-mode=fix\n");
        let r = run_case(&StubEngine, dir.path(), &case("s/a", "fixtures/s/a", &[]));
        assert_eq!(r.status, Status::Error);
        assert!(r.error.unwrap().contains("arguments"));
        let r = run_case(&StubEngine, dir.path(), &case("s/b", "fixtures/s/b", &[]));
        assert_eq!(r.status, Status::Error);
    }
}
