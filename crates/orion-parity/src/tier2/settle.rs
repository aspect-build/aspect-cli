//! `tier2 settle`: runs the pinned reference once per case and records the
//! expected output in `tier2/cases.json`: `checked-in` when the reference exits
//! 0 and leaves every BUILD file as the pinned commit has it, else a baseline
//! patch from the checked-in BUILD files to the reference's, under
//! `orion/parity/baselines/`, and its exit code; and the reference's
//! messages by cause, read from its stderr ([`crate::stderr`]), with the
//! lines of it no recogniser reads.
//!
//! A tier-3 case with a `reference_skew`, an instance of a known difference,
//! is settled with Orion's output instead ([`crate::engine::DEFAULT`]), and
//! only while the reference's output still differs from it.
//!
//! Only unsettled cases run unless `--resettle` is given. A baseline of the
//! settled repositories that no case names any more is deleted. The restore
//! rate, the share of cases the reference settles as `checked-in`, is printed
//! per repository and mutation and optionally written as JSON. `--dry-run`
//! measures without writing anything, and `--no-inputs` runs the reference
//! without the inputs [`super::inputs`] supplies, to measure what they change.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context as _, Result, bail};
use serde::Serialize;

use super::case::{self, RepoTree};
use super::fetch;
use super::kinds::KindsTable;
use super::manifest::{CHECKED_IN, Manifest, RepoCases, baseline_path};
use super::patch;
use super::{Selection, tier2_dir};
use crate::engine::{self, Engine};
use crate::repos::Repos;

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub resettle: bool,
    pub dry_run: bool,
    pub no_inputs: bool,
    pub report: Option<PathBuf>,
}

/// One repository's settling outcome.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RepoReport {
    pub cases: usize,
    pub checked_in: usize,
    pub restore_rate: f64,
    /// Per mutation: [cases, checked-in].
    pub by_mutation: BTreeMap<String, [usize; 2]>,
    pub baseline_bytes: u64,
}

struct Settled {
    expected: String,
    exit_code: i32,
    patch: Option<Vec<u8>>,
    /// What the tables read in the reference's stderr; None for a case
    /// settled with Orion's output.
    read: Option<crate::stderr::Read>,
}

