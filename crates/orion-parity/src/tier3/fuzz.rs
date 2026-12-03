//! `orion-parity fuzz`: a seeded differential fuzzing session.
//!
//! Each step picks a repository of the selection, generates its ops
//! ([`super::mutations`]), and runs the pinned reference and the engine under test
//! on two copies of the mutated tree, with the repository's own invocation and
//! inputs, as tier 2 settles and runs a case ([`crate::tier2::case`]). The BUILD
//! files of the two trees and the exit codes must be equal; a difference is a
//! finding, described by tier 2's mismatches.
//!
//! A timed session stops starting steps at `--time`, and its minimisations
//! stop shrinking [`MINIMISE_GRACE`] later, each keeping what it has.
//!
//! Steps are grouped by [`signature`]. The first steps of a signature
//! (`--per-signature`) are confirmed by a second run, which must show the
//! difference again with the reference's output unchanged (a reference whose
//! output varies between runs is reported, not minimised), and minimised
//! ([`super::minimize`]), held to the primary mismatch, the first of the
//! step's sorted mismatches; the rest are counted. A minimised finding's key
//! is the signature of its minimised input and the labels of the ops that
//! input kept ([`finding_key`]); a key some recorded tier-3 case has is known.
//!
//! The session writes `findings.json` to its output directory and prints the
//! signatures, each with its count and the command that replays its first
//! step, and each minimised finding with its input patch and the difference.
//! With `--record`, each minimised finding with a new signature becomes a
//! tier-3 case ([`record`]).
//!
//! Exit codes: 0 when no step found a new signature, 1 when one did, 2 when the
//! session could not run.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use super::minimize::{self, Changes};
use super::mutations::{self, Op, Repo as GenRepo};
use super::rng::Rng;
use super::view::Source;
use crate::compare::{Mismatch, Shape};
use crate::engine::{self, Engine};
use crate::repos::{Repo, Repos};
use crate::tier2::case::{self, RepoTree};
use crate::tier2::fetch;
use crate::tier2::kinds::KindsTable;
use crate::tier2::manifest::{CaseRecipe, Manifest, RepoCases, fuzz_input_path};
use crate::tier2::mutate::Mutation;
use crate::tier2::patch::{self, Files};
use crate::tier2::{Selection, tier2_dir};

/// What a session does.
#[derive(Debug, Clone)]
pub struct Options {
    pub seed: u64,
    /// Steps to run, when no time limit is given.
    pub budget: Option<u64>,
    /// How long to keep starting steps.
    pub time: Option<Duration>,
    /// Run only this step, and print its ops.
    pub step: Option<u64>,
    /// The most ops one step makes.
    pub max_ops: usize,
    /// The engine under test.
    pub engine: String,
    pub jobs: usize,
    /// Minimised findings per signature.
    pub per_signature: usize,
    /// Trials one minimisation may run.
    pub trials: usize,
    pub out: PathBuf,
    pub record: bool,
    /// Where to leave each minimised finding's trees, for triage.
    pub keep: Option<PathBuf>,
    /// Instead of a session, record the findings of this earlier session's
    /// `findings.json` (those of `step`, if given) on the selected
    /// repositories.
    pub record_from: Option<PathBuf>,
}

/// One repository as a session uses it.
struct Target {
    repo: Repo,
    rc: RepoCases,
    tree: RepoTree,
    src: Source,
    kinds: BTreeMap<String, crate::tier2::kinds::KindInfo>,
    hand_written: BTreeSet<crate::tier2::mutate::RuleRef>,
}

/// Both engines' results on one tree.
struct Outcome {
    mismatches: Vec<Mismatch>,
    want: Files,
    got: Files,
    want_exit: i32,
    got_exit: i32,
    reference_stderr: String,
    engine_stderr: String,
}

/// A minimised finding, as `findings.json` records it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub repo: String,
    pub step: u64,
    /// The command that replays the step.
    pub replay: String,
    /// The signature of the step as generated.
    pub raw_signature: String,
    /// The finding's key: the signature of the minimised input and the labels
    /// of the ops it kept.
    pub signature: String,
    pub known: bool,
    /// The labels of the ops minimisation kept.
    pub ops: Vec<String>,
    pub trials: usize,
    /// The minimised input, as a patch against the checkout.
    pub input: String,
    /// The patch from the reference's BUILD files to the engine's.
    pub diff: String,
    pub reference_exit: i32,
    pub engine_exit: i32,
    /// The last lines of the reference's stderr.
    pub reference_stderr: String,
    /// The last lines of the engine's stderr.
    pub engine_stderr: String,
    /// The tier-3 case recorded for it, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded: Option<String>,
    #[serde(skip, default)]
    changes: Changes,
}

