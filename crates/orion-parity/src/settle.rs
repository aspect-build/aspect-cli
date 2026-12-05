//! Settling the expected output of a tier-1 case with the pinned reference
//! generator, so no expected file is ever written from Orion's output.
//!
//! A case of a suite the importer does not own can be settled: the
//! hand-authored suite, [`HAND_AUTHORED_SUITE`]. Of the suites listed in
//! `orion/parity/import/sources.json`, which hold the references' own expected
//! output, only a case its source lists as `settled` can: one whose upstream
//! suite runs an older generator than the reference. The importer keeps what
//! settling writes, and the inputs stay the upstream ones, so settling an
//! imported case may not rename an input.
//!
//! In a settled fixture, settling owns every `.out` file and the three
//! `expected*.txt` files; the author writes the inputs, `arguments.txt`, a
//! root `MODULE.aspect` and `gitTracked.txt`, and the case's `corpus.json`
//! entry. Settling:
//!
//! 1. runs the engine (the reference engine, from the CLI) on the inputs, and
//!    refuses when the engine cannot run the case, is killed, or exits with any
//!    code other than the one the caller expects (0 by default);
//! 2. works out the record of the run: a `.in` input gets a `.out` with its
//!    content after the run; a plain input the run changed becomes
//!    `<name>.in` with a `<name>.out`; a plain input the run deleted becomes
//!    `<name>.in` alone, both refused for an imported case; a BUILD file the
//!    run created gets `<path>.out`. Other new files are left out and
//!    reported. The cleaned stdout and stderr (when the case checks them) and
//!    a non-zero exit code go to the `expected*.txt` files;
//! 3. replaces the `.out` and `expected*.txt` files of an earlier settle with
//!    that record;
//! 4. runs the case again through the harness with the same engine and refuses
//!    unless it passes, putting the fixture back as it was.
//!
//! A refusal leaves the fixture as it was.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::compare::is_build_file;
use crate::corpus::{Case, Oracle, ReferenceSkew, Source};
use crate::engine::{Engine, EngineInput};
use crate::fixture::{
    self, ARGUMENTS, EXPECTED_EXIT_CODE, EXPECTED_STDERR, EXPECTED_STDOUT, Fixture, clean_output,
};
use crate::runner::{self, Status};

/// The suite of hand-authored regression cases, which the importer never
/// rewrites.
pub const HAND_AUTHORED_SUITE: &str = "orion-regressions";

/// What a settle wrote, as paths relative to the fixture directory.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Settled {
    pub written: Vec<String>,
    /// Plain inputs renamed to `<name>.in`, as `(from, to)`.
    pub renamed: Vec<(String, String)>,
    /// New files the run created that are not BUILD files, relative to the case
    /// root.
    pub ignored: Vec<String>,
}

#[derive(Deserialize)]
struct ImportManifest {
    sources: Vec<ImportSource>,
}

#[derive(Deserialize)]
struct ImportSource {
    suite: String,
}

/// The suites the importer owns: those `<parity_dir>/import/sources.json` lists.
pub fn imported_suites(parity_dir: &Path) -> Result<BTreeSet<String>> {
    let path = parity_dir.join("import/sources.json");
    let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let sources: ImportManifest =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    Ok(sources.sources.into_iter().map(|s| s.suite).collect())
}

/// An input of the fixture: where it lives in the fixture directory and whether
/// it is a `.in` file.
struct Input {
    /// The fixture file, relative to the fixture directory.
    file: String,
    dot_in: bool,
}

