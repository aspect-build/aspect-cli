//! Watch mode held to fresh runs on parity cases: `orion-parity watch` (tier
//! 1) and `orion-parity tier2 watch` (tier 2).
//!
//! [`check`] runs a case's tree through an [`orion_core::Watch`] with the
//! case's languages and options, applying a script of edits derived from the
//! tree ([`script`]): touching, removing and restoring a source file, adding
//! and removing a directory, editing and deleting a BUILD file by hand,
//! adding a directive, and renaming a package and back. Each cycle gets the
//! paths the edit changed, as a watcher reports them, and must leave every
//! BUILD file as a fresh run of the engine on a copy of the tree taken before
//! the cycle does, exiting and printing alike; a cycle that wrote files is
//! followed by the cycle of its own writes, held to the same. The fresh runs
//! are what the case is scored with, so the check needs no expectation of
//! its own.
//!
//! [`bench`] measures a one-file change: the cycle after touching a source
//! file, against a fresh run on the same tree with a warm extraction cache
//! and the languages loaded.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use orion_core::{Options, Watch};

use crate::engine::{Engine, EngineInput};
use crate::orion::OrionEngine;

/// The extensions of the files the script edits as sources.
const SOURCE_EXTENSIONS: &[&str] = &[
    "go", "proto", "py", "ts", "tsx", "js", "jsx", "mjs", "kt", "c", "cc", "cpp", "h", "hpp", "bzl",
];

/// One change to the tree.
#[derive(Debug, Clone)]
enum Edit {
    Write(String, Vec<u8>),
    Remove(String),
    Rename(String, String),
}

/// A step of the script: what it does, its edits, and the paths a watcher
/// reports for them.
#[derive(Debug, Clone)]
pub struct Step {
    pub what: String,
    edits: Vec<Edit>,
    pub changed: Vec<String>,
}

/// What one checked cycle did.
#[derive(Debug, Clone)]
pub struct Checked {
    pub what: String,
    pub elapsed: Duration,
    pub regenerated: usize,
    pub written: usize,
    /// How the cycle differs from the fresh run, if it does.
    pub mismatch: Option<String>,
}

/// Every file under `root`, `.git` left out, by path relative to it.
fn files(root: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        for e in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            let path = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            let ty = e.file_type()?;
            if ty.is_dir() {
                if name != ".git" {
                    stack.push((e.path(), path));
                }
            } else if ty.is_file() {
                out.insert(path, fs::read(e.path())?);
            }
        }
    }
    Ok(out)
}

fn is_build_file(path: &str) -> bool {
    let base = path.rsplit('/').next().unwrap_or(path);
    base == "BUILD" || base.starts_with("BUILD.")
}

