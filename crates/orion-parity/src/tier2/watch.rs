//! `tier2 watch`: watch mode held to fresh runs on the selected repositories
//! (see [`crate::watch`]), each in a copy of its pinned checkout with the
//! inputs its cases get, or, with `--bench N`, the latency of a one-file
//! change against a fresh run and of a rescan of the unchanged tree.

use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context as _, Result, bail};

use super::case::{self, RepoTree};
use super::fetch;
use super::kinds::KindsTable;
use super::manifest::Manifest;
use super::{Selection, tier2_dir};
use crate::corpus::Oracle;
use crate::engine::EngineInput;
use crate::orion::OrionEngine;
use crate::repos::Repos;
use crate::watch::{self, CaseReport};

pub fn command(
    parity_dir: &Path,
    repos: &Repos,
    sel: &Selection,
    jobs: usize,
    bench: Option<usize>,
) -> Result<ExitCode> {
    let dir = tier2_dir(parity_dir);
    let manifest = Manifest::load(&dir.join("cases.json"))?;
    let kinds = KindsTable::load(&dir.join("kinds.json"))?;
    let selected = sel.apply(&repos.repos)?;
    let cache = fetch::cache_root()?;
    let engine = std::sync::Arc::new(OrionEngine::new(parity_dir));
    let jobs = if bench.is_some() { 1 } else { jobs };
    let reports = super::parallel(&selected, jobs, |repo| {
        let report = |outcome: Result<Vec<watch::Checked>, String>| CaseReport {
            id: repo.id.clone(),
            outcome,
        };
        let setup = (|| -> Result<_> {
            let rc = manifest
                .repo(&repo.id)
                .with_context(|| format!("{} has no cases; run `tier2 cases` first", repo.id))?;
            let pristine = fetch::repo_dir(&cache, repo);
            fetch::verify(&pristine, &repo.commit).context("run `tier2 fetch` first")?;
            let tree = RepoTree::load(
                pristine,
                &repo.url,
                kinds.generated(&rc.reference, &rc.languages)?,
                rc.hand_written.iter().cloned().collect(),
                rc.repo_config,
            )?;
            let m = case::materialize(&tree, &Default::default())?;
            Ok((rc, m))
        })();
        let (rc, m) = match setup {
            Ok(s) => s,
            Err(e) => return report(Err(format!("{e:#}"))),
        };
        let input = EngineInput {
            root: &m.root,
            arguments: &rc.arguments,
            env: &rc.env,
            languages: &rc.languages,
            module: None,
            reference: &rc.reference,
            reference_skew: None,
            orion_only: None,
            oracle: Oracle::Tree,
        };
        let Some(n) = bench else {
            return watch::check_case(&engine, &repo.id, &input);
        };
        match watch::bench(&engine, &input, n) {
            Err(e) => report(Err(format!("{e:#}"))),
            Ok(b) => {
                let ms = |d: &Duration| d.as_secs_f64() * 1000.0;
                let median = |ds: &[Duration]| {
                    let mut v: Vec<f64> = ds.iter().map(ms).collect();
                    v.sort_by(f64::total_cmp);
                    v.get(v.len() / 2).copied().unwrap_or(f64::NAN)
                };
                let own = if b.own.is_empty() {
                    "none written".to_owned()
                } else {
                    format!("{:.1} ms", median(&b.own))
                };
                println!(
                    "{}: {} directories updated; first cycle {:.0} ms; one-file change: cycle median {:.1} ms (regenerated {:?}), its own writes {own}, fresh run median {:.1} ms; quiet rescan median {:.1} ms",
                    repo.id,
                    b.updated,
                    ms(&b.first),
                    median(&b.cycles),
                    b.regenerated,
                    median(&b.fresh),
                    median(&b.rescans),
                );
                report(Ok(Vec::new()))
            }
        }
    });
    if bench.is_some() {
        for r in &reports {
            if let Err(e) = &r.outcome {
                eprintln!("{}: {e}", r.id);
            }
        }
        return Ok(ExitCode::SUCCESS);
    }
    if !watch::print_reports(&reports) {
        bail!("a watch cycle differs from a fresh run");
    }
    Ok(ExitCode::SUCCESS)
}