/// The fixture's inputs by their path in the case tree, and its config files.
fn inputs(dir: &Path) -> Result<(BTreeMap<String, Input>, Vec<String>)> {
    let mut files = Vec::new();
    fixture::walk(dir, "", &mut files)?;
    let mut inputs = BTreeMap::new();
    let mut owned = Vec::new();
    for (rel, _) in files {
        let name = rel.rsplit('/').next().unwrap_or(&rel);
        if [EXPECTED_STDOUT, EXPECTED_STDERR, EXPECTED_EXIT_CODE].contains(&name)
            || rel.ends_with(".out")
        {
            owned.push(rel);
            continue;
        }
        if name == ARGUMENTS || rel == fixture::MODULE || rel == fixture::GIT_TRACKED {
            continue;
        }
        let logical = fixture::undot_test(&rel);
        match logical.strip_suffix(".in") {
            Some(path) => inputs.insert(
                path.to_string(),
                Input {
                    file: rel.clone(),
                    dot_in: true,
                },
            ),
            None => inputs.insert(
                logical,
                Input {
                    file: rel.clone(),
                    dot_in: false,
                },
            ),
        };
    }
    Ok((inputs, owned))
}

/// Settles `case` with `engine`, requiring it to exit with `expect_exit_code`.
/// See the module docs.
pub fn settle(
    engine: &dyn Engine,
    parity_dir: &Path,
    case: &Case,
    expect_exit_code: i32,
) -> Result<Settled> {
    if let Some(feature) = &case.orion_only {
        bail!(
            "{}: an Orion-only case ({feature}) has no reference output to settle; its expected output is Orion's",
            case.id
        );
    }
    let imported = imported_suites(parity_dir)?.contains(case.suite());
    if imported && case.settled.is_none() {
        bail!(
            "{}: suite {} is imported; its expected output is the reference suite's own unless sources.json lists the case as settled",
            case.id,
            case.suite()
        );
    }
    let Source::Fixture { fixture: rel } = &case.source else {
        bail!("{}: only fixture cases can be settled", case.id);
    };
    if case.oracle != Oracle::Tree {
        bail!("{}: only tree cases can be settled", case.id);
    }
    let dir = parity_dir.join(rel);

    let (inputs, owned) = inputs(&dir)?;
    let fixture = Fixture::load(&dir)?;
    if fixture.arguments != case.arguments {
        bail!(
            "{}: corpus arguments {:?} disagree with arguments.txt {:?}",
            case.id,
            case.arguments,
            fixture.arguments
        );
    }

    let tmp = tempfile::Builder::new()
        .prefix("orion-parity-settle-")
        .tempdir()?;
    let root = tmp.path().canonicalize()?.join(runner::root_name(rel));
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
        bail!(
            "{}: the {} engine cannot run it: {reason}",
            case.id,
            engine.name()
        );
    }
    let out = engine.run(&input);
    if out.exit_code != expect_exit_code {
        bail!(
            "{}: the {} engine exited {} (expected {expect_exit_code}); stderr:\n{}",
            case.id,
            engine.name(),
            out.exit_code,
            out.stderr.trim_end()
        );
    }

    let mut after = Vec::new();
    fixture::walk(&root, "", &mut after)?;
    let after: BTreeMap<String, Vec<u8>> = after
        .into_iter()
        .map(|(rel, path)| Ok((rel, fs::read(&path)?)))
        .collect::<Result<_>>()?;
    let mut settled = Settled::default();
    let mut writes: Vec<(String, Vec<u8>)> = Vec::new();
    let mut write = |rel: String, content: &[u8]| writes.push((rel, content.to_vec()));
    for (path, input) in &inputs {
        let stem = if input.dot_in {
            input
                .file
                .strip_suffix(".in")
                .expect(".in file")
                .to_string()
        } else {
            input.file.clone()
        };
        match after.get(path) {
            Some(content) if input.dot_in => write(format!("{stem}.out"), content),
            None if input.dot_in => {}
            Some(content) if *content == fixture.inputs[path] => {}
            _ if imported => bail!(
                "{}: the reference changed or deleted input {}, which an imported case cannot record",
                case.id,
                input.file
            ),
            _ => {
                settled
                    .renamed
                    .push((input.file.clone(), format!("{}.in", input.file)));
                if let Some(content) = after.get(path) {
                    write(format!("{stem}.out"), content);
                }
            }
        }
    }
    for (path, content) in &after {
        if inputs.contains_key(path) {
            continue;
        }
        if is_build_file(path) {
            write(format!("{path}.out"), content);
        } else {
            settled.ignored.push(path.clone());
        }
    }
    if case.check_stdio {
        for (name, text) in [
            (EXPECTED_STDOUT, &out.stdout),
            (EXPECTED_STDERR, &out.stderr),
        ] {
            let cleaned = clean_output(text, &root);
            if !cleaned.is_empty() {
                write(name.to_string(), format!("{cleaned}\n").as_bytes());
            }
        }
    }
    if out.exit_code != 0 {
        write(
            EXPECTED_EXIT_CODE.to_string(),
            format!("{}\n", out.exit_code).as_bytes(),
        );
    }

    let earlier: Vec<(String, Vec<u8>)> = owned
        .iter()
        .map(|rel| Ok((rel.clone(), fs::read(dir.join(rel))?)))
        .collect::<Result<_>>()?;
    let written: Vec<String> = writes.iter().map(|(rel, _)| rel.clone()).collect();
    let made = missing_dirs(&dir, &written);
    let checked = apply(&dir, &owned, &settled.renamed, &writes).and_then(|()| {
        let check = runner::run_case(engine, parity_dir, case);
        if check.status != Status::Pass {
            bail!(
                "{}: the settled fixture does not pass against the {} engine: {:?} {:?}",
                case.id,
                engine.name(),
                check.status,
                check.error.as_deref().unwrap_or_default()
            );
        }
        Ok(())
    });
    if let Err(e) = checked {
        restore(&dir, &written, &made, &settled.renamed, &earlier)
            .with_context(|| format!("{}: putting the fixture back after: {e:#}", case.id))?;
        return Err(e);
    }
    settled.written = written;
    settled.written.sort();
    Ok(settled)
}