/// Steps that found one signature.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Group {
    pub steps: usize,
    /// Whether every finding minimised from these steps is known.
    pub known: bool,
    pub first: String,
    pub repos: BTreeSet<String>,
    pub ops: BTreeMap<String, usize>,
    #[serde(skip, default)]
    claimed: usize,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Report {
    seed: u64,
    steps: u64,
    agreed: u64,
    differed: u64,
    errors: u64,
    seconds: f64,
    groups: BTreeMap<String, Group>,
    findings: Vec<Finding>,
    error_samples: Vec<String>,
}

/// The signature of a difference: the reference, then each distinct
/// mismatch's shape, kind and attribute, sorted, without paths.
pub fn signature(reference: &str, mismatches: &[Mismatch]) -> String {
    let parts: BTreeSet<String> = mismatches.iter().map(part).collect();
    format!(
        "{reference}: {}",
        parts.into_iter().collect::<Vec<_>>().join("; ")
    )
}

/// A minimised finding's key: its signature, then the labels of the ops its
/// input kept, sorted and unique, so two causes of one difference are told
/// apart.
pub fn finding_key(signature: &str, ops: &[String]) -> String {
    let ops: BTreeSet<&String> = ops.iter().collect();
    format!(
        "{signature} <- {}",
        ops.into_iter().cloned().collect::<Vec<_>>().join(", ")
    )
}

fn part(m: &Mismatch) -> String {
    let mut s = m.shape.as_str().to_string();
    for x in [&m.kind, &m.attr].into_iter().flatten() {
        s.push(' ');
        s.push_str(x);
    }
    s
}

