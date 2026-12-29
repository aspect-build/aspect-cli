//! Tier 2: open-source repositories pinned by commit, whose CI enforces their
//! generator, so their checked-in BUILD files are the generator's no-op state. The
//! plan is `docs/orion/plan.md`, "Tier 2" and "Settling expected output".
//!
//! # Files
//!
//! - `orion/parity/repos.json`: the repositories ([`crate::repos`]).
//! - `orion/parity/tier2/kinds.json`: the rule kinds each reference generates, with
//!   their merge attributes, derived from the references' sources by
//!   `orion/parity/tier2/kinds/gen.sh` ([`kinds`]).
//! - `orion/parity/tier2/invocations.json`: per repository, the generator target
//!   and arguments of its CI command, from which the reference invocation is
//!   derived ([`invocation`]), and any stop `aspect setup generate` makes on the
//!   target by design ([`stop`]).
//! - `orion/parity/tier2/cases.json`: the case recipes ([`manifest`]).
//! - `orion/parity/baselines/<repo>/...patch`: where the pinned reference does not
//!   restore the checked-in files, the patch from them to what it produces
//!   ([`patch`]).
//! - `orion/parity/tier2/scoreboard.json`: pass or fail per tier-2 case.
//!
//! Repositories are never committed: [`fetch`] keeps one read-only checkout per
//! pinned commit in a cache outside the repository, and every case runs in its
//! own writable copy.
//!
//! # Cases
//!
//! Per repository ([`cases`]): a no-op case, a regenerate-repo case, and per
//! mutation kind a seeded sample of the eligible files, at most the repository's
//! budget ([`mutate`]). Mutations only touch rules of kinds the reference generates
//! for the repository's languages, never `# keep` rules or rules the reference
//! does not generate (hand-written ones), and never directives or comments.
//! A repository's recorded tier-3 cases ([`crate::tier3`]) live beside its
//! tier-2 cases, settle and run the same way, and are told apart by their
//! mutation, `fuzz`.
//!
//! # Settling
//!
//! [`settle`] runs the pinned reference once per case on the mutated tree, with
//! the repository's own generator arguments in fix mode and the inputs a Bazel
//! build would hand it ([`inputs`]), and records either that it restores the
//! checked-in files or a baseline patch. [`run`] then scores any engine against
//! that expectation; [`case`] holds the steps they share.
//!
//! # The `aspect generate` task
//!
//! [`generate`] runs the CLI's `aspect generate` on each repository's no-op
//! tree as a user would, after the one-time setup a user does (following the
//! advice of a stop setup makes by design, [`stop`]), and holds it to the
//! same expectation.
//!
//! # Performance
//!
//! [`bench`] times Orion against the pinned reference on the regenerate-repo
//! and no-op cases, on the runs where both write the expected files.

pub mod bench;
pub mod case;
pub mod cases;
pub mod cli;
pub mod fetch;
pub mod generate;
pub mod inputs;
pub mod invocation;
pub mod kinds;
pub mod manifest;
pub mod mutate;
pub mod patch;
pub mod run;
pub mod settle;
pub mod stop;
pub mod tree;
pub mod watch;

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

use crate::repos::Repo;

/// Every case in `tier2/cases.json`, by id: its tier (2, or 3 for a recorded
/// fuzz finding) and whether its repository is held out in `repos`. Empty when
/// there is no manifest.
pub fn case_meta(
    parity_dir: &Path,
    repos: &crate::repos::Repos,
) -> Result<std::collections::BTreeMap<String, (u8, bool)>> {
    let path = tier2_dir(parity_dir).join("cases.json");
    if !path.exists() {
        return Ok(Default::default());
    }
    let manifest = manifest::Manifest::load(&path)?;
    let mut out = std::collections::BTreeMap::new();
    for rc in &manifest.repos {
        let holdout = repos.repos.iter().any(|r| r.id == rc.id && r.holdout);
        for c in &rc.cases {
            let tier = if c.mutation == mutate::Mutation::Fuzz {
                3
            } else {
                2
            };
            out.insert(c.id.clone(), (tier, holdout));
        }
    }
    Ok(out)
}

/// `orion/parity/tier2`.
pub fn tier2_dir(parity_dir: &Path) -> PathBuf {
    parity_dir.join("tier2")
}

/// A repository's size class, from its `size:<class>` tag: `tiny`, `small`,
/// `medium` or `large`.
pub fn size_class(repo: &Repo) -> Result<&str> {
    let mut classes = repo.tags.iter().filter_map(|t| t.strip_prefix("size:"));
    match (classes.next(), classes.next()) {
        (Some(c), None) => Ok(c),
        _ => bail!("{}: want exactly one size:<class> tag", repo.id),
    }
}

/// Which repositories a command works on.
#[derive(Debug, Clone, Default)]
pub struct Selection {
    /// Only these ids, if any.
    pub repos: Vec<String>,
    /// Only these size classes, if any.
    pub sizes: Vec<String>,
    /// Leave out held-out repositories.
    pub exclude_holdout: bool,
}

impl Selection {
    /// Whether the selection narrows the full set.
    pub fn filtered(&self) -> bool {
        !self.repos.is_empty() || !self.sizes.is_empty() || self.exclude_holdout
    }

    /// The selected repositories, in manifest order. Fails on an unknown id.
    pub fn apply<'a>(&self, all: &'a [Repo]) -> Result<Vec<&'a Repo>> {
        for id in &self.repos {
            if !all.iter().any(|r| &r.id == id) {
                bail!("no repository {id:?} in repos.json");
            }
        }
        let mut out = Vec::new();
        for r in all {
            if !self.repos.is_empty() && !self.repos.contains(&r.id) {
                continue;
            }
            if !self.sizes.is_empty()
                && !self.sizes.iter().any(|s| s == size_class(r).unwrap_or(""))
            {
                continue;
            }
            if self.exclude_holdout && r.holdout {
                continue;
            }
            out.push(r);
        }
        if out.is_empty() {
            bail!("no repository matches the selection");
        }
        Ok(out)
    }
}

/// Runs `f` on every item with `jobs` threads, returning results in item order.
pub fn parallel<T: Sync, R: Send>(items: &[T], jobs: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    let out: Mutex<Vec<(usize, R)>> = Mutex::new(Vec::with_capacity(items.len()));
    std::thread::scope(|scope| {
        for _ in 0..jobs.clamp(1, items.len().max(1)) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    let r = f(item);
                    out.lock().unwrap().push((i, r));
                }
            });
        }
    });
    let mut out = out.into_inner().unwrap();
    out.sort_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, r)| r).collect()
}