/// Replaces the fixture's `owned` files in `dir` with `writes`, after making
/// the plain inputs `renamed` `.in` files.
fn apply(
    dir: &Path,
    owned: &[String],
    renamed: &[(String, String)],
    writes: &[(String, Vec<u8>)],
) -> Result<()> {
    for rel in owned {
        fs::remove_file(dir.join(rel))?;
    }
    for (from, to) in renamed {
        fs::rename(dir.join(from), dir.join(to))?;
    }
    for (rel, content) in writes {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().expect("below the fixture"))?;
        fs::write(&path, content).with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(())
}

/// The directories below `dir` that writing the files `rels` would create,
/// deepest first.
fn missing_dirs(dir: &Path, rels: &[String]) -> Vec<PathBuf> {
    let mut out = BTreeSet::new();
    for rel in rels {
        let mut d = dir.join(rel);
        while d.pop() && d != dir && !d.exists() {
            out.insert(d.clone());
        }
    }
    let mut out: Vec<PathBuf> = out.into_iter().collect();
    out.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    out
}

/// Undoes what [`apply`] did or began: removes the files `written` and the
/// directories `made` for them, renames the `.in` files of `renamed` back,
/// and writes the `earlier` owned files again.
fn restore(
    dir: &Path,
    written: &[String],
    made: &[PathBuf],
    renamed: &[(String, String)],
    earlier: &[(String, Vec<u8>)],
) -> Result<()> {
    for rel in written {
        match fs::remove_file(dir.join(rel)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    for d in made {
        match fs::remove_dir(d) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
    }
    for (from, to) in renamed {
        if dir.join(to).exists() {
            fs::rename(dir.join(to), dir.join(from))?;
        }
    }
    for (rel, content) in earlier {
        fs::write(dir.join(rel), content)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::EngineOutput;
    use std::collections::BTreeMap;

    fn write(root: &Path, rel: &str, content: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    fn read(root: &Path, rel: &str) -> String {
        fs::read_to_string(root.join(rel)).unwrap()
    }

    /// Rewrites `BUILD.bazel`, adds `sub/BUILD.bazel` and a cache file, deletes
    /// `gone.txt`, prints the workspace path, and exits with `EXIT` from the
    /// case environment.
    struct FakeReference;
    impl Engine for FakeReference {
        fn name(&self) -> &str {
            "fake"
        }
        fn skip_reason(&self, input: &EngineInput<'_>) -> Option<String> {
            (input.reference == "none").then(|| "no such reference".to_string())
        }
        fn run(&self, input: &EngineInput<'_>) -> EngineOutput {
            let root = input.root;
            fs::write(root.join("BUILD.bazel"), "x(name = \"root\")\n").unwrap();
            fs::create_dir_all(root.join("sub")).unwrap();
            fs::write(root.join("sub/BUILD.bazel"), "x(name = \"sub\")\n").unwrap();
            fs::write(root.join("cache.bin"), "junk").unwrap();
            let _ = fs::remove_file(root.join("gone.txt"));
            EngineOutput {
                exit_code: input.env.get("EXIT").map_or(0, |e| e.parse().unwrap()),
                stdout: format!("wrote {}/BUILD.bazel\n", root.display()),
                ..Default::default()
            }
        }
    }

    fn parity_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "import/sources.json",
            r#"{"sources": [{"suite": "gazelle-go"}]}"#,
        );
        let f = "fixtures/orion-regressions/case";
        write(dir.path(), &format!("{f}/BUILD.bazel"), "# old\n");
        write(dir.path(), &format!("{f}/keep.txt"), "kept\n");
        write(dir.path(), &format!("{f}/gone.txt"), "gone\n");
        write(dir.path(), &format!("{f}/sub/a.go"), "package a\n");
        write(dir.path(), &format!("{f}/MODULE.aspect"), "# config\n");
        dir
    }

    fn case(suite: &str) -> Case {
        Case {
            id: format!("{suite}/case"),
            tier: 1,
            source: Source::Fixture {
                fixture: "fixtures/orion-regressions/case".into(),
            },
            languages: vec!["go".into()],
            reference: "gazelle-v2".into(),
            oracle: Oracle::Tree,
            arguments: vec![],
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

    #[test]
    fn records_the_reference_run() {
        let dir = parity_dir();
        let f = dir.path().join("fixtures/orion-regressions/case");
        let s = settle(&FakeReference, dir.path(), &case(HAND_AUTHORED_SUITE), 0).unwrap();
        assert_eq!(
            s.written,
            vec![
                "BUILD.bazel.out",
                "expectedStdout.txt",
                "sub/BUILD.bazel.out"
            ]
        );
        assert_eq!(
            s.renamed,
            vec![
                ("BUILD.bazel".to_string(), "BUILD.bazel.in".to_string()),
                ("gone.txt".to_string(), "gone.txt.in".to_string())
            ]
        );
        assert_eq!(s.ignored, vec!["cache.bin"]);
        assert_eq!(read(&f, "BUILD.bazel.in"), "# old\n");
        assert_eq!(read(&f, "BUILD.bazel.out"), "x(name = \"root\")\n");
        assert_eq!(read(&f, "keep.txt"), "kept\n");
        assert_eq!(
            read(&f, "MODULE.aspect"),
            "# config\n",
            "config, not an input"
        );
        assert_eq!(
            read(&f, "expectedStdout.txt"),
            "wrote %WORKSPACEPATH%/BUILD.bazel\n"
        );
        assert!(!f.join("gone.txt.out").exists());

        let again = settle(&FakeReference, dir.path(), &case(HAND_AUTHORED_SUITE), 0).unwrap();
        assert!(again.renamed.is_empty(), "{again:?}");
        assert_eq!(again.written, s.written);
        assert_eq!(read(&f, "BUILD.bazel.out"), "x(name = \"root\")\n");
    }

    #[test]
    fn refuses_unexpected_exit_codes_and_records_expected_ones() {
        let dir = parity_dir();
        let mut c = case(HAND_AUTHORED_SUITE);
        c.env.insert("EXIT".into(), "1".into());
        let err = settle(&FakeReference, dir.path(), &c, 0).unwrap_err();
        assert!(format!("{err:#}").contains("exited 1"), "{err:#}");
        let s = settle(&FakeReference, dir.path(), &c, 1).unwrap();
        assert!(s.written.contains(&"expectedExitCode.txt".to_string()));
        let f = dir.path().join("fixtures/orion-regressions/case");
        assert_eq!(read(&f, "expectedExitCode.txt"), "1\n");
    }

    #[test]
    fn a_refused_settle_leaves_the_fixture_as_it_was() {
        let dir = parity_dir();
        let f = dir.path().join("fixtures/orion-regressions/case");
        write(&f, "sub/BUILD.bazel.out", "# earlier\n");
        write(&f, "expectedStderr.txt", "earlier\n");
        let before = || {
            let mut files = Vec::new();
            fixture::walk(&f, "", &mut files).unwrap();
            files
                .into_iter()
                .map(|(rel, path)| (rel, fs::read(path).unwrap()))
                .collect::<BTreeMap<_, _>>()
        };
        let want = before();

        // The reference rewrites the plain input BUILD.bazel, which an
        // imported case cannot record.
        let mut c = case("gazelle-go");
        c.settled = Some("an older generator".into());
        let err = settle(&FakeReference, dir.path(), &c, 0).unwrap_err();
        assert!(
            format!("{err:#}").contains("changed or deleted input"),
            "{err:#}"
        );
        assert_eq!(before(), want);

        // The settled fixture fails its check, as the reference writes
        // something else the second time.
        let err = settle(
            &Unsteady(std::sync::atomic::AtomicUsize::new(0)),
            dir.path(),
            &case(HAND_AUTHORED_SUITE),
            0,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("does not pass"), "{err:#}");
        assert_eq!(before(), want);
    }

    #[test]
    fn a_refused_settle_removes_the_directories_it_made() {
        let dir = parity_dir();
        let f = dir.path().join("fixtures/orion-regressions/case");
        fs::remove_dir_all(f.join("sub")).unwrap();
        let err = settle(
            &Unsteady(std::sync::atomic::AtomicUsize::new(0)),
            dir.path(),
            &case(HAND_AUTHORED_SUITE),
            0,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("does not pass"), "{err:#}");
        assert!(!f.join("sub").exists());
        assert!(f.join("BUILD.bazel").exists());
    }

    /// [`FakeReference`] on its first run; later runs write another root
    /// BUILD file.
    struct Unsteady(std::sync::atomic::AtomicUsize);
    impl Engine for Unsteady {
        fn name(&self) -> &str {
            "unsteady"
        }
        fn skip_reason(&self, input: &EngineInput<'_>) -> Option<String> {
            FakeReference.skip_reason(input)
        }
        fn run(&self, input: &EngineInput<'_>) -> EngineOutput {
            let out = FakeReference.run(input);
            if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) > 0 {
                fs::write(input.root.join("BUILD.bazel"), "x(name = \"other\")\n").unwrap();
            }
            out
        }
    }

    #[test]
    fn refuses_imported_suites_and_cases_the_engine_cannot_run() {
        let dir = parity_dir();
        let err = settle(&FakeReference, dir.path(), &case("gazelle-go"), 0).unwrap_err();
        assert!(format!("{err:#}").contains("imported"), "{err:#}");
        let mut c = case(HAND_AUTHORED_SUITE);
        c.reference = "none".into();
        let err = settle(&FakeReference, dir.path(), &c, 0).unwrap_err();
        assert!(format!("{err:#}").contains("cannot run"), "{err:#}");
        let mut c = case(HAND_AUTHORED_SUITE);
        c.arguments = vec!["-x".into()];
        assert!(settle(&FakeReference, dir.path(), &c, 0).is_err());
    }
}
