//! `tier2 cases`: writes each selected repository's recipes into
//! `tier2/cases.json`.
//!
//! Per repository:
//!
//! 1. Derive the generator invocation ([`super::invocation`]) and the kinds the
//!    reference generates for its languages ([`super::kinds`]).
//! 2. Probe for hand-written rules: run the pinned reference once on the tree with
//!    every rule of a generated kind removed (except `# keep` ones). A rule of a
//!    generated kind that does not come back, by path, kind and name, is one the
//!    reference does not generate, so mutations leave it alone.
//! 3. List the files each per-file mutation applies to, and sample at most the
//!    size class's budget of them per mutation: a Fisher-Yates shuffle of the
//!    sorted list, seeded from the manifest seed, the repository id and the
//!    mutation (SplitMix64), keeping the first `budget`.
//! 4. Record a no-op case, a regenerate-repo case and the samples, each with the
//!    digest of its mutated files. A case whose id and digest are unchanged keeps
//!    its settled expectation.
//! 5. Keep the repository's tier-3 cases ([`crate::tier3`]) as they are; they
//!    lose their settled expectation when the invocation changes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};

use super::case::{self, RepoTree};
use super::fetch;
use super::invocation::{self, Invocations};
use super::kinds::KindsTable;
use super::manifest::{CaseRecipe, Manifest, RepoCases, case_id};
use super::mutate::{self, Mutation, RuleRef};
use super::{Selection, size_class, tier2_dir};
use crate::engine;
use crate::repos::{Repo, Repos};