fn parent(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(p, _)| p)
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// The script of edits for the tree at `root`, from its sorted source files,
/// or None when it has no file to edit.
pub fn script(root: &Path) -> Result<Option<Vec<Step>>> {
    let tree = files(root)?;
    let mut sources: Vec<&String> = tree
        .keys()
        .filter(|p| !is_build_file(p))
        .filter(|p| {
            p.rsplit_once('.')
                .is_some_and(|(_, ext)| SOURCE_EXTENSIONS.contains(&ext))
        })
        .collect();
    if sources.is_empty() {
        sources = tree
            .keys()
            .filter(|p| !is_build_file(p) && p.contains('/'))
            .collect();
    }
    if sources.is_empty() {
        return Ok(None);
    }
    let s1 = sources[sources.len() / 2].clone();
    let s2 = sources[sources.len() / 3].clone();
    let dir = parent(&s1).to_owned();
    let base = s1.rsplit('/').next().unwrap_or(&s1).to_owned();
    let content = |p: &str| tree[p].clone();
    let build = ["BUILD.bazel", "BUILD"]
        .iter()
        .map(|n| join(&dir, n))
        .find(|p| tree.contains_key(p));
    let mut steps = vec![Step {
        what: "the first cycle".into(),
        edits: Vec::new(),
        changed: Vec::new(),
    }];
    let mut step = |what: &str, edits: Vec<Edit>, changed: Vec<String>| {
        steps.push(Step {
            what: what.to_owned(),
            edits,
            changed,
        })
    };
    let mut touched = content(&s1);
    touched.push(b'\n');
    step(
        "touch a source file",
        vec![Edit::Write(s1.clone(), touched)],
        vec![s1.clone()],
    );
    step(
        "remove a source file",
        vec![Edit::Remove(s2.clone())],
        vec![s2.clone()],
    );
    step(
        "restore it",
        vec![Edit::Write(s2.clone(), content(&s2))],
        vec![s2.clone()],
    );
    let new_dir = join(&dir, "orion_watch_new");
    let new_file = join(&new_dir, &base);
    step(
        "add a directory",
        vec![Edit::Write(new_file.clone(), content(&s1))],
        vec![new_dir.clone(), new_file],
    );
    step(
        "remove the directory",
        vec![Edit::Remove(new_dir.clone())],
        vec![new_dir],
    );
    let build_path = build.clone().unwrap_or_else(|| join(&dir, "BUILD.bazel"));
    if let Some(b) = &build {
        let mut edited = content(b);
        edited.extend_from_slice(b"\n# edited by hand\n");
        step(
            "edit a BUILD file by hand",
            vec![Edit::Write(b.clone(), edited)],
            vec![b.clone()],
        );
        step(
            "delete a BUILD file",
            vec![Edit::Remove(b.clone())],
            vec![b.clone()],
        );
    }
    step(
        "add a directive",
        vec![Edit::Write(
            build_path.clone(),
            format!("# gazelle:exclude {base}\n").into_bytes(),
        )],
        vec![build_path.clone()],
    );
    step(
        "remove the directive",
        vec![Edit::Remove(build_path.clone())],
        vec![build_path],
    );
    if !dir.is_empty() {
        let renamed = format!("{dir}_renamed");
        step(
            "rename a package",
            vec![Edit::Rename(dir.clone(), renamed.clone())],
            vec![dir.clone(), renamed.clone()],
        );
        step(
            "rename it back",
            vec![Edit::Rename(renamed.clone(), dir.clone())],
            vec![renamed, dir],
        );
    }
    Ok(Some(steps))
}

fn apply(root: &Path, edits: &[Edit]) -> Result<()> {
    for e in edits {
        match e {
            Edit::Write(p, c) => {
                let p = root.join(p);
                fs::create_dir_all(p.parent().expect("under the root"))?;
                fs::write(p, c)?;
            }
            Edit::Remove(p) => {
                let p = root.join(p);
                if p.is_dir() {
                    fs::remove_dir_all(p)?;
                } else if p.exists() {
                    fs::remove_file(p)?;
                }
            }
            Edit::Rename(from, to) => fs::rename(root.join(from), root.join(to))?,
        }
    }
    Ok(())
}

