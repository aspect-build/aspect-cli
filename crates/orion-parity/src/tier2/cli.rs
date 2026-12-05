//! The `tier2` subcommand of `orion-parity`.
//!
//! ```text
//! orion-parity tier2 fetch  [SELECTION]
//! orion-parity tier2 cases  [SELECTION] [--full]
//! orion-parity tier2 settle [SELECTION] [--resettle] [--dry-run] [--no-inputs] [--report FILE]
//! orion-parity tier2 run    [SELECTION] [--engine NAME] [--update-scoreboard] [--keep-output DIR] [--stderr enforce|report]
//! orion-parity tier2 ratchet
//! orion-parity tier2 bench  --repo ID... [--runs N] [--scenario S]... [--tool T]... --out FILE [--work DIR] [--timings]
//! orion-parity tier2 watch  [SELECTION] [--bench N]
//! orion-parity tier2 configure [SELECTION] --cli PATH [--work DIR] [--out DIR]
//! ```
//!
//! SELECTION is `--repo ID` (repeatable), `--size tiny,small,...` and
//! `--no-holdout`. `run` writes its results to `target/orion-parity/tier2.json`
//! by default (the global `--results` flag overrides it), which `ratchet` and the
//! top-level `groups` read.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Result;
use clap::{Args, Subcommand};

use super::{Selection, fetch};
use crate::engine;
use crate::repos::Repos;

#[derive(Args, Debug, Clone)]
pub struct SelectionArgs {
    /// Only this repository. Repeatable.
    #[arg(long = "repo")]
    repos: Vec<String>,
    /// Only repositories of these size classes: tiny, small, medium, large.
    #[arg(long = "size", value_delimiter = ',')]
    sizes: Vec<String>,
    /// Leave out held-out repositories.
    #[arg(long)]
    no_holdout: bool,
    /// Worker threads; defaults to the available parallelism.
    #[arg(long)]
    jobs: Option<usize>,
}

impl SelectionArgs {
    pub fn selection(&self) -> Selection {
        Selection {
            repos: self.repos.clone(),
            sizes: self.sizes.clone(),
            exclude_holdout: self.no_holdout,
        }
    }

    pub fn jobs(&self) -> usize {
        self.jobs
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()))
    }
}