pub fn command(
    parity_dir: &Path,
    repos: &Repos,
    sel: &Selection,
    jobs: usize,
    full: bool,
) -> Result<ExitCode> {
    let dir = tier2_dir(parity_dir);
    let manifest_path = dir.join("cases.json");
    let mut manifest = Manifest::load(&manifest_path)?;
    let invocations = Invocations::load(&dir.join("invocations.json"))?;
    let kinds = KindsTable::load(&dir.join("kinds.json"))?;
    let selected = sel.apply(&repos.repos)?;
    let reference = if full {
        None
    } else {
        Some(engine::by_name("reference", parity_dir)?)
    };
    let cache = fetch::cache_root()?;
    let results = super::parallel(&selected, jobs, |repo| {
        build(
            &cache,
            repo,
            &invocations,
            &kinds,
            &manifest,
            reference.as_deref(),
        )
        .with_context(|| repo.id.clone())
    });
    let mut failed = 0;
    for (repo, res) in selected.iter().zip(results) {
        match res {
            Ok(rc) => {
                let per: BTreeMap<&str, usize> =
                    rc.cases.iter().fold(BTreeMap::new(), |mut m, c| {
                        *m.entry(c.mutation.as_str()).or_default() += 1;
                        m
                    });
                println!(
                    "{:<40} {:>4} cases {:?}; eligible {:?}; hand-written {}",
                    repo.id,
                    rc.cases.len(),
                    per,
                    rc.eligible,
                    rc.hand_written.len()
                );
                if full {
                    for c in &rc.cases {
                        println!("  {}", c.id);
                    }
                } else {
                    manifest.put(rc);
                }
            }
            Err(e) => {
                failed += 1;
                eprintln!("error: {e:#}");
            }
        }
    }
    if !full {
        manifest.save(&manifest_path)?;
    }
    Ok(if failed > 0 {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}

/// The recipes of one repository. With no reference engine (`--full`), the
/// hand-written rules recorded in the manifest are reused and every eligible case
/// is listed.
fn build(
    cache: &Path,
    repo: &Repo,
    invocations: &Invocations,
    kinds: &KindsTable,
    manifest: &Manifest,
    reference: Option<&dyn engine::Engine>,
) -> Result<RepoCases> {
    let pristine = fetch::repo_dir(cache, repo);
    fetch::verify(&pristine, &repo.commit).context("run `tier2 fetch` first")?;
    let rec = invocations
        .repos
        .get(&repo.id)
        .with_context(|| format!("no entry in invocations.json for {}", repo.id))?;
    let inv = invocation::derive(&pristine, rec)?;
    let reference_id = if repo.generator.reference == "aspect-gazelle" {
        "aspect-gazelle"
    } else {
        "gazelle-v2"
    };
    let generated = kinds.generated(reference_id, &inv.languages)?;
    let previous = manifest.repo(&repo.id);
    let mut rc = RepoCases {
        id: repo.id.clone(),
        commit: repo.commit.clone(),
        reference: reference_id.to_string(),
        languages: inv.languages.clone(),
        arguments: inv.arguments.clone(),
        env: inv.env.clone(),
        repo_config: inv.repo_config,
        budget: *manifest.budgets.get(size_class(repo)?).with_context(|| {
            format!(
                "no budget for size class {}",
                size_class(repo).unwrap_or("")
            )
        })?,
        hand_written: Vec::new(),
        eligible: BTreeMap::new(),
        cases: Vec::new(),
    };

    let hand_written: BTreeSet<RuleRef> = match reference {
        Some(engine) => {
            let probe = RepoTree::load(
                pristine.clone(),
                &repo.url,
                generated.clone(),
                BTreeSet::new(),
                inv.repo_config,
            )?;
            probe_hand_written(&probe, &rc, engine)?
        }
        None => previous
            .map(|p| p.hand_written.iter().cloned().collect())
            .unwrap_or_default(),
    };
    rc.hand_written = hand_written.iter().cloned().collect();
    let tree = RepoTree::load(
        pristine,
        &repo.url,
        generated,
        hand_written,
        inv.repo_config,
    )?;

    let full = reference.is_none();
    let mut recipes = vec![(Mutation::Noop, None), (Mutation::Regenerate, None)];
    for mutation in Mutation::PER_FILE {
        let eligible: Vec<String> = tree
            .scan
            .iter()
            .filter(|f| tree.mutate(mutation, Some(&f.path)).is_ok())
            .map(|f| f.path.clone())
            .collect();
        rc.eligible
            .insert(mutation.as_str().to_string(), eligible.len());
        let chosen = if full {
            eligible
        } else {
            sample(eligible, rc.budget, manifest.seed, &repo.id, mutation)
        };
        recipes.extend(chosen.into_iter().map(|p| (mutation, Some(p))));
    }
    for (mutation, path) in recipes {
        let changes = tree.mutate(mutation, path.as_deref())?;
        let id = case_id(&repo.id, mutation, path.as_deref());
        let input = case::digest(&changes);
        let kept = previous
            .filter(|p| p.commit == rc.commit && p.arguments == rc.arguments && p.env == rc.env)
            .and_then(|p| p.cases.iter().find(|c| c.id == id && c.input == input));
        rc.cases.push(CaseRecipe {
            id,
            mutation,
            path,
            input,
            extra_arguments: vec![],
            expected: kept.and_then(|c| c.expected.clone()),
            exit_code: kept.map_or(0, |c| c.exit_code),
            signature: None,
            origin: None,
            accepted: None,
            reference_skew: None,
            note: None,
            stderr_diagnostics: kept.and_then(|c| c.stderr_diagnostics.clone()),
            stderr_unread: kept.map(|c| c.stderr_unread.clone()).unwrap_or_default(),
            stderr_skew: kept.and_then(|c| c.stderr_skew.clone()),
        });
    }
    if let Some(p) = previous {
        let same = p.commit == rc.commit && p.arguments == rc.arguments && p.env == rc.env;
        for c in p.cases.iter().filter(|c| c.mutation == Mutation::Fuzz) {
            let mut c = c.clone();
            if !same {
                c.expected = None;
                c.exit_code = 0;
                c.stderr_diagnostics = None;
                c.stderr_unread = Vec::new();
            }
            rc.cases.push(c);
        }
    }
    Ok(rc)
}

/// Runs the reference on the tree with every generated rule removed, and returns
/// the removed rules it did not put back.
fn probe_hand_written(
    tree: &RepoTree,
    rc: &RepoCases,
    engine: &dyn engine::Engine,
) -> Result<BTreeSet<RuleRef>> {
    if let Some(reason) = case::skip_reason(engine, rc) {
        bail!("the reference cannot run this repository: {reason}");
    }
    let changes = tree.mutate(Mutation::Regenerate, None)?;
    let m = case::materialize(tree, &changes)?;
    let out = case::run_engine(engine, rc, &[], &m.root);
    if out.exit_code != 0 {
        eprintln!(
            "{}: the probe run exited {}: {}",
            rc.id,
            out.exit_code,
            out.stderr.lines().last().unwrap_or("")
        );
    }
    let after = super::tree::build_files(&m.root)?;
    let mut hand = BTreeSet::new();
    for f in &tree.scan {
        let text = String::from_utf8_lossy(&tree.build_files[&f.path]).into_owned();
        let present = match after.get(&f.path) {
            Some(b) => mutate::all_rules(&f.path, &String::from_utf8_lossy(b))?,
            None => BTreeSet::new(),
        };
        let removed: BTreeSet<RuleRef> = match changes.get(&f.path) {
            Some(_) => mutate::generated_rules(&text, f, &tree.kinds)?
                .into_iter()
                .collect(),
            None => BTreeSet::new(),
        };
        for r in removed {
            if !present.contains(&(r.kind.clone(), r.name.clone())) {
                hand.insert(r);
            }
        }
    }
    Ok(hand)
}

/// Up to `budget` of `items` (sorted), chosen by a seeded shuffle, returned
/// sorted.
pub fn sample(
    mut items: Vec<String>,
    budget: usize,
    seed: u64,
    repo: &str,
    mutation: Mutation,
) -> Vec<String> {
    items.sort();
    if items.len() <= budget {
        return items;
    }
    let mut state = seed;
    for b in repo.bytes().chain([0]).chain(mutation.as_str().bytes()) {
        state = splitmix(&mut (state ^ u64::from(b)));
    }
    for i in (1..items.len()).rev() {
        let j = (splitmix(&mut state) % (i as u64 + 1)) as usize;
        items.swap(i, j);
    }
    items.truncate(budget);
    items.sort();
    items
}

/// SplitMix64: advances `state` and returns the next output.
pub fn splitmix(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_are_reproducible_and_bounded() {
        let items: Vec<String> = (0..50).map(|i| format!("d{i:02}/BUILD")).collect();
        let a = sample(items.clone(), 5, 1, "r", Mutation::RemoveRules);
        assert_eq!(a.len(), 5);
        assert_eq!(a, sample(items.clone(), 5, 1, "r", Mutation::RemoveRules));
        assert_ne!(
            a,
            sample(items.clone(), 5, 1, "r", Mutation::BlankAttributes)
        );
        assert_ne!(a, sample(items.clone(), 5, 2, "r", Mutation::RemoveRules));
        assert!(a.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(
            sample(items[..3].to_vec(), 5, 1, "r", Mutation::RemoveRules).len(),
            3
        );
    }
}
