//! `tier2 run` and `tier2 ratchet`: score an engine on the settled tier-2 cases.
//!
//! Each case runs in its own copy of the pinned checkout with its mutation
//! applied, and passes when the engine's exit code is the settled one and every
//! BUILD file in the tree equals the expected one byte for byte: the checked-in
//! file, or the baseline patch's. Results use the tier-1 result format
//! ([`crate::runner::Results`]), with the repository id as the suite, so the
//! top-level `groups` reads them. A held-out repository's cases are judged like
//! every other; as in tier 1, the agent loop counts them in a brief and names
//! none of them.
//!
//! With a keep directory, every case that ran also leaves its output under
//! `<keep>/<case id>/`, in the tier-1 layout ([`crate::runner`]): `expected/` and
//! `actual/` hold the BUILD files a mismatch names, and `stdout.txt`,
//! `stderr.txt` and `exit_code.txt` what the engine reported.
//!
//! The scoreboard is `tier2/scoreboard.json`, held by the same ratchet as tier 1.
//! A case that cannot run (an unsettled case, a stale recipe, a missing
//! checkout) is an `error` result.
//!
//! The repositories' tier-3 cases ([`crate::tier3`]) run here too, on their
//! recorded input patches, and the summary counts them apart from the tier-2
//! cases. One with an `accepted` difference is skipped, with the reason; one
//! with a `reference_skew` runs against its settled output, the engine
//! under test's, and is an error when the failure codes its signature names
//! are not the engine's ([`crate::tier3::fuzz::check_key_failure`]); and
//! `run` fails unless `docs/orion/plan.md` names each such case among the
//! known differences ([`Manifest::check_documented`]) and each
//! `reference_skew` names a tier-1 case of a known difference
//! ([`Manifest::check_reference_skews`]).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context as _, Result, bail};

use super::case::{self, RepoTree};
use super::fetch;
use super::kinds::KindsTable;
use super::manifest::{CaseRecipe, Manifest, RepoCases};
use super::mutate::Mutation;
use super::{Selection, tier2_dir};
use crate::engine::{self, Engine};
use crate::repos::Repos;
use crate::runner::{CaseResult, Results, Status};
use crate::scoreboard::{self, Scoreboard};

/// What `tier2 run` does besides scoring the selection.
#[derive(Debug, Clone, Default)]
pub struct Options {
    pub engine: String,
    /// Record the results in `tier2/scoreboard.json`.
    pub update_scoreboard: bool,
    /// Where to keep each case's output.
    pub keep_output: Option<PathBuf>,
    /// Whether stderr mismatches fail a case ([`crate::stderr`]).
    pub stderr: crate::stderr::Mode,
}