#[derive(Subcommand, Debug, Clone)]
pub enum Command {
    /// Fetch the selected repositories into the cache at their pinned commits.
    Fetch {
        #[command(flatten)]
        sel: SelectionArgs,
    },
    /// Write the selected repositories' case recipes into tier2/cases.json: probe
    /// which rules the reference generates, then sample each mutation kind.
    Cases {
        #[command(flatten)]
        sel: SelectionArgs,
        /// Print every eligible case instead of the budgeted sample, without
        /// writing cases.json.
        #[arg(long)]
        full: bool,
    },
    /// Run the pinned reference once per case and record the expected output:
    /// the checked-in files, or a baseline patch.
    Settle {
        #[command(flatten)]
        sel: SelectionArgs,
        /// Also write the per-repository restore rates as JSON here.
        #[arg(long)]
        report: Option<PathBuf>,
        /// Settle every selected case again, not only the unsettled ones.
        #[arg(long)]
        resettle: bool,
        /// Run the reference on every selected case and report the restore
        /// rates, without writing cases.json or baselines.
        #[arg(long)]
        dry_run: bool,
        /// Run the reference without the supplied generator inputs (the Go
        /// repository configuration), to measure what they change.
        #[arg(long)]
        no_inputs: bool,
    },
    /// Run the selected cases with an engine and write the results file.
    Run {
        #[command(flatten)]
        sel: SelectionArgs,
        /// The engine to score; defaults to `ORION_PARITY_ENGINE`, else the
        /// branch's default engine, as for tier 1.
        #[arg(long, default_value_t = engine::default_name(), value_parser = clap::builder::PossibleValuesParser::new(engine::NAMES))]
        engine: String,
        /// Record the results in tier2/scoreboard.json. Refused if a recorded pass
        /// fails.
        #[arg(long)]
        update_scoreboard: bool,
        /// Write each case's expected and actual BUILD files under this directory.
        #[arg(long)]
        keep_output: Option<PathBuf>,
        /// Whether a case whose messages differ by cause from the reference's
        /// fails (`enforce`) or only lists them (`report`); see `stderr`.
        #[arg(long, value_enum, default_value_t = crate::stderr::Mode::default())]
        stderr: crate::stderr::Mode,
    },
    /// Fail if a case tier2/scoreboard.json records as passing did not pass in the
    /// last run, or if an unfiltered run and the scoreboard disagree on the cases.
    Ratchet,
    /// Time Orion against the pinned reference on the regenerate-repo and no-op
    /// cases, appending one JSON line per run to the output file. Exits 1 when a
    /// run wrote other BUILD files than the expected ones.
    Bench {
        /// A repository to time. Repeatable.
        #[arg(long = "repo", required = true)]
        repos: Vec<String>,
        /// Runs of each scenario.
        #[arg(long, default_value_t = 5)]
        runs: usize,
        /// Only these scenarios. Repeatable.
        #[arg(long = "scenario", value_parser = clap::builder::PossibleValuesParser::new(super::bench::SCENARIOS))]
        scenarios: Vec<String>,
        /// Only these tools. Repeatable.
        #[arg(long = "tool", value_parser = clap::builder::PossibleValuesParser::new(super::bench::TOOLS))]
        tools: Vec<String>,
        /// The JSON lines file to append to.
        #[arg(long)]
        out: PathBuf,
        /// Where the tree copies and caches live; defaults to a directory under
        /// the system's temporary directory.
        #[arg(long)]
        work: Option<PathBuf>,
        /// Record Orion's stage and callback timings with each Orion run.
        #[arg(long)]
        timings: bool,
        /// Orion's worker threads; 0 for the available parallelism.
        #[arg(long, default_value_t = 0)]
        jobs: usize,
    },
    /// One timed Orion run of `tier2 bench`, on a case tree it prepared.
    #[command(hide = true)]
    BenchOrion {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        cache: PathBuf,
        /// Worker threads; 0 for the available parallelism.
        #[arg(long, default_value_t = 0)]
        jobs: usize,
    },
    /// Run the `aspect configure` task of the CLI binary at `--cli` on each
    /// selected repository's checkout as a user would, after the one-time
    /// setup, and hold its diff to the no-op expectation. Exits 1 when a
    /// repository differs or fails.
    Configure {
        #[command(flatten)]
        sel: SelectionArgs,
        /// The Aspect CLI binary, such as target/debug/aspect-cli.
        #[arg(long)]
        cli: PathBuf,
        /// Where the copies and the CLI's cache live; defaults to a directory
        /// under the system's temporary directory.
        #[arg(long)]
        work: Option<PathBuf>,
        /// Write each differing repository's diff to `<DIR>/<repo>.diff`.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Hold watch mode to fresh runs on each selected repository's checkout,
    /// over a script of edits; fail if a cycle differs.
    Watch {
        #[command(flatten)]
        sel: SelectionArgs,
        /// Instead, time N cycles after a one-file change against fresh runs.
        #[arg(long)]
        bench: Option<usize>,
    },
}

/// The default results file of `tier2 run`.
pub fn default_results(target_dir: &Path) -> PathBuf {
    target_dir.join("tier2.json")
}

pub fn dispatch(parity_dir: &Path, results: &Path, command: Command) -> Result<ExitCode> {
    let repos = Repos::load_if_present(&parity_dir.join("repos.json"))?
        .ok_or_else(|| anyhow::anyhow!("{}/repos.json does not exist", parity_dir.display()))?;
    match command {
        Command::Fetch { sel } => fetch_all(&repos, &sel),
        Command::Cases { sel, full } => {
            super::cases::command(parity_dir, &repos, &sel.selection(), sel.jobs(), full)
        }
        Command::Settle {
            sel,
            report,
            resettle,
            dry_run,
            no_inputs,
        } => super::settle::command(
            parity_dir,
            &repos,
            &sel.selection(),
            sel.jobs(),
            &super::settle::Options {
                resettle,
                dry_run,
                no_inputs,
                report,
            },
        ),
        Command::Run {
            sel,
            engine,
            update_scoreboard,
            keep_output,
            stderr,
        } => super::run::command(
            parity_dir,
            results,
            &repos,
            &sel.selection(),
            sel.jobs(),
            &super::run::Options {
                engine,
                update_scoreboard,
                keep_output,
                stderr,
            },
        ),
        Command::Ratchet => super::run::ratchet(parity_dir, results),
        Command::Bench {
            repos: ids,
            runs,
            scenarios,
            tools,
            out,
            work,
            timings,
            jobs,
        } => {
            let or_all = |v: Vec<String>, all: &[&str]| {
                if v.is_empty() {
                    all.iter().map(|s| (*s).to_owned()).collect()
                } else {
                    v
                }
            };
            super::bench::command(
                parity_dir,
                &repos,
                &super::bench::Options {
                    repos: ids,
                    runs,
                    scenarios: or_all(scenarios, super::bench::SCENARIOS),
                    tools: or_all(tools, super::bench::TOOLS),
                    work: work.unwrap_or_else(|| std::env::temp_dir().join("orion-bench")),
                    out,
                    timings,
                    jobs,
                },
            )
        }
        Command::BenchOrion {
            repo,
            root,
            cache,
            jobs,
        } => super::bench::orion_child(parity_dir, &repo, &root, &cache, jobs),
        Command::Configure {
            sel,
            cli,
            work,
            out,
        } => super::configure::command(
            parity_dir,
            &repos,
            &sel.selection(),
            &cli,
            &work.unwrap_or_else(|| std::env::temp_dir().join("orion-configure")),
            out.as_deref(),
        ),
        Command::Watch { sel, bench } => {
            super::watch::command(parity_dir, &repos, &sel.selection(), sel.jobs(), bench)
        }
    }
}

fn fetch_all(repos: &Repos, sel: &SelectionArgs) -> Result<ExitCode> {
    let cache = fetch::cache_root()?;
    let selected = sel.selection().apply(&repos.repos)?;
    let start = std::time::Instant::now();
    let results = super::parallel(&selected, sel.jobs().min(8), |r| fetch::fetch(&cache, r));
    let mut failed = 0;
    let mut fetched = 0;
    for (r, res) in selected.iter().zip(&results) {
        match res {
            Ok(f) => {
                fetched += usize::from(f.fetched);
                let size = fetch::tree_size(&f.dir).unwrap_or(0);
                println!(
                    "{:<40} {:>8} {:>7.1}s {:>8.1} MB",
                    r.id,
                    if f.fetched { "fetched" } else { "cached" },
                    f.millis as f64 / 1000.0,
                    size as f64 / 1e6
                );
            }
            Err(e) => {
                failed += 1;
                eprintln!("{}: {e:#}", r.id);
            }
        }
    }
    println!(
        "{} repositories ({fetched} fetched) in {:.1}s; cache {}",
        selected.len(),
        start.elapsed().as_secs_f64(),
        cache.display()
    );
    Ok(if failed > 0 {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}
