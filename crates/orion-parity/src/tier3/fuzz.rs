//! `orion-parity fuzz`: a seeded differential fuzzing session.
//!
//! Each step picks a repository of the selection, generates its ops
//! ([`super::mutations`]), and runs the pinned reference and the engine under test
//! on two copies of the mutated tree, with the repository's own invocation and
//! inputs, as tier 2 settles and runs a case ([`crate::tier2::case`]), and the
//! arguments a partial run's op appends to the invocation. The BUILD
//! files of the two trees and the exit codes must be equal; a difference is a
//! finding, described by tier 2's mismatches.
//!
//! A timed session stops starting steps at `--time`, and its minimisations
//! stop shrinking [`MINIMISE_GRACE`] later, each keeping what it has.
//!
//! Steps are grouped by [`signature`], which names the failure codes of an
//! engine that exited non-zero (`orion_core::failure`), so two causes of one
//! failed run stay apart. Steps of a signature are confirmed by a second
//! run, which must show the difference again with the reference's output
//! unchanged, and minimised ([`super::minimize`]), held to the primary
//! mismatch, the first of the step's sorted mismatches, and to the engine's
//! failure codes when it exited non-zero, until `--per-signature` of them
//! are minimised; the rest are counted. A step whose
//! confirmation or minimisation fails leaves its place to a later step of the
//! signature. A reference whose output varies between runs is reported, not
//! minimised; an engine whose output varies is reported too, and fails the
//! session. A minimised finding's key is the signature of its minimised input
//! and the labels of the ops that input kept ([`finding_key`]); a key some
//! recorded tier-3 case has is known. A minimisation cut short by its trial
//! budget or by the grace period may keep more than the cause: its finding is
//! marked, is known when it holds a recorded case's key with the same
//! failure codes ([`covers`]), and is never recorded.
//!
//! The session writes `findings.json` to its output directory and prints the
//! signatures, each with its count and the command that replays its first
//! step, and each minimised finding with its input patch and the difference.
//! With `--record`, each minimised finding with a new key becomes a tier-3
//! case ([`record`]); one that cannot be recorded is reported and the others
//! still are.
//!
//! Exit codes: 0 when no step found a new signature, 1 when one did or an
//! engine's output varied, 2 when the session could not run, more than half
//! of its steps included.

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
    /// The engine's failure codes, sorted.
    got_codes: Vec<String>,
    reference_stderr: String,
    engine_stderr: String,
}

impl Outcome {
    /// The signature of this difference on a repository with `reference`.
    fn signature(&self, reference: &str) -> String {
        signature(reference, &self.mismatches, self.got_exit, &self.got_codes)
    }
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
    /// Whether minimisation stopped before it could shrink the input further.
    #[serde(default)]
    pub cut_short: bool,
    /// The minimised input, as a patch against the checkout.
    pub input: String,
    /// The arguments the minimised input appends to the invocation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_arguments: Vec<String>,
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
    /// Why `--record` could not record it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record_error: Option<String>,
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
    /// Findings minimised from these steps.
    #[serde(skip, default)]
    minimised: usize,
    /// Steps being confirmed or minimised.
    #[serde(skip, default)]
    pending: usize,
}

impl Group {
    /// Takes a place for a step to confirm and minimise, when fewer than
    /// `per_signature` steps are minimised or on their way.
    fn claim(&mut self, per_signature: usize) -> bool {
        let free = self.minimised + self.pending < per_signature;
        if free {
            self.pending += 1;
        }
        free
    }

    /// Gives back a place [`Group::claim`] took, filled when its step was
    /// `minimised`, free for a later step otherwise.
    fn release(&mut self, minimised: bool) {
        self.pending -= 1;
        if minimised {
            self.minimised += 1;
        }
    }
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
    /// Steps whose difference the engine under test did not show again, or
    /// showed no more on the minimised input, with the reference's output
    /// unchanged: the engine's output varies.
    engine_varies: Vec<String>,
    /// Steps whose reference output varied between two runs.
    reference_varies: Vec<String>,
    error_samples: Vec<String>,
}