/// Copies the directory `from` to `to`, a `.git` work tree's (from a case's
/// `gitTracked.txt`) included, empty directories and all.
fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for e in fs::read_dir(from).with_context(|| format!("reading {}", from.display()))? {
        let e = e?;
        let (src, dst) = (e.path(), to.join(e.file_name()));
        let ty = e.file_type()?;
        if ty.is_dir() {
            copy_dir(&src, &dst)?;
        } else if ty.is_file() {
            fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

/// The watch session for case `input`, with the engine's languages and
/// options, running on all cores; it loads the languages as the engine does.
fn session(engine: &Arc<OrionEngine>, input: &EngineInput<'_>) -> Result<Watch, String> {
    let (_, options) = engine.prepare(input).map_err(|out| out.stderr)?;
    let engine = engine.clone();
    let owned = OwnedInput::of(input);
    let load = Box::new(move || {
        engine
            .prepare(&owned.input())
            .map(|(loaded, _)| (*loaded).clone())
            .map_err(|out| orion_core::Output {
                exit_code: out.exit_code,
                stdout: out.stdout.into_bytes(),
                stderr: out.stderr,
                failure_codes: out.failure_codes.into_iter().collect(),
                diagnostics: out.diagnostics.unwrap_or_default(),
            })
    });
    Ok(Watch::new(load, Options { jobs: 0, ..options }))
}

/// An [`EngineInput`] that owns what it names.
struct OwnedInput {
    root: PathBuf,
    arguments: Vec<String>,
    env: BTreeMap<String, String>,
    languages: Vec<String>,
    module: Option<String>,
    reference: String,
    reference_skew: Option<String>,
    orion_only: Option<String>,
    oracle: crate::corpus::Oracle,
}

impl OwnedInput {
    fn of(i: &EngineInput<'_>) -> OwnedInput {
        OwnedInput {
            root: i.root.to_path_buf(),
            arguments: i.arguments.to_vec(),
            env: i.env.clone(),
            languages: i.languages.to_vec(),
            module: i.module.map(str::to_owned),
            reference: i.reference.to_owned(),
            reference_skew: i.reference_skew.map(str::to_owned),
            orion_only: i.orion_only.map(str::to_owned),
            oracle: i.oracle,
        }
    }

    fn input(&self) -> EngineInput<'_> {
        EngineInput {
            root: &self.root,
            arguments: &self.arguments,
            env: &self.env,
            languages: &self.languages,
            module: self.module.as_deref(),
            reference: &self.reference,
            reference_skew: self.reference_skew.as_deref(),
            orion_only: self.orion_only.as_deref(),
            oracle: self.oracle,
        }
    }
}

/// One cycle after `changed` changed, held to a fresh run of `engine` on a
/// copy of the tree taken before it. Returns the check and the files the
/// cycle wrote.
fn checked_cycle(
    engine: &Arc<OrionEngine>,
    input: &EngineInput<'_>,
    watch: &mut Watch,
    what: String,
    changed: &[String],
) -> Result<(Checked, Vec<String>)> {
    let root = input.root;
    let parent_dir = root.parent().context("the root has a parent")?;
    let name = root.file_name().context("the root has a name")?;
    let tmp = tempfile::Builder::new().prefix("orion-watch-").tempdir()?;
    let fresh_parent = tmp.path().canonicalize()?;
    copy_dir(parent_dir, &fresh_parent)?;
    let fresh = fresh_parent.join(name);
    let paths: Vec<PathBuf> = changed.iter().map(PathBuf::from).collect();
    let cycle = watch.cycle(&paths, false);
    let want = engine.run(&EngineInput {
        root: &fresh,
        ..*input
    });
    let (got_tree, want_tree) = (files(root)?, files(&fresh)?);
    let fresh_root = fresh.to_string_lossy().into_owned();
    let watched_root = root.to_string_lossy().into_owned();
    let stdout = String::from_utf8_lossy(&cycle.output.stdout).into_owned();
    let stderr = want.stderr.replace(&fresh_root, &watched_root);
    let mismatch = if let Some(path) = got_tree
        .keys()
        .chain(want_tree.keys())
        .find(|p| got_tree.get(*p) != want_tree.get(*p))
    {
        Some(format!("{path} differs from a fresh run's"))
    } else if cycle.output.exit_code != want.exit_code {
        Some(format!(
            "exit code {} where a fresh run's is {}",
            cycle.output.exit_code, want.exit_code
        ))
    } else if stdout != want.stdout.replace(&fresh_root, &watched_root) {
        Some("stdout differs from a fresh run's".into())
    } else if cycle.output.stderr != stderr {
        Some(format!(
            "stderr differs from a fresh run's:\n--- watch\n{}--- fresh\n{stderr}",
            cycle.output.stderr
        ))
    } else if !cycle.ran {
        Some("the cycle ran nothing".into())
    } else {
        None
    };
    let checked = Checked {
        what,
        elapsed: cycle.elapsed,
        regenerated: cycle.regenerated.len(),
        written: cycle.written.len(),
        mismatch,
    };
    Ok((checked, cycle.written))
}

/// Runs `steps` on case `input`, whose tree is `input.root`; everything the
/// case reads lies in the root's parent directory. Returns each cycle's
/// check, up to the first that differs from a fresh run, or why the case
/// cannot be watched.
pub fn check(
    engine: &Arc<OrionEngine>,
    input: &EngineInput<'_>,
    steps: &[Step],
) -> Result<Vec<Checked>> {
    let mut watch = session(engine, input).map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut out = Vec::new();
    for step in steps {
        apply(input.root, &step.edits)?;
        let (checked, written) =
            checked_cycle(engine, input, &mut watch, step.what.clone(), &step.changed)?;
        let failed = checked.mismatch.is_some();
        out.push(checked);
        if failed {
            break;
        }
        if !written.is_empty() {
            let what = format!("{}: its own writes", step.what);
            let (own, _) = checked_cycle(engine, input, &mut watch, what, &written)?;
            let failed = own.mismatch.is_some();
            out.push(own);
            if failed {
                break;
            }
        }
    }
    Ok(out)
}

/// Latencies of a one-file change on case `input`.
#[derive(Debug, Clone)]
pub struct Bench {
    /// The first cycle: a full run, the extraction cache cold.
    pub first: Duration,
    /// Each cycle after touching a source file.
    pub cycles: Vec<Duration>,
    /// Each cycle of the writes of the cycle before, when it wrote.
    pub own: Vec<Duration>,
    /// Each fresh run on the same tree, extraction cache warm and
    /// languages loaded.
    pub fresh: Vec<Duration>,
    /// Directories each cycle generated again, and how many it updates.
    pub regenerated: Vec<usize>,
    pub updated: usize,
    /// Each rescan of the unchanged tree ([`orion_core::Watch::rescan`]),
    /// after the cycles.
    pub rescans: Vec<Duration>,
}

/// Touches a source file of case `input` `n` times, timing the cycle after
/// each touch and a fresh run on the same tree, then times `n` rescans of
/// the unchanged tree. The touch alternates between
/// appending a newline and removing it, so every cycle sees new content.
pub fn bench(engine: &Arc<OrionEngine>, input: &EngineInput<'_>, n: usize) -> Result<Bench> {
    let root = input.root;
    let steps = script(root)?.context("the tree has no file to edit")?;
    let s1 = steps[1].changed[0].clone();
    let original = fs::read(root.join(&s1))?;
    let mut watch = session(engine, input).map_err(|e| anyhow::anyhow!("{e}"))?;
    let (loaded, options) = engine
        .prepare(input)
        .map_err(|out| anyhow::anyhow!("{}", out.stderr))?;
    let specs = &loaded.specs;
    let cache = Arc::new(orion_extract::Cache::in_memory());
    let fresh_options = Options {
        jobs: 0,
        extract_cache: Some(cache),
        ..options
    };
    let first = watch.cycle(&[], false);
    if first.output.exit_code != 0 {
        anyhow::bail!("the first cycle failed:\n{}", first.output.stderr);
    }
    let mut b = Bench {
        first: first.elapsed,
        cycles: Vec::new(),
        own: Vec::new(),
        fresh: Vec::new(),
        regenerated: Vec::new(),
        updated: first.updated,
        rescans: Vec::new(),
    };
    orion_core::run(specs, &fresh_options);
    for i in 0..n {
        let mut content = original.clone();
        if i % 2 == 0 {
            content.push(b'\n');
        }
        fs::write(root.join(&s1), content)?;
        let c = watch.cycle(&[PathBuf::from(&s1)], false);
        b.cycles.push(c.elapsed);
        b.regenerated.push(c.regenerated.len());
        if !c.written.is_empty() {
            let paths: Vec<PathBuf> = c.written.iter().map(PathBuf::from).collect();
            b.own.push(watch.cycle(&paths, false).elapsed);
        }
        let start = Instant::now();
        orion_core::run(specs, &fresh_options);
        b.fresh.push(start.elapsed());
    }
    fs::write(root.join(&s1), original)?;
    watch.cycle(&[PathBuf::from(&s1)], false);
    // Past the margin a rescan looks back by, then one to settle what the
    // cycles wrote.
    std::thread::sleep(orion_core::watch::RESCAN_MARGIN * 2);
    watch.rescan();
    for _ in 0..n {
        let start = Instant::now();
        if let Some(c) = watch.rescan() {
            anyhow::bail!("a rescan of the unchanged tree ran a cycle: {c:?}");
        }
        b.rescans.push(start.elapsed());
    }
    Ok(b)
}

/// What checking one case found.
#[derive(Debug)]
pub struct CaseReport {
    pub id: String,
    /// The cycles checked, or why the case was not watched.
    pub outcome: Result<Vec<Checked>, String>,
}

impl CaseReport {
    /// The first cycle that differs from a fresh run, if one does.
    pub fn mismatch(&self) -> Option<&Checked> {
        self.outcome
            .as_ref()
            .ok()?
            .iter()
            .find(|c| c.mismatch.is_some())
    }
}

/// Checks case `input`: its script, unless the engine skips it or the tree
/// has nothing to edit.
pub(crate) fn check_case(
    engine: &Arc<OrionEngine>,
    id: &str,
    input: &EngineInput<'_>,
) -> CaseReport {
    let outcome = (|| -> Result<Vec<Checked>, String> {
        if let Some(reason) = engine.skip_reason(input) {
            return Err(format!("skipped: {reason}"));
        }
        let steps = script(input.root)
            .map_err(|e| format!("{e:#}"))?
            .ok_or("no file to edit")?;
        check(engine, input, &steps).map_err(|e| format!("{e:#}"))
    })();
    CaseReport {
        id: id.to_owned(),
        outcome,
    }
}

/// Checks the tier-1 cases `cases` whose oracle is the tree, `jobs` at a
/// time.
pub fn tier1(parity_dir: &Path, cases: &[&crate::corpus::Case], jobs: usize) -> Vec<CaseReport> {
    use crate::corpus::{Oracle, ReferenceSkew, Source};
    use crate::fixture::Fixture;
    let engine = Arc::new(OrionEngine::new(parity_dir));
    let cases: Vec<&&crate::corpus::Case> =
        cases.iter().filter(|c| c.oracle == Oracle::Tree).collect();
    crate::tier2::parallel(&cases, jobs, |case| {
        let setup = (|| -> Result<(tempfile::TempDir, PathBuf, Option<String>)> {
            let Source::Fixture { fixture } = &case.source else {
                anyhow::bail!("not a fixture");
            };
            let fx = Fixture::load(&parity_dir.join(fixture.as_str()))?;
            let tmp = tempfile::Builder::new()
                .prefix("orion-watch-case-")
                .tempdir()?;
            let root = tmp
                .path()
                .canonicalize()?
                .join(crate::runner::root_name(fixture.as_str()));
            fs::create_dir(&root)?;
            fx.materialize(&root)?;
            Ok((tmp, root, fx.module))
        })();
        let (_tmp, root, module) = match setup {
            Ok(s) => s,
            Err(e) => {
                return CaseReport {
                    id: case.id.clone(),
                    outcome: Err(format!("{e:#}")),
                };
            }
        };
        let input = EngineInput {
            root: &root,
            arguments: &case.arguments,
            env: &case.env,
            languages: &case.languages,
            module: module.as_deref(),
            reference: &case.reference,
            reference_skew: case.reference_skew.as_ref().map(ReferenceSkew::reason),
            orion_only: case.orion_only.as_deref(),
            oracle: case.oracle,
        };
        check_case(&engine, &case.id, &input)
    })
}

/// Prints one line per case that differs or could not be watched and a
/// summary, and returns whether every watched case matched.
pub fn print_reports(reports: &[CaseReport]) -> bool {
    let (mut watched, mut cycles, mut unwatched, mut failed) = (0, 0, 0, 0);
    for r in reports {
        match &r.outcome {
            Err(e) => {
                unwatched += 1;
                if !e.starts_with("skipped") && e != "no file to edit" {
                    println!("{}: not watched: {e}", r.id);
                }
            }
            Ok(checked) => {
                watched += 1;
                cycles += checked.len();
                if let Some(c) = r.mismatch() {
                    failed += 1;
                    println!(
                        "{}: {}: {}",
                        r.id,
                        c.what,
                        c.mismatch.as_deref().unwrap_or("")
                    );
                }
            }
        }
    }
    println!(
        "{watched} cases watched over {cycles} cycles, {failed} differing from a fresh run; {unwatched} not watched"
    );
    failed == 0
}