pub fn command(
    parity_dir: &Path,
    repos: &Repos,
    sel: &Selection,
    jobs: usize,
    opts: &Options,
) -> Result<ExitCode> {
    let start = Instant::now();
    let dir = tier2_dir(parity_dir);
    let manifest_path = dir.join("cases.json");
    let mut manifest = Manifest::load(&manifest_path)?;
    let kinds = KindsTable::load(&dir.join("kinds.json"))?;
    let selected = sel.apply(&repos.repos)?;
    let engine = engine::by_name("reference", parity_dir)?;
    let tables = crate::stderr::Tables::load(parity_dir)?;
    let orion = engine::by_name(engine::DEFAULT, parity_dir)?;
    let cache = fetch::cache_root()?;

    let mut work: Vec<(usize, usize)> = Vec::new();
    let mut trees: Vec<(RepoCases, RepoTree)> = Vec::new();
    for repo in &selected {
        let Some(rc) = manifest.repo(&repo.id) else {
            bail!("{} has no cases; run `tier2 cases` first", repo.id);
        };
        if rc.commit != repo.commit {
            bail!(
                "{}: cases.json is for {}, repos.json pins {}",
                repo.id,
                rc.commit,
                repo.commit
            );
        }
        let mut rc = rc.clone();
        if opts.no_inputs && rc.repo_config {
            rc.repo_config = false;
            if let Some(i) = rc.arguments.iter().position(|a| a == "-repo_config") {
                rc.arguments.drain(i..i + 2);
            }
        }
        let pristine = fetch::repo_dir(&cache, repo);
        fetch::verify(&pristine, &repo.commit).context("run `tier2 fetch` first")?;
        let tree = RepoTree::load(
            pristine,
            &repo.url,
            kinds.generated(&rc.reference, &rc.languages)?,
            rc.hand_written.iter().cloned().collect(),
            rc.repo_config,
        )?;
        let r = trees.len();
        for (c, cr) in rc.cases.iter().enumerate() {
            let unrecorded = cr.stderr_diagnostics.is_none() && cr.reference_skew.is_none();
            if opts.resettle || opts.dry_run || cr.expected.is_none() || unrecorded {
                work.push((r, c));
            }
        }
        trees.push((rc, tree));
    }

    let results = super::parallel(&work, jobs, |&(r, c)| {
        let (rc, tree) = &trees[r];
        settle_one(
            engine.as_ref(),
            orion.as_ref(),
            &tables,
            parity_dir,
            rc,
            tree,
            c,
        )
        .with_context(|| rc.cases[c].id.clone())
    });

    let mut reports: BTreeMap<String, RepoReport> = BTreeMap::new();
    let mut failed = 0;
    let mut updates: BTreeMap<String, Vec<(usize, Settled)>> = BTreeMap::new();
    for (&(r, c), res) in work.iter().zip(results) {
        let (rc, _) = &trees[r];
        match res {
            Ok(s) => {
                let rep = reports.entry(rc.id.clone()).or_default();
                let restored = usize::from(s.expected == CHECKED_IN);
                rep.cases += 1;
                rep.checked_in += restored;
                let m = rep
                    .by_mutation
                    .entry(rc.cases[c].mutation.as_str().to_string())
                    .or_default();
                m[0] += 1;
                m[1] += restored;
                rep.baseline_bytes += s.patch.as_ref().map_or(0, |p| p.len() as u64);
                updates.entry(rc.id.clone()).or_default().push((c, s));
            }
            Err(e) => {
                failed += 1;
                eprintln!("error: {e:#}");
            }
        }
    }
    for rep in reports.values_mut() {
        rep.restore_rate = rep.checked_in as f64 / rep.cases.max(1) as f64;
    }

    if !opts.dry_run {
        for (id, settled) in updates {
            let mut rc = manifest.repo(&id).expect("selected").clone();
            for (c, s) in settled {
                if let Some(p) = &s.patch {
                    let path = parity_dir.join(&s.expected);
                    fs::create_dir_all(path.parent().expect("has a parent"))?;
                    fs::write(&path, p).with_context(|| format!("writing {}", path.display()))?;
                }
                rc.cases[c].expected = Some(s.expected);
                rc.cases[c].exit_code = s.exit_code;
                let (diagnostics, unread) = match s.read {
                    Some(r) => (Some(r.diagnostics), r.unread),
                    None => (None, Vec::new()),
                };
                rc.cases[c].stderr_diagnostics = diagnostics;
                rc.cases[c].stderr_unread = unread;
            }
            manifest.put(rc);
        }
        manifest.save(&manifest_path)?;
        for repo in &selected {
            prune_baselines(parity_dir, manifest.repo(&repo.id).expect("selected"))?;
        }
    }

    println!(
        "{:<40} {:>6} {:>10} {:>8}  by mutation (checked-in/cases)",
        "repository", "cases", "checked-in", "rate"
    );
    for (id, rep) in &reports {
        let by: Vec<String> = rep
            .by_mutation
            .iter()
            .map(|(m, [n, k])| format!("{m} {k}/{n}"))
            .collect();
        println!(
            "{:<40} {:>6} {:>10} {:>7.0}%  {}",
            id,
            rep.cases,
            rep.checked_in,
            100.0 * rep.restore_rate,
            by.join(", ")
        );
    }
    let (n, k): (usize, usize) = reports
        .values()
        .fold((0, 0), |(n, k), r| (n + r.cases, k + r.checked_in));
    println!(
        "{n} cases settled, {k} checked-in ({:.0}%), {} baselines in {:.1}s{}",
        100.0 * k as f64 / n.max(1) as f64,
        n - k,
        start.elapsed().as_secs_f64(),
        if opts.dry_run { " (dry run)" } else { "" }
    );
    if let Some(path) = &opts.report {
        fs::write(path, serde_json::to_string_pretty(&reports)? + "\n")?;
    }
    Ok(if failed > 0 {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}

/// Settles case `c` of `rc` with `reference`'s output, its messages by
/// cause and the lines of its stderr `tables` does not read, or, for a case with a
/// `reference_skew`, with `orion`'s output and no messages, failing when
/// the reference's output agrees.
fn settle_one(
    reference: &dyn Engine,
    orion: &dyn Engine,
    tables: &crate::stderr::Tables,
    parity_dir: &Path,
    rc: &RepoCases,
    tree: &RepoTree,
    c: usize,
) -> Result<Settled> {
    let cr = &rc.cases[c];
    if let Some(reason) = case::skip_reason(reference, rc) {
        bail!("the reference cannot run this repository: {reason}");
    }
    let changes = tree.recipe_changes(parity_dir, &rc.id, cr)?;
    if case::digest(&changes) != cr.input {
        bail!("the recipe no longer produces its recorded input; re-run `tier2 cases`");
    }
    type Run = (i32, patch::Files, crate::stderr::Read);
    let run = |engine: &dyn Engine| -> Result<Run> {
        let m = case::materialize(tree, &changes)?;
        let out = case::run_engine(engine, rc, &cr.extra_arguments, &m.root);
        let read = crate::runner::read_stderr(tables, &rc.reference, &out, &m.root)?;
        Ok((out.exit_code, super::tree::build_files(&m.root)?, read))
    };
    let (exit_code, got, read) = run(reference)?;
    let (exit_code, got, read) = match &cr.reference_skew {
        None => (exit_code, got, Some(read)),
        Some(skew) => {
            let (e, g, _) = run(orion)?;
            if (e, &g) == (exit_code, &got) {
                bail!(
                    "the reference's output is Orion's, so the case shows no difference: drop its reference_skew ({skew})"
                );
            }
            (e, g, None)
        }
    };
    if exit_code == 0 && got == tree.build_files {
        return Ok(Settled {
            expected: CHECKED_IN.into(),
            exit_code: 0,
            patch: None,
            read,
        });
    }
    Ok(Settled {
        expected: baseline_path(&cr.id),
        exit_code,
        patch: Some(patch::diff(&tree.build_files, &got)),
        read,
    })
}

/// Deletes the baselines under `baselines/<repo>/` that no case names.
fn prune_baselines(parity_dir: &Path, rc: &RepoCases) -> Result<()> {
    let named: BTreeSet<PathBuf> = rc
        .cases
        .iter()
        .filter_map(|c| c.expected.as_deref())
        .filter(|e| *e != CHECKED_IN)
        .map(|e| parity_dir.join(e))
        .collect();
    let root = parity_dir.join("baselines").join(&rc.id);
    if root.exists() {
        prune(&root, &named)?;
    }
    Ok(())
}

fn prune(dir: &Path, keep: &BTreeSet<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            prune(&path, keep)?;
            if fs::read_dir(&path)?.next().is_none() {
                fs::remove_dir(&path)?;
            }
        } else if !keep.contains(&path) {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}