pub fn command(
    parity_dir: &Path,
    repos: &Repos,
    sel: &Selection,
    opts: &Options,
) -> Result<ExitCode> {
    let start = Instant::now();
    let dir = tier2_dir(parity_dir);
    let manifest_path = dir.join("cases.json");
    let manifest = Manifest::load(&manifest_path)?;
    let kinds = KindsTable::load(&dir.join("kinds.json"))?;
    let selected = sel.apply(&repos.repos)?;
    if opts.step.is_some() && selected.len() != 1 {
        bail!("--step replays one repository's step; name it with --repo");
    }
    let reference = engine::by_name("reference", parity_dir)?;
    let engine = engine::by_name(&opts.engine, parity_dir)?;
    let cache = fetch::cache_root()?;
    let known: BTreeSet<String> = manifest
        .repos
        .iter()
        .flat_map(|r| &r.cases)
        .filter_map(|c| c.signature.clone())
        .collect();

    let mut targets = Vec::new();
    for repo in &selected {
        let rc = manifest
            .repo(&repo.id)
            .with_context(|| format!("{} has no tier-2 cases; run `tier2 cases` first", repo.id))?
            .clone();
        let pristine = fetch::repo_dir(&cache, repo);
        fetch::verify(&pristine, &repo.commit).context("run `tier2 fetch` first")?;
        let generated = kinds.generated(&rc.reference, &rc.languages)?;
        let hand_written: BTreeSet<_> = rc.hand_written.iter().cloned().collect();
        let tree = RepoTree::load(
            pristine.clone(),
            &repo.url,
            generated.clone(),
            hand_written.clone(),
            rc.repo_config,
        )?;
        if let Some(reason) = case::skip_reason(reference.as_ref(), &rc) {
            bail!("{}: the reference cannot run it: {reason}", repo.id);
        }
        let src = Source::load(pristine, &rc.languages, &rc.reference, &tree.scan)?;
        targets.push(Target {
            repo: (*repo).clone(),
            rc,
            tree,
            src,
            kinds: generated,
            hand_written,
        });
    }
    if let Some(path) = &opts.record_from {
        return record_from(parity_dir, repos, opts, &targets, path);
    }
    println!(
        "fuzz: seed {}, {} repositories, ready in {:.1}s",
        opts.seed,
        targets.len(),
        start.elapsed().as_secs_f64()
    );

    let report = Mutex::new(Report {
        seed: opts.seed,
        ..Report::default()
    });
    let next = AtomicU64::new(opts.step.unwrap_or(0));
    let started = AtomicUsize::new(0);
    let deadline = opts.time.map(|t| Instant::now() + t);
    let last = match (opts.step, opts.budget) {
        (Some(s), _) => s + 1,
        (None, Some(b)) => b,
        (None, None) => u64::MAX,
    };
    let jobs = if opts.step.is_some() { 1 } else { opts.jobs };
    let session = Session {
        opts,
        minimise_until: deadline.map(|d| d + MINIMISE_GRACE),
        targets: &targets,
        reference: reference.as_ref(),
        engine: engine.as_ref(),
        known: &known,
        report: &report,
    };
    std::thread::scope(|scope| {
        for _ in 0..jobs.max(1) {
            scope.spawn(|| {
                loop {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        break;
                    }
                    let step = next.fetch_add(1, Ordering::Relaxed);
                    if step >= last {
                        break;
                    }
                    started.fetch_add(1, Ordering::Relaxed);
                    session.step(step);
                }
            });
        }
    });

    let mut report = report.into_inner().expect("no worker panicked");
    report.seconds = start.elapsed().as_secs_f64();
    report
        .findings
        .sort_by(|a, b| (&a.repo, a.step).cmp(&(&b.repo, b.step)));
    let findings = &report.findings;
    for (sig, g) in report.groups.iter_mut() {
        let mut of_group = findings
            .iter()
            .filter(|f| &f.raw_signature == sig)
            .peekable();
        g.known = of_group.peek().is_some() && of_group.all(|f| f.known);
    }
    if opts.record {
        record(parity_dir, repos, opts, &targets, &mut report.findings)?;
    }
    fs::create_dir_all(&opts.out)?;
    let path = opts.out.join("findings.json");
    fs::write(&path, serde_json::to_string_pretty(&report)? + "\n")
        .with_context(|| format!("writing {}", path.display()))?;
    print_report(&report, &path);
    Ok(if new_findings(&report) {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

/// Whether the session minimised a finding no recorded case has.
fn new_findings(r: &Report) -> bool {
    r.findings.iter().any(|f| !f.known)
}

/// How long after a timed session stops starting steps its minimisations
/// may go on; a minimisation still running then keeps what it has.
const MINIMISE_GRACE: Duration = Duration::from_secs(120);

struct Session<'a> {
    opts: &'a Options,
    /// When minimisation stops trying to shrink further.
    minimise_until: Option<Instant>,
    targets: &'a [Target],
    reference: &'a dyn Engine,
    engine: &'a dyn Engine,
    known: &'a BTreeSet<String>,
    report: &'a Mutex<Report>,
}

impl Session<'_> {
    fn step(&self, step: u64) {
        let t = if self.targets.len() == 1 {
            &self.targets[0]
        } else {
            let mut pick = Rng::for_pick(self.opts.seed, step);
            &self.targets[pick.below(self.targets.len())]
        };
        let repo = GenRepo {
            src: &t.src,
            kinds: &t.kinds,
            hand_written: &t.hand_written,
        };
        let ops = mutations::generate(
            &mut Rng::for_step(self.opts.seed, step, &t.repo.id),
            &repo,
            self.opts.max_ops,
        );
        let all: Vec<&Op> = ops.iter().collect();
        let changes = mutations::apply(&t.src, &all);
        let replay = format!(
            "orion-parity fuzz --seed {} --repo {} --step {step}",
            self.opts.seed, t.repo.id
        );
        if self.opts.step.is_some() {
            println!("{replay}:");
            for op in &ops {
                println!("  {}", op.label);
            }
        }
        let outcome = match self.evaluate(t, &changes) {
            Ok(o) => o,
            Err(e) => {
                let mut r = self.report.lock().expect("report");
                r.steps += 1;
                r.errors += 1;
                if r.error_samples.len() < 20 {
                    r.error_samples.push(format!("{replay}: {e:#}"));
                }
                return;
            }
        };
        if outcome.mismatches.is_empty() {
            let mut r = self.report.lock().expect("report");
            r.steps += 1;
            r.agreed += 1;
            return;
        }
        let raw = signature(&t.rc.reference, &outcome.mismatches);
        let claimed = {
            let mut r = self.report.lock().expect("report");
            r.steps += 1;
            r.differed += 1;
            let g = r.groups.entry(raw.clone()).or_insert_with(|| Group {
                first: replay.clone(),
                ..Group::default()
            });
            g.steps += 1;
            g.repos.insert(t.repo.id.clone());
            for op in &ops {
                *g.ops.entry(op.label.clone()).or_default() += 1;
            }
            let claim = g.claimed < self.opts.per_signature;
            if claim {
                g.claimed += 1;
            }
            claim || self.opts.step.is_some()
        };
        if !claimed {
            return;
        }
        let primary = outcome.mismatches[0].clone();
        let shows = |o: &Outcome| o.mismatches.iter().any(|m| same(m, &primary));
        let why = match self.evaluate(t, &changes) {
            Ok(again) if again.want != outcome.want || again.want_exit != outcome.want_exit => {
                Some("the reference's output differs between two runs".to_string())
            }
            Ok(again) if shows(&again) => None,
            Ok(_) => Some("did not reproduce".to_string()),
            Err(e) => Some(format!("{e:#}")),
        };
        if let Some(why) = why {
            let mut r = self.report.lock().expect("report");
            if r.error_samples.len() < 20 {
                r.error_samples.push(format!("{replay}: {why}"));
            }
            return;
        }
        let m = minimize::minimise(&t.src, &ops, self.opts.trials, &mut |c| {
            !self.minimise_until.is_some_and(|u| Instant::now() >= u)
                && self.evaluate(t, c).is_ok_and(|o| shows(&o))
        });
        let last = match self.evaluate(t, &m.changes) {
            Ok(last) if !last.mismatches.is_empty() => last,
            other => {
                let why = match other {
                    Ok(_) => "the minimised input shows no difference: an engine's output varies"
                        .to_string(),
                    Err(e) => format!("{e:#}"),
                };
                let mut r = self.report.lock().expect("report");
                if r.error_samples.len() < 20 {
                    r.error_samples.push(format!("{replay}: {why}"));
                }
                return;
            }
        };
        let (from, to) = input_files(&t.src, &m.changes);
        let finding = Finding {
            repo: t.repo.id.clone(),
            step,
            replay,
            raw_signature: raw,
            signature: finding_key(&signature(&t.rc.reference, &last.mismatches), &m.ops),
            known: false,
            ops: m.ops,
            trials: m.trials,
            input: String::from_utf8_lossy(&patch::diff(&from, &to)).into_owned(),
            diff: String::from_utf8_lossy(&patch::diff(&last.want, &last.got)).into_owned(),
            reference_exit: last.want_exit,
            engine_exit: last.got_exit,
            reference_stderr: tail(&last.reference_stderr, 8),
            engine_stderr: tail(&last.engine_stderr, 8),
            recorded: None,
            changes: m.changes,
        };
        if let Some(keep) = &self.opts.keep {
            let dest = keep.join(format!("{}-s{}-{step}", t.repo.id, self.opts.seed));
            if let Err(e) = self.keep(t, &finding, &dest) {
                eprintln!("keeping {}: {e:#}", dest.display());
            }
        }
        let mut r = self.report.lock().expect("report");
        let known = self.known.contains(&finding.signature);
        r.findings.push(Finding { known, ..finding });
    }

    /// Leaves a finding's minimised input under `dest`: `input/` as mutated,
    /// `reference/` and `engine/` as each engine left it, each with the
    /// engine's `stdout.txt`, `stderr.txt` and `exit_code.txt` beside it, and
    /// `input.patch` and `diff.patch`.
    fn keep(&self, t: &Target, f: &Finding, dest: &Path) -> Result<()> {
        if dest.exists() {
            fs::remove_dir_all(dest)?;
        }
        for (name, engine) in [
            ("input", None),
            ("reference", Some(self.reference)),
            ("engine", Some(self.engine)),
        ] {
            let base = dest.join(name);
            fs::create_dir_all(&base)?;
            let root = case::materialize_in(&t.tree, &f.changes, &base)?;
            if let Some(engine) = engine {
                let out = case::run_engine(engine, &t.rc, &root);
                fs::write(base.join("stdout.txt"), &out.stdout)?;
                fs::write(base.join("stderr.txt"), &out.stderr)?;
                fs::write(base.join("exit_code.txt"), format!("{}\n", out.exit_code))?;
            }
        }
        fs::write(dest.join("input.patch"), &f.input)?;
        fs::write(dest.join("diff.patch"), &f.diff)?;
        Ok(())
    }

    /// Runs both engines on the checkout with `changes`.
    fn evaluate(&self, t: &Target, changes: &Changes) -> Result<Outcome> {
        let a = case::materialize(&t.tree, changes)?;
        let want_out = case::run_engine(self.reference, &t.rc, &a.root);
        if want_out.exit_code < 0 {
            bail!("the reference failed: {}", tail(&want_out.stderr, 3));
        }
        let want = crate::tier2::tree::build_files(&a.root)?;
        let b = case::materialize(&t.tree, changes)?;
        let got_out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            case::run_engine(self.engine, &t.rc, &b.root)
        }));
        let got = crate::tier2::tree::build_files(&b.root)?;
        let (mismatches, got_exit, engine_stderr) = match got_out {
            Ok(out) => (
                case::compare(&want, &got, want_out.exit_code, out.exit_code),
                out.exit_code,
                out.stderr,
            ),
            Err(_) => (
                vec![Mismatch {
                    shape: Shape::Panic,
                    path: None,
                    kind: None,
                    attr: None,
                }],
                -1,
                "panicked".to_string(),
            ),
        };
        Ok(Outcome {
            mismatches,
            want,
            got,
            want_exit: want_out.exit_code,
            got_exit,
            reference_stderr: want_out.stderr,
            engine_stderr,
        })
    }
}