/// The signature of a difference: the reference, then each distinct
/// mismatch's shape, kind and attribute and, when the engine exited
/// non-zero, `failure` with its failure `codes` ([`failure_part`]), sorted,
/// without paths. The reference's exit code is the `exit-code` mismatch's;
/// without one, it is the engine's.
pub fn signature(
    reference: &str,
    mismatches: &[Mismatch],
    engine_exit: i32,
    codes: &[String],
) -> String {
    let mut parts: BTreeSet<String> = mismatches.iter().map(part).collect();
    if engine_exit != 0 {
        parts.insert(failure_part(codes));
    }
    format!(
        "{reference}: {}",
        parts.into_iter().collect::<Vec<_>>().join("; ")
    )
}

/// The word that starts a signature's part naming the engine's failure
/// codes.
const FAILURE: &str = "failure";

/// The part of a signature that names an engine's failure `codes`, sorted
/// and unique.
fn failure_part(codes: &[String]) -> String {
    let codes: BTreeSet<&String> = codes.iter().collect();
    let mut s = FAILURE.to_string();
    for c in codes {
        s.push(' ');
        s.push_str(c);
    }
    s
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

/// A finding key's parts: its reference, its failure part, its other
/// mismatch parts and its ops.
type KeyParts<'a> = (
    &'a str,
    Option<&'a str>,
    BTreeSet<&'a str>,
    BTreeSet<&'a str>,
);

/// Finding key `key` split into its [`KeyParts`].
fn split_key(key: &str) -> Option<KeyParts<'_>> {
    let (sig, ops) = key.split_once(" <- ")?;
    let (reference, parts) = sig.split_once(": ")?;
    let (failure, parts): (Vec<&str>, Vec<&str>) = parts
        .split("; ")
        .filter(|p| !p.is_empty())
        .partition(|p| *p == FAILURE || p.starts_with(&format!("{FAILURE} ")));
    Some((
        reference,
        failure.first().copied(),
        parts.into_iter().collect(),
        ops.split(", ").filter(|o| !o.is_empty()).collect(),
    ))
}

/// Whether the finding key `key` holds `known`, another key: the same
/// reference, the same failure codes, or neither naming any, and every
/// other mismatch and op of `known` among its own. A minimisation cut short
/// keeps extra ops and mismatches around a recorded case's; a failure code
/// `known` lacks is another cause, whatever the ops.
pub fn covers(key: &str, known: &str) -> bool {
    match (split_key(key), split_key(known)) {
        (Some((r, failure, parts, ops)), Some((kr, kfailure, kparts, kops))) => {
            r == kr && failure == kfailure && kparts.is_subset(&parts) && kops.is_subset(&ops)
        }
        _ => false,
    }
}

/// Checks that the failure codes the key `key` names are those of an engine
/// that exited `exit` with `codes`, as a recorded case whose expected output
/// is the engine's (`reference_skew`) must: a key whose codes went stale
/// would count the same finding as new.
pub fn check_key_failure(key: &str, exit: i32, codes: &[String]) -> Result<()> {
    let Some((_, recorded, ..)) = split_key(key) else {
        bail!("its signature {key:?} is not a finding key");
    };
    let engine = (exit != 0).then(|| failure_part(codes));
    if recorded != engine.as_deref() {
        bail!(
            "its signature names {} but the engine's run names {}; re-key it",
            recorded.map_or_else(|| "no failure".to_string(), |r| format!("{r:?}")),
            engine.map_or_else(|| "no failure".to_string(), |e| format!("{e:?}")),
        );
    }
    Ok(())
}

/// The finding keys of the recorded tier-3 cases.
fn recorded_keys(manifest: &Manifest) -> BTreeSet<String> {
    manifest
        .repos
        .iter()
        .flat_map(|r| &r.cases)
        .filter_map(|c| c.signature.clone())
        .collect()
}

/// Whether a finding with key `key` is known: a recorded case has its key,
/// or, when its minimisation was `cut_short`, its key [`covers`] one.
fn is_known(known: &BTreeSet<String>, key: &str, cut_short: bool) -> bool {
    known.contains(key) || (cut_short && known.iter().any(|k| covers(key, k)))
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
    let known = recorded_keys(&manifest);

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
    Ok(ExitCode::from(exit_code(&report)))
}

/// The session's exit code (see the module docs), saying why when it is not
/// 0.
fn exit_code(r: &Report) -> u8 {
    if r.errors * 2 > r.steps {
        eprintln!(
            "fuzz: {} of {} steps could not run; the session tested too little",
            r.errors, r.steps
        );
        return 2;
    }
    let mut code = 0;
    let new = r.findings.iter().filter(|f| !f.known).count();
    if new > 0 {
        eprintln!("fuzz: {new} findings no recorded tier-3 case has");
        code = 1;
    }
    if !r.engine_varies.is_empty() {
        eprintln!(
            "fuzz: the engine's output varied on {} steps",
            r.engine_varies.len()
        );
        code = 1;
    }
    code
}