pub fn command(
    parity_dir: &Path,
    results_path: &Path,
    repos: &Repos,
    sel: &Selection,
    jobs: usize,
    opts: &Options,
) -> Result<ExitCode> {
    let (engine_name, update_scoreboard) = (opts.engine.as_str(), opts.update_scoreboard);
    let start = Instant::now();
    let dir = tier2_dir(parity_dir);
    let manifest = Manifest::load(&dir.join("cases.json"))?;
    manifest
        .check_documented(&crate::corpus::read_plan(parity_dir)?)
        .context("checking docs/orion/plan.md")?;
    manifest
        .check_reference_skews(&crate::corpus::Corpus::load(
            &parity_dir.join("corpus.json"),
        )?)
        .context("checking tier2/cases.json")?;
    let kinds = KindsTable::load(&dir.join("kinds.json"))?;
    let selected = sel.apply(&repos.repos)?;
    let engine = engine::by_name(engine_name, parity_dir)?;
    let check = crate::stderr::Check::load(parity_dir, opts.stderr)?;
    let cache = fetch::cache_root()?;

    struct Repo<'a> {
        rc: &'a RepoCases,
        tree: Result<RepoTree>,
    }
    let mut loaded = Vec::new();
    for repo in &selected {
        let Some(rc) = manifest.repo(&repo.id) else {
            bail!("{} has no cases; run `tier2 cases` first", repo.id);
        };
        let tree = (|| {
            if rc.commit != repo.commit {
                bail!(
                    "cases.json is for {}, repos.json pins {}",
                    rc.commit,
                    repo.commit
                );
            }
            let pristine = fetch::repo_dir(&cache, repo);
            fetch::verify(&pristine, &repo.commit).context("run `tier2 fetch` first")?;
            RepoTree::load(
                pristine,
                &repo.url,
                kinds.generated(&rc.reference, &rc.languages)?,
                rc.hand_written.iter().cloned().collect(),
                rc.repo_config,
            )
        })();
        loaded.push(Repo { rc, tree });
    }
    let work: Vec<(usize, usize)> = loaded
        .iter()
        .enumerate()
        .flat_map(|(r, repo)| (0..repo.rc.cases.len()).map(move |c| (r, c)))
        .collect();
    let mut cases = super::parallel(&work, jobs, |&(r, c)| {
        let repo = &loaded[r];
        run_case(
            engine.as_ref(),
            parity_dir,
            repo.rc,
            repo.tree.as_ref(),
            &repo.rc.cases[c],
            opts.keep_output.as_deref(),
            &check,
        )
    });
    cases.sort_by(|a, b| a.id.cmp(&b.id));
    let results = Results {
        engine: engine.name().to_string(),
        filtered: sel.filtered(),
        cases,
    };
    results.save(results_path)?;

    let mut per_repo: BTreeMap<&str, [usize; 4]> = BTreeMap::new();
    let columns = [Status::Pass, Status::Fail, Status::Error, Status::Skip];
    for c in &results.cases {
        per_repo.entry(c.suite.as_str()).or_default()
            [columns.iter().position(|s| *s == c.status).expect("listed")] += 1;
    }
    println!(
        "{:<40} {:>6} {:>6} {:>6} {:>6} {:>6}",
        "repository", "cases", "pass", "fail", "error", "skip"
    );
    let mut total = [0usize; 4];
    for (id, n) in &per_repo {
        println!(
            "{:<40} {:>6} {:>6} {:>6} {:>6} {:>6}",
            id,
            n.iter().sum::<usize>(),
            n[0],
            n[1],
            n[2],
            n[3]
        );
        for i in 0..4 {
            total[i] += n[i];
        }
    }
    let all: usize = total.iter().sum();
    println!(
        "{:.1}% of {all} cases passing with engine {:?} in {:.1}s; results in {}",
        100.0 * total[0] as f64 / all.max(1) as f64,
        results.engine,
        start.elapsed().as_secs_f64(),
        results_path.display()
    );
    let fuzz: BTreeSet<&str> = loaded
        .iter()
        .flat_map(|r| r.rc.cases.iter())
        .filter(|c| c.mutation == Mutation::Fuzz)
        .map(|c| c.id.as_str())
        .collect();
    let tier = |fuzz_only: bool| {
        let mut n = [0usize; 4];
        for c in &results.cases {
            if fuzz.contains(c.id.as_str()) == fuzz_only {
                n[columns.iter().position(|s| *s == c.status).expect("listed")] += 1;
            }
        }
        n
    };
    for (name, n) in [("tier 2", tier(false)), ("tier 3", tier(true))] {
        println!(
            "{name}: {} of {} passing, {} failing, {} skipped",
            n[0],
            n.iter().sum::<usize>(),
            n[1],
            n[3]
        );
    }
    crate::stderr::print_report(&results.cases);
    for c in results.cases.iter().filter(|c| c.status == Status::Error) {
        eprintln!("error: {}: {}", c.id, c.error.as_deref().unwrap_or(""));
    }
    if total[2] > 0 {
        bail!("{} cases could not be run", total[2]);
    }
    if update_scoreboard {
        let path = dir.join("scoreboard.json");
        let board = Scoreboard::load(&path)?;
        match scoreboard::update(&board, &results) {
            Ok(next) => {
                next.save(&path)?;
                println!(
                    "tier2/scoreboard.json: {} of {} cases passing",
                    next.passing(),
                    next.cases.len()
                );
            }
            Err(regressions) => {
                for id in &regressions {
                    eprintln!("regression: {id}");
                }
                bail!(
                    "not updating tier2/scoreboard.json: {} recorded passes now fail",
                    regressions.len()
                );
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn run_case(
    engine: &dyn Engine,
    parity_dir: &Path,
    rc: &RepoCases,
    tree: Result<&RepoTree, &anyhow::Error>,
    cr: &CaseRecipe,
    keep: Option<&Path>,
    check: &crate::stderr::Check,
) -> CaseResult {
    let start = Instant::now();
    let mut result = CaseResult {
        id: cr.id.clone(),
        suite: rc.id.clone(),
        languages: rc.languages.clone(),
        reference: rc.reference.clone(),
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
    let outcome = (|| -> Result<()> {
        let tree = tree.map_err(|e| anyhow::anyhow!("{e:#}"))?;
        let Some(expected) = cr.expected.as_deref() else {
            bail!("not settled; run `tier2 settle`");
        };
        let changes = tree.recipe_changes(parity_dir, &rc.id, cr)?;
        if case::digest(&changes) != cr.input {
            bail!(
                "the recipe no longer produces its recorded input; re-run `tier2 cases` and `tier2 settle`"
            );
        }
        let skip = cr
            .accepted
            .as_ref()
            .map(|why| format!("accepted difference: {why}"))
            .or_else(|| case::skip_reason(engine, rc));
        if let Some(reason) = skip {
            result.status = Status::Skip;
            result.error = Some(reason);
            return Ok(());
        }
        let want = case::expected(tree, parity_dir, expected)?;
        let m = case::materialize(tree, &changes)?;
        // Tier-2 mutations never touch a directive, so the checkout's are the
        // case's; a tier-3 input may add or remove them.
        result.directives = if cr.mutation == Mutation::Fuzz {
            let scan = super::mutate::scan(&m.root)?;
            let names: BTreeSet<String> = scan.into_iter().flat_map(|f| f.directives).collect();
            names.into_iter().collect()
        } else {
            let names: BTreeSet<&String> = tree.scan.iter().flat_map(|f| &f.directives).collect();
            names.into_iter().cloned().collect()
        };
        let out = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            case::run_engine(engine, rc, &cr.extra_arguments, &m.root)
        })) {
            Ok(out) => out,
            Err(_) => {
                result.status = Status::Fail;
                result.mismatches = vec![crate::compare::Mismatch {
                    shape: crate::compare::Shape::Panic,
                    path: None,
                    kind: None,
                    attr: None,
                }];
                return Ok(());
            }
        };
        let got = super::tree::build_files(&m.root)?;
        if out.exit_code != 0 {
            result.failure_codes = out.failure_codes.clone();
        }
        result.mismatches = case::compare(&want, &got, cr.exit_code, out.exit_code);
        if let Some(keep) = keep {
            keep_output(&keep.join(&cr.id), &result.mismatches, &want, &got, &out)
                .with_context(|| format!("keeping the output under {}", keep.display()))?;
        }
        if result.mismatches.is_empty()
            && cr.reference_skew.is_some()
            && let Some(key) = &cr.signature
        {
            crate::tier3::fuzz::check_key_failure(key, out.exit_code, &out.failure_codes)?;
        }
        result.status = if result.mismatches.is_empty() {
            Status::Pass
        } else {
            Status::Fail
        };
        if let Some(want) = &cr.stderr_diagnostics {
            let t = &check.tables;
            let got = crate::runner::read_stderr(t, &rc.reference, &out, &m.root)?;
            let skewed = cr
                .stderr_skew
                .as_ref()
                .map_or(&[][..], |s| s.classes.as_slice());
            let mut found = t.compare(&rc.reference, want, &got.diagnostics, skewed)?;
            found.extend(t.unclassified(&rc.reference, &cr.stderr_unread)?);
            result.add_stderr(check, found);
        }
        Ok(())
    })();
    if let Err(e) = outcome {
        result.status = Status::Error;
        result.error = Some(format!("{e:#}"));
    }
    result.millis = start.elapsed().as_millis() as u64;
    result
}

/// Writes one case's output under `dest`, replacing what was there: the
/// expected and actual versions of every BUILD file a mismatch names, and what
/// the engine reported.
fn keep_output(
    dest: &Path,
    mismatches: &[crate::compare::Mismatch],
    want: &super::patch::Files,
    got: &super::patch::Files,
    out: &crate::engine::EngineOutput,
) -> Result<()> {
    if dest.exists() {
        fs::remove_dir_all(dest)?;
    }
    let write = |rel: &str, content: &[u8]| -> Result<()> {
        let path = dest.join(rel);
        fs::create_dir_all(path.parent().expect("below dest"))?;
        fs::write(&path, content).with_context(|| format!("writing {}", path.display()))
    };
    let paths: BTreeSet<&str> = mismatches
        .iter()
        .filter_map(|m| m.path.as_deref())
        .collect();
    for path in paths {
        if let Some(c) = want.get(path) {
            write(&format!("expected/{path}"), c)?;
        }
        if let Some(c) = got.get(path) {
            write(&format!("actual/{path}"), c)?;
        }
    }
    write("stdout.txt", out.stdout.as_bytes())?;
    write("stderr.txt", out.stderr.as_bytes())?;
    write("exit_code.txt", format!("{}\n", out.exit_code).as_bytes())
}

pub fn ratchet(parity_dir: &Path, results_path: &Path) -> Result<ExitCode> {
    let path = tier2_dir(parity_dir).join("scoreboard.json");
    if !path.exists() {
        bail!(
            "{} does not exist; create it with `tier2 run --update-scoreboard`",
            path.display()
        );
    }
    let board = Scoreboard::load(&path)?;
    let results = Results::load(results_path)?;
    let r = scoreboard::ratchet(&board, &results);
    for id in &r.regressions {
        eprintln!("regression: {id} is recorded as passing but did not pass");
    }
    for id in &r.unrecorded {
        eprintln!("unrecorded: {id} ran but is not in tier2/scoreboard.json");
    }
    for id in &r.missing {
        eprintln!("missing: {id} is in tier2/scoreboard.json but did not run");
    }
    if r.ok() {
        println!(
            "tier-2 ratchet: ok ({} of {} recorded cases passing)",
            board.passing(),
            board.cases.len()
        );
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!("tier-2 ratchet: failed");
        Ok(ExitCode::from(1))
    }
}