/// Whether two mismatches are the same difference, wherever it is.
fn same(a: &Mismatch, b: &Mismatch) -> bool {
    a.shape == b.shape && a.kind == b.kind && a.attr == b.attr
}

/// The checkout's and the changed contents of the files `changes` touches.
fn input_files(src: &Source, changes: &Changes) -> (Files, Files) {
    let mut from = Files::new();
    let mut to = Files::new();
    for (path, content) in changes {
        if src.files.contains(path)
            && let Ok(bytes) = fs::read(src.pristine.join(path))
        {
            from.insert(path.clone(), bytes);
        }
        if let Some(c) = content {
            to.insert(path.clone(), c.clone().into_bytes());
        }
    }
    (from, to)
}

fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// Records the findings of an earlier session's `findings.json` on `targets`'
/// repositories, those of `opts.step` if given, as [`record`] does: so a
/// finding Orion no longer shows can still become a case.
fn record_from(
    parity_dir: &Path,
    repos: &Repos,
    opts: &Options,
    targets: &[Target],
    path: &Path,
) -> Result<ExitCode> {
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let report: Report =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    let mut findings = Vec::new();
    for mut f in report.findings {
        let Some(t) = targets.iter().find(|t| t.repo.id == f.repo) else {
            continue;
        };
        if opts.step.is_some_and(|s| s != f.step) {
            continue;
        }
        f.changes = t.tree.apply_input(f.input.as_bytes())?;
        f.known = false;
        findings.push(f);
    }
    if findings.is_empty() {
        bail!("{} has no finding on the selection", path.display());
    }
    let opts = Options {
        seed: report.seed,
        ..opts.clone()
    };
    record(parity_dir, repos, &opts, targets, &mut findings)?;
    for f in &findings {
        match &f.recorded {
            Some(id) => println!("{}-s{}-{}: recorded as {id}", f.repo, report.seed, f.step),
            None => println!(
                "{}-s{}-{}: not recorded: a recorded case has its key",
                f.repo, report.seed, f.step
            ),
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Records each minimised finding whose signature no recorded case has (one
/// per signature) as a tier-3 case: its input patch under `orion/parity/tier3/`,
/// a `fuzz` recipe in `tier2/cases.json`, then the repositories' unsettled
/// cases settled (`tier2 settle`) and run with the engine under test into the
/// scoreboard (`tier2 run --update-scoreboard`).
fn record(
    parity_dir: &Path,
    repos: &Repos,
    opts: &Options,
    targets: &[Target],
    findings: &mut [Finding],
) -> Result<()> {
    let dir = tier2_dir(parity_dir);
    let manifest_path = dir.join("cases.json");
    let mut manifest = Manifest::load(&manifest_path)?;
    let mut seen: BTreeSet<String> = manifest
        .repos
        .iter()
        .flat_map(|r| &r.cases)
        .filter_map(|c| c.signature.clone())
        .collect();
    let mut touched = BTreeSet::new();
    for f in findings.iter_mut() {
        if f.known || !seen.insert(f.signature.clone()) || f.changes.is_empty() {
            continue;
        }
        let t = targets
            .iter()
            .find(|t| t.repo.id == f.repo)
            .expect("a target");
        let name = format!("s{}-{}", opts.seed, f.step);
        let id = format!("{}/{}/{name}", f.repo, Mutation::Fuzz.as_str());
        let rel = fuzz_input_path(&f.repo, &name);
        let path = parity_dir.join(&rel);
        fs::create_dir_all(path.parent().expect("has a parent"))?;
        fs::write(&path, &f.input).with_context(|| format!("writing {}", path.display()))?;
        let changes = t.tree.apply_input(f.input.as_bytes())?;
        if changes != f.changes {
            bail!("{rel} does not reproduce the minimised input");
        }
        let mut rc = manifest.repo(&f.repo).expect("loaded").clone();
        rc.cases.retain(|c| c.id != id);
        rc.cases.push(CaseRecipe {
            id: id.clone(),
            mutation: Mutation::Fuzz,
            path: Some(name),
            input: case::digest(&changes),
            expected: None,
            exit_code: 0,
            signature: Some(f.signature.clone()),
            origin: Some(f.replay.clone()),
            accepted: None,
            note: None,
        });
        manifest.put(rc);
        f.recorded = Some(id);
        touched.insert(f.repo.clone());
    }
    if touched.is_empty() {
        return Ok(());
    }
    manifest.save(&manifest_path)?;
    let sel = Selection {
        repos: touched.into_iter().collect(),
        ..Selection::default()
    };
    crate::tier2::settle::command(
        parity_dir,
        repos,
        &sel,
        opts.jobs,
        &crate::tier2::settle::Options::default(),
    )?;
    let results = opts.out.join("recorded.json");
    crate::tier2::run::command(
        parity_dir,
        &results,
        repos,
        &sel,
        opts.jobs,
        &crate::tier2::run::Options {
            engine: opts.engine.clone(),
            update_scoreboard: true,
            keep_output: None,
        },
    )?;
    Ok(())
}

fn print_report(r: &Report, path: &Path) {
    println!(
        "fuzz: seed {}: {} steps in {:.0}s ({:.1}/s): {} agree, {} differ, {} errors",
        r.seed,
        r.steps,
        r.seconds,
        r.steps as f64 / r.seconds.max(0.001),
        r.agreed,
        r.differed,
        r.errors
    );
    let mut groups: Vec<(&String, &Group)> = r.groups.iter().collect();
    groups.sort_by(|a, b| b.1.steps.cmp(&a.1.steps).then(a.0.cmp(b.0)));
    for (sig, g) in groups {
        println!(
            "\n{:>5} steps{}  {sig}\n       first: {}\n       repos: {}",
            g.steps,
            if g.known { " (known)" } else { "" },
            g.first,
            g.repos.iter().cloned().collect::<Vec<_>>().join(", ")
        );
    }
    for f in &r.findings {
        println!(
            "\n== finding {} step {}{}{}\n   signature: {}\n   ops: {}\n   replay: {}\n   minimised in {} trials; exit {} (reference) vs {}",
            f.repo,
            f.step,
            if f.known { " (known)" } else { "" },
            f.recorded
                .as_deref()
                .map(|id| format!(", recorded as {id}"))
                .unwrap_or_default(),
            f.signature,
            f.ops.join(", "),
            f.replay,
            f.trials,
            f.reference_exit,
            f.engine_exit
        );
        println!("-- input\n{}-- reference -> engine\n{}", f.input, f.diff);
        for (who, text) in [
            ("reference", &f.reference_stderr),
            ("engine", &f.engine_stderr),
        ] {
            if !text.is_empty() {
                println!("-- {who} stderr\n{text}");
            }
        }
    }
    for e in &r.error_samples {
        eprintln!("error: {e}");
    }
    println!("findings in {}", path.display());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_drop_paths_and_duplicates() {
        let m = |shape, kind: Option<&str>, attr: Option<&str>, path: &str| Mismatch {
            shape,
            path: Some(path.into()),
            kind: kind.map(str::to_string),
            attr: attr.map(str::to_string),
        };
        let a = [
            m(
                Shape::AttrDiffers,
                Some("go_library"),
                Some("deps"),
                "a/BUILD.bazel",
            ),
            m(
                Shape::AttrDiffers,
                Some("go_library"),
                Some("deps"),
                "b/BUILD.bazel",
            ),
            m(Shape::RuleMissing, Some("go_test"), None, "a/BUILD.bazel"),
        ];
        assert_eq!(
            signature("gazelle-v2", &a),
            "gazelle-v2: attr-differs go_library deps; rule-missing go_test"
        );
        assert!(same(&a[0], &a[1]) && !same(&a[0], &a[2]));
        assert_eq!(tail("a\nb\nc", 2), "b\nc");
    }
}