/// Why a step's difference was not minimised.
enum Unconfirmed {
    /// The reference's output varied between two runs.
    Reference(String),
    /// The engine under test's output varied, the reference's did not.
    Engine(String),
    /// A run failed.
    Error(String),
}

/// The default of `--ops`.
pub const DEFAULT_OPS: usize = 4;

/// The command that replays step `step` of a session with `opts` on `repo`,
/// with each option that shapes the step and is not its default.
fn replay_command(opts: &Options, repo: &str, step: u64) -> String {
    let mut c = format!(
        "orion-parity fuzz --seed {} --repo {repo} --step {step}",
        opts.seed
    );
    if opts.max_ops != DEFAULT_OPS {
        c.push_str(&format!(" --ops {}", opts.max_ops));
    }
    if opts.engine != engine::DEFAULT {
        c.push_str(&format!(" --engine {}", opts.engine));
    }
    c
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
        let applied = mutations::apply(&t.src, &all);
        let (changes, args) = (applied.changes, applied.args);
        let replay = replay_command(self.opts, &t.repo.id, step);
        if self.opts.step.is_some() {
            println!("{replay}:");
            for op in &ops {
                if op.args.is_empty() {
                    println!("  {}", op.label);
                } else {
                    println!("  {} {}", op.label, op.args.join(" "));
                }
            }
        }
        let outcome = match self.evaluate(t, &changes, &args) {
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
        let raw = outcome.signature(&t.rc.reference);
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
            g.claim(self.opts.per_signature)
        };
        if !claimed && self.opts.step.is_none() {
            return;
        }
        let result = self.minimise_step(t, step, &replay, &raw, &ops, (&changes, &args), &outcome);
        let mut r = self.report.lock().expect("report");
        if claimed {
            let g = r.groups.get_mut(&raw).expect("grouped");
            g.release(result.is_ok());
        }
        match result {
            Ok(finding) => r.findings.push(finding),
            Err(Unconfirmed::Reference(why)) => r.reference_varies.push(format!("{replay}: {why}")),
            Err(Unconfirmed::Engine(why)) => r.engine_varies.push(format!("{replay}: {why}")),
            Err(Unconfirmed::Error(why)) => {
                if r.error_samples.len() < 20 {
                    r.error_samples.push(format!("{replay}: {why}"));
                }
            }
        }
    }

    /// Confirms the difference `outcome` that step `step` showed on its
    /// `input`, the tree's changes and the arguments appended to the
    /// invocation, and minimises it, held to its primary mismatch and, when
    /// the engine exited non-zero, its failure codes: the finding, or why
    /// there is none.
    #[allow(clippy::too_many_arguments)]
    fn minimise_step(
        &self,
        t: &Target,
        step: u64,
        replay: &str,
        raw: &str,
        ops: &[Op],
        (changes, args): (&Changes, &[String]),
        outcome: &Outcome,
    ) -> std::result::Result<Finding, Unconfirmed> {
        let primary = outcome.mismatches[0].clone();
        let codes = (outcome.got_exit != 0).then(|| outcome.got_codes.clone());
        let shows = |o: &Outcome| {
            o.mismatches.iter().any(|m| same(m, &primary))
                && codes
                    .as_ref()
                    .is_none_or(|c| o.got_exit != 0 && &o.got_codes == c)
        };
        match self.evaluate(t, changes, args) {
            Ok(again) if again.want != outcome.want || again.want_exit != outcome.want_exit => {
                return Err(Unconfirmed::Reference(
                    "the reference's output differs between two runs".into(),
                ));
            }
            Ok(again) if shows(&again) => {}
            Ok(_) => {
                return Err(Unconfirmed::Engine(
                    "the difference did not show again".into(),
                ));
            }
            Err(e) => return Err(Unconfirmed::Error(format!("{e:#}"))),
        }
        let timed_out = std::cell::Cell::new(false);
        let reference_seen = std::cell::RefCell::new((outcome.want.clone(), outcome.want_exit));
        let m = minimize::minimise(&t.src, ops, self.opts.trials, &mut |c, a| {
            if self.minimise_until.is_some_and(|u| Instant::now() >= u) {
                timed_out.set(true);
                return false;
            }
            match self.evaluate(t, c, a) {
                Ok(o) if shows(&o) => {
                    *reference_seen.borrow_mut() = (o.want, o.want_exit);
                    true
                }
                _ => false,
            }
        });
        let last = match self.evaluate(t, &m.changes, &m.args) {
            Ok(last) if !last.mismatches.is_empty() => last,
            Ok(last) => {
                let seen = reference_seen.borrow();
                return Err(if (&last.want, last.want_exit) != (&seen.0, seen.1) {
                    Unconfirmed::Reference(
                        "the reference's output on the minimised input differs between two runs"
                            .into(),
                    )
                } else {
                    Unconfirmed::Engine("the minimised input shows no difference".into())
                });
            }
            Err(e) => return Err(Unconfirmed::Error(format!("{e:#}"))),
        };
        let cut_short = m.cut_short || timed_out.get();
        let (from, to) = input_files(&t.src, &m.changes);
        let key = finding_key(&last.signature(&t.rc.reference), &m.ops);
        let known = is_known(self.known, &key, cut_short);
        let finding = Finding {
            repo: t.repo.id.clone(),
            step,
            replay: replay.to_string(),
            raw_signature: raw.to_string(),
            signature: key,
            known,
            ops: m.ops,
            trials: m.trials,
            cut_short,
            input: String::from_utf8_lossy(&patch::diff(&from, &to)).into_owned(),
            extra_arguments: m.args,
            diff: String::from_utf8_lossy(&patch::diff(&last.want, &last.got)).into_owned(),
            reference_exit: last.want_exit,
            engine_exit: last.got_exit,
            reference_stderr: tail(&last.reference_stderr, 8),
            engine_stderr: tail(&last.engine_stderr, 8),
            recorded: None,
            record_error: None,
            changes: m.changes,
        };
        if let Some(keep) = &self.opts.keep {
            let dest = keep.join(format!("{}-s{}-{step}", t.repo.id, self.opts.seed));
            if let Err(e) = self.keep(t, &finding, &dest) {
                eprintln!("keeping {}: {e:#}", dest.display());
            }
        }
        Ok(finding)
    }

    /// Leaves a finding's minimised input under `dest`: `input/` as mutated,
    /// `reference/` and `engine/` as each engine left it, each with the
    /// engine's `stdout.txt`, `stderr.txt` and `exit_code.txt` beside it, and
    /// `input.patch`, `diff.patch` and, when the input appends any to the
    /// invocation, `arguments.txt`.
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
                let out = case::run_engine(engine, &t.rc, &f.extra_arguments, &root);
                fs::write(base.join("stdout.txt"), &out.stdout)?;
                fs::write(base.join("stderr.txt"), &out.stderr)?;
                fs::write(base.join("exit_code.txt"), format!("{}\n", out.exit_code))?;
            }
        }
        fs::write(dest.join("input.patch"), &f.input)?;
        fs::write(dest.join("diff.patch"), &f.diff)?;
        if !f.extra_arguments.is_empty() {
            fs::write(
                dest.join("arguments.txt"),
                f.extra_arguments.join("\n") + "\n",
            )?;
        }
        Ok(())
    }

    /// Runs both engines on the checkout with `changes`, with `args`
    /// appended to the invocation.
    fn evaluate(&self, t: &Target, changes: &Changes, args: &[String]) -> Result<Outcome> {
        let a = case::materialize(&t.tree, changes)?;
        let want_out = case::run_engine(self.reference, &t.rc, args, &a.root);
        if want_out.exit_code < 0 {
            bail!("the reference failed: {}", tail(&want_out.stderr, 3));
        }
        let want = crate::tier2::tree::build_files(&a.root)?;
        let b = case::materialize(&t.tree, changes)?;
        let got_out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            case::run_engine(self.engine, &t.rc, args, &b.root)
        }));
        let got = crate::tier2::tree::build_files(&b.root)?;
        let (mismatches, got_exit, got_codes, engine_stderr) = match got_out {
            Ok(out) => (
                case::compare(&want, &got, want_out.exit_code, out.exit_code),
                out.exit_code,
                out.failure_codes,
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
                Vec::new(),
                "panicked".to_string(),
            ),
        };
        Ok(Outcome {
            mismatches,
            want,
            got,
            want_exit: want_out.exit_code,
            got_exit,
            got_codes,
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
/// finding Orion no longer shows can still become a case. Whether each is
/// known is decided again against the cases recorded now, as the session
/// decides it. A finding that cannot be recorded is reported and the others
/// still are; the command then exits 1.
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
    let known = recorded_keys(&Manifest::load(&tier2_dir(parity_dir).join("cases.json"))?);
    let mut findings = Vec::new();
    for mut f in report.findings {
        if !targets.iter().any(|t| t.repo.id == f.repo) || opts.step.is_some_and(|s| s != f.step) {
            continue;
        }
        f.known = is_known(&known, &f.signature, f.cut_short);
        f.recorded = None;
        f.record_error = None;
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
    let mut code = ExitCode::SUCCESS;
    for f in &findings {
        let at = format!("{}-s{}-{}", f.repo, report.seed, f.step);
        match (&f.recorded, &f.record_error) {
            (Some(id), _) => println!("{at}: recorded as {id}"),
            (None, Some(why)) => {
                println!("{at}: not recorded: {why}");
                code = ExitCode::FAILURE;
            }
            (None, None) if f.cut_short => {
                println!("{at}: not recorded: its key holds a recorded case's key")
            }
            (None, None) => println!("{at}: not recorded: a recorded case has its key"),
        }
    }
    Ok(code)
}

/// Records each minimised finding whose key no recorded case has (one per
/// key) as a tier-3 case: its input patch under `orion/parity/tier3/`, once
/// it is checked to reproduce the minimised input, a `fuzz` recipe in
/// `tier2/cases.json`, then the repositories' unsettled cases settled
/// (`tier2 settle`) and run with the engine under test into the scoreboard
/// (`tier2 run --update-scoreboard`). A finding whose minimisation was cut
/// short, or whose patch does not reproduce its input ([`reproduce`]), gets
/// a `record_error` and is skipped.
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
    let mut seen = recorded_keys(&manifest);
    let mut touched = BTreeSet::new();
    for f in findings.iter_mut() {
        if f.known
            || seen.contains(&f.signature)
            || (f.input.is_empty() && f.extra_arguments.is_empty())
        {
            continue;
        }
        if f.cut_short {
            f.record_error = Some("its minimisation was cut short".into());
            continue;
        }
        let t = targets
            .iter()
            .find(|t| t.repo.id == f.repo)
            .expect("a target");
        let name = format!("s{}-{}", opts.seed, f.step);
        let id = format!("{}/{}/{name}", f.repo, Mutation::Fuzz.as_str());
        let rel = fuzz_input_path(&f.repo, &name);
        let changes = match reproduce(&t.src, &t.tree, f) {
            Ok(changes) => changes,
            Err(why) => {
                f.record_error = Some(why);
                continue;
            }
        };
        let path = parity_dir.join(&rel);
        fs::create_dir_all(path.parent().expect("has a parent"))?;
        fs::write(&path, &f.input).with_context(|| format!("writing {}", path.display()))?;
        seen.insert(f.signature.clone());
        let mut rc = manifest.repo(&f.repo).expect("loaded").clone();
        rc.cases.retain(|c| c.id != id);
        rc.cases.push(CaseRecipe {
            id: id.clone(),
            mutation: Mutation::Fuzz,
            path: Some(name),
            input: case::digest(&changes),
            extra_arguments: f.extra_arguments.clone(),
            expected: None,
            exit_code: 0,
            signature: Some(f.signature.clone()),
            origin: Some(f.replay.clone()),
            accepted: None,
            reference_skew: None,
            note: None,
            stderr_diagnostics: None,
            stderr_unread: Vec::new(),
            stderr_skew: None,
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
    let settled = crate::tier2::settle::command(
        parity_dir,
        repos,
        &sel,
        opts.jobs,
        &crate::tier2::settle::Options::default(),
    )?;
    step_succeeded("tier2 settle", settled, &sel.repos)?;
    let results = opts.out.join("recorded.json");
    let ran = crate::tier2::run::command(
        parity_dir,
        &results,
        repos,
        &sel,
        opts.jobs,
        &crate::tier2::run::Options {
            engine: opts.engine.clone(),
            update_scoreboard: true,
            keep_output: None,
            stderr: Default::default(),
        },
    )?;
    step_succeeded("tier2 run --update-scoreboard", ran, &sel.repos)
}

/// Fails the recording when `step`, run on the recorded findings'
/// repositories `repos`, exited with `code` other than success: their recipes
/// are in `tier2/cases.json` and their patches under `orion/parity/tier3/`,
/// but the cases are not settled or not in the scoreboard.
fn step_succeeded(step: &str, code: ExitCode, repos: &[String]) -> Result<()> {
    if code != ExitCode::SUCCESS {
        bail!(
            "recording the findings: `{step}` failed on {}, so the recorded cases are not all settled and scored; fix what it reported above, then run `orion-parity tier2 settle` and `orion-parity tier2 run --update-scoreboard` on them",
            repos.join(", ")
        );
    }
    Ok(())
}

/// The changes finding `f`'s input patch makes to the checkout, or why it
/// does not reproduce the minimised input: the patch must apply, write the
/// same patch again from what it applied, and, for a finding of this session
/// (whose minimised input is known), apply exactly that input.
fn reproduce(src: &Source, tree: &RepoTree, f: &Finding) -> std::result::Result<Changes, String> {
    let changes = tree
        .apply_input(f.input.as_bytes())
        .map_err(|e| format!("its input patch does not apply: {e:#}"))?;
    let (from, to) = input_files(src, &changes);
    if String::from_utf8_lossy(&patch::diff(&from, &to)) != f.input
        || (!f.changes.is_empty() && changes != f.changes)
    {
        return Err("its input patch does not reproduce the minimised input".into());
    }
    Ok(changes)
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
            "\n== finding {} step {}{}{}{}\n   signature: {}\n   ops: {}\n   replay: {}\n   minimised in {} trials; exit {} (reference) vs {}",
            f.repo,
            f.step,
            if f.known { " (known)" } else { "" },
            if f.cut_short { " (cut short)" } else { "" },
            match (&f.recorded, &f.record_error) {
                (Some(id), _) => format!(", recorded as {id}"),
                (None, Some(why)) => format!(", not recorded: {why}"),
                (None, None) => String::new(),
            },
            f.signature,
            f.ops.join(", "),
            f.replay,
            f.trials,
            f.reference_exit,
            f.engine_exit
        );
        if !f.extra_arguments.is_empty() {
            println!("-- arguments appended\n{}", f.extra_arguments.join(" "));
        }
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
    for e in &r.engine_varies {
        eprintln!("the engine's output varies: {e}");
    }
    for e in &r.reference_varies {
        eprintln!("the reference's output varies: {e}");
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
    fn a_failed_settle_or_run_fails_the_recording() {
        let repos = ["a".to_owned(), "b".to_owned()];
        assert!(step_succeeded("tier2 settle", ExitCode::SUCCESS, &repos).is_ok());
        let e = step_succeeded("tier2 settle", ExitCode::from(2), &repos).unwrap_err();
        assert!(
            e.to_string()
                .starts_with("recording the findings: `tier2 settle` failed on a, b, "),
            "{e}"
        );
    }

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
            signature("gazelle-v2", &a, 0, &[]),
            "gazelle-v2: attr-differs go_library deps; rule-missing go_test"
        );
        assert_eq!(
            signature("gazelle-v2", &a, 0, &["go/x".into()]),
            "gazelle-v2: attr-differs go_library deps; rule-missing go_test",
            "an engine that exited 0 names no failure"
        );
        assert!(same(&a[0], &a[1]) && !same(&a[0], &a[2]));
        assert_eq!(tail("a\nb\nc", 2), "b\nc");
    }

    #[test]
    fn a_place_a_step_could_not_fill_goes_to_a_later_step() {
        let mut g = Group::default();
        assert!(g.claim(1));
        assert!(!g.claim(1), "one step at a time");
        g.release(false);
        assert!(g.claim(1), "the unconfirmed step's place is free again");
        g.release(true);
        assert!(!g.claim(1));
        assert_eq!(g.minimised, 1);
    }

    #[test]
    fn a_key_covers_the_keys_whose_mismatches_and_ops_it_holds() {
        let known = "gazelle-v2: attr-differs go_library deps <- add-file:go:plain";
        let more = "gazelle-v2: attr-differs go_library deps; rule-missing go_test <- add-file:go:plain, edit-imports:add:go";
        assert!(covers(more, known));
        assert!(covers(known, known));
        assert!(!covers(known, more));
        assert!(!covers(
            "aspect-gazelle: attr-differs go_library deps <- add-file:go:plain",
            known
        ));
        assert!(!covers(
            "gazelle-v2: attr-differs go_library deps <- edit-imports:add:go",
            known
        ));
    }

    fn exit_mismatch() -> Mismatch {
        Mismatch {
            shape: Shape::ExitCode,
            path: None,
            kind: Some("0->1".into()),
            attr: None,
        }
    }

    #[test]
    fn a_failed_engine_names_its_failure_codes_sorted_and_unique() {
        let codes = [
            "js/unknown-dependency".to_string(),
            "js/ambiguous-import".to_string(),
            "js/unknown-dependency".to_string(),
        ];
        assert_eq!(
            signature("aspect-gazelle", &[exit_mismatch()], 1, &codes),
            "aspect-gazelle: exit-code 0->1; failure js/ambiguous-import js/unknown-dependency"
        );
        assert_eq!(
            signature("aspect-gazelle", &[], 1, &[]),
            "aspect-gazelle: failure",
            "an engine that failed without a code still says so"
        );
    }

    #[test]
    fn two_causes_behind_one_op_get_different_keys() {
        let ops = ["js-pin-srcs:imported".to_string()];
        let key = |code: &str| {
            finding_key(
                &signature("aspect-gazelle", &[exit_mismatch()], 1, &[code.into()]),
                &ops,
            )
        };
        let unknown = key("js/unknown-dependency");
        let lacking = key("js/provider-lacks-file");
        assert_eq!(
            unknown,
            "aspect-gazelle: exit-code 0->1; failure js/unknown-dependency <- js-pin-srcs:imported"
        );
        assert_ne!(unknown, lacking);
        assert!(!covers(&unknown, &lacking) && !covers(&lacking, &unknown));
    }

    #[test]
    fn a_new_failure_code_behind_a_known_op_is_new() {
        let ops = ["add-file:js:*.ts".to_string()];
        let key = |codes: &[&str]| {
            let codes: Vec<String> = codes.iter().map(|c| c.to_string()).collect();
            finding_key(
                &signature("aspect-gazelle", &[exit_mismatch()], 1, &codes),
                &ops,
            )
        };
        let known = BTreeSet::from([key(&["js/unknown-dependency"])]);
        assert!(is_known(&known, &key(&["js/unknown-dependency"]), false));
        assert!(is_known(&known, &key(&["js/unknown-dependency"]), true));
        for codes in [
            &["js/ambiguous-import"][..],
            &["js/ambiguous-import", "js/unknown-dependency"],
        ] {
            assert!(!is_known(&known, &key(codes), false), "{codes:?}");
            assert!(
                !is_known(&known, &key(codes), true),
                "a cut-short key needs the same codes: {codes:?}"
            );
        }
        let wider = format!("{}, edit-attr", key(&["js/unknown-dependency"]));
        assert!(
            is_known(&known, &wider, true),
            "extra ops around the same codes"
        );
        let without = "aspect-gazelle: exit-code 0->1 <- add-file:js:*.ts";
        assert!(!covers(without, known.first().unwrap()));
        assert!(!covers(known.first().unwrap(), without));
    }

    #[test]
    fn a_recorded_key_must_name_the_engines_failure_codes() {
        let key =
            "aspect-gazelle: exit-code 0->1; failure js/unknown-dependency <- add-file:js:*.ts";
        let codes = |c: &str| vec![c.to_string()];
        assert!(check_key_failure(key, 1, &codes("js/unknown-dependency")).is_ok());
        let stale = check_key_failure(key, 1, &codes("js/ambiguous-import")).unwrap_err();
        assert_eq!(
            stale.to_string(),
            "its signature names \"failure js/unknown-dependency\" but the engine's run names \"failure js/ambiguous-import\"; re-key it"
        );
        assert!(check_key_failure(key, 0, &[]).is_err());
        assert!(
            check_key_failure("aspect-gazelle: attr-differs ts_project deps <- x", 0, &[]).is_ok()
        );
        assert!(
            check_key_failure(
                "aspect-gazelle: attr-differs ts_project deps <- x",
                1,
                &codes("js/x")
            )
            .is_err()
        );
    }

    #[test]
    fn a_cut_short_finding_is_known_when_its_key_covers_a_recorded_one() {
        let recorded = "gazelle-v2: attr-differs go_library deps <- edit-attr";
        let known = BTreeSet::from([recorded.to_string()]);
        let wider = "gazelle-v2: attr-differs go_library deps <- add-directive, edit-attr";
        assert!(is_known(&known, recorded, false));
        assert!(is_known(&known, wider, true));
        assert!(!is_known(&known, wider, false));
    }

    fn finding(input: String, changes: Changes) -> Finding {
        Finding {
            repo: "r".into(),
            step: 0,
            replay: String::new(),
            raw_signature: String::new(),
            signature: String::new(),
            known: false,
            ops: vec![],
            trials: 0,
            cut_short: false,
            input,
            extra_arguments: vec![],
            diff: String::new(),
            reference_exit: 0,
            engine_exit: 0,
            reference_stderr: String::new(),
            engine_stderr: String::new(),
            recorded: None,
            record_error: None,
            changes,
        }
    }

    #[test]
    fn an_input_patch_reproduces_its_input_or_says_why_not() {
        let tmp = tempfile::tempdir().unwrap();
        let pristine = tmp.path().to_path_buf();
        fs::write(pristine.join("a.go"), "package a\n").unwrap();
        let tree = RepoTree::load(
            pristine.clone(),
            "https://github.com/o/r.git",
            BTreeMap::new(),
            BTreeSet::new(),
            false,
        )
        .unwrap();
        let src = Source::load(pristine, &["go".into()], "gazelle-v2", &tree.scan).unwrap();
        let changes = Changes::from([
            (
                "a.go".to_string(),
                Some("package a\n\nimport \"b\"\n".to_string()),
            ),
            ("n/n.go".to_string(), Some("package n\n".to_string())),
        ]);
        let (from, to) = input_files(&src, &changes);
        let input = String::from_utf8(patch::diff(&from, &to)).unwrap();

        assert_eq!(
            reproduce(&src, &tree, &finding(input.clone(), changes.clone())),
            Ok(changes.clone())
        );
        assert_eq!(
            reproduce(&src, &tree, &finding(input.clone(), Changes::new())),
            Ok(changes.clone()),
            "a finding read back from findings.json, its minimised input unknown"
        );
        let mut other = changes.clone();
        other.insert("n/n.go".into(), Some("package m\n".into()));
        assert_eq!(
            reproduce(&src, &tree, &finding(input.clone(), other)),
            Err("its input patch does not reproduce the minimised input".into())
        );
        let stale = input.replace("package a", "package z");
        assert!(
            reproduce(&src, &tree, &finding(stale, Changes::new()))
                .unwrap_err()
                .starts_with("its input patch does not apply")
        );
    }

    fn options() -> Options {
        Options {
            seed: 7,
            budget: None,
            time: None,
            step: None,
            max_ops: DEFAULT_OPS,
            engine: engine::DEFAULT.into(),
            jobs: 1,
            per_signature: 1,
            trials: 1,
            out: PathBuf::new(),
            record: false,
            keep: None,
            record_from: None,
        }
    }

    #[test]
    fn the_replay_command_names_the_options_that_shape_the_step() {
        assert_eq!(
            replay_command(&options(), "r", 3),
            "orion-parity fuzz --seed 7 --repo r --step 3"
        );
        let opts = Options {
            max_ops: 9,
            engine: "orion-parallel".into(),
            ..options()
        };
        assert_eq!(
            replay_command(&opts, "r", 3),
            "orion-parity fuzz --seed 7 --repo r --step 3 --ops 9 --engine orion-parallel"
        );
    }

    #[test]
    fn exit_codes() {
        let r = |steps, errors, unknown: bool, varies: bool| Report {
            steps,
            errors,
            findings: if unknown {
                vec![finding(String::new(), Changes::new())]
            } else {
                vec![]
            },
            engine_varies: if varies { vec!["x".into()] } else { vec![] },
            ..Report::default()
        };
        assert_eq!(exit_code(&r(10, 0, false, false)), 0);
        assert_eq!(exit_code(&r(10, 5, false, false)), 0);
        assert_eq!(exit_code(&r(10, 6, false, false)), 2);
        assert_eq!(exit_code(&r(10, 0, true, false)), 1);
        assert_eq!(exit_code(&r(10, 0, false, true)), 1);
    }
}
