//! `tier2 bench`: Orion's wall time and memory against the pinned reference
//! on tier-2 repositories, on the runs where both write the same BUILD files.
//!
//! Two scenarios per repository, from its settled cases:
//!
//! - `regenerate`: the regenerate-repo case, every generated rule removed;
//! - `noop`: the no-op case, the pinned checkout, already generated.
//!
//! Each run of a scenario times, interleaved so load drift hits every tool
//! alike:
//!
//! - `reference`: the pinned reference binary with the case's arguments and
//!   environment, as `tier2 settle` runs it, on a fresh copy of the tree; the
//!   BUILD files an aspect-gazelle run writes are then formatted as the synced
//!   buildtools release formats them, as in the settle run, after the timed
//!   run ([`crate::reference::Reformat`]);
//! - `orion` `cold`: Orion on a fresh copy, with an empty extraction cache;
//! - `orion` `warm`: Orion on another fresh copy at the same path, with the
//!   cache the cold run saved. A fresh copy has new inodes, so every file is
//!   read and hashed and its results come from the cache;
//! - `orion` `rerun` (no-op only): Orion again on the warm run's tree, as a
//!   second run on an unchanged checkout, where the cache's stat entries
//!   spare reading the files.
//!
//! Orion runs in a child process (`tier2 bench-orion`) through
//! [`OrionEngine::standalone`]: the case's arguments translated as the harness
//! translates them, every core, and a persistent extraction cache, which is
//! what `aspect generate` runs. Every timed process runs under `/usr/bin/time -l`
//! (GNU `time -v` elsewhere) for its user and system time and peak memory,
//! and after each run the
//! tree's BUILD files are compared with the case's expected ones; a run whose
//! output differs is recorded as not identical. Copies are made outside the
//! timed region.
//!
//! Each run appends one JSON line to the output file, with the load averages
//! read just before it (`/proc/loadavg`, else `sysctl -n vm.loadavg`), and,
//! with `--timings`, Orion's stage and callback report (see
//! [`orion_axl::timing`]). `orion/parity/perf/summarize.py` turns the file
//! into the results table.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context as _, Result, bail};
use serde::Serialize;

use super::case::{self, RepoTree};
use super::fetch;
use super::kinds::KindsTable;
use super::manifest::{CaseRecipe, Manifest, RepoCases};
use super::mutate::Mutation;
use super::patch::Files;
use super::tier2_dir;
use crate::corpus::Oracle;
use crate::engine::{Engine, EngineInput};
use crate::orion::OrionEngine;
use crate::reference::{ReferenceEngine, Reformat};
use crate::repos::Repos;

/// What `tier2 bench` runs.
#[derive(Debug, Clone)]
pub struct Options {
    pub repos: Vec<String>,
    pub runs: usize,
    pub scenarios: Vec<String>,
    pub tools: Vec<String>,
    /// Where copies, caches and the tools' `HOME` live; emptied per repository.
    pub work: PathBuf,
    /// The JSON lines file runs are appended to.
    pub out: PathBuf,
    /// Record Orion's stage and callback timings.
    pub timings: bool,
    /// Orion's worker threads; 0 for the available parallelism.
    pub jobs: usize,
}

pub const SCENARIOS: &[&str] = &["regenerate", "noop"];
pub const TOOLS: &[&str] = &["reference", "orion"];

/// One timed run.
#[derive(Debug, Serialize)]
struct Record<'a> {
    repo: &'a str,
    scenario: &'a str,
    tool: &'a str,
    state: &'a str,
    run: usize,
    wall_s: f64,
    user_s: Option<f64>,
    sys_s: Option<f64>,
    max_rss_bytes: Option<u64>,
    peak_footprint_bytes: Option<u64>,
    exit_code: i32,
    identical: bool,
    mismatches: usize,
    load: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    timings: Option<String>,
}

/// A scenario of one repository: its recipe and expected BUILD files.
struct Scenario<'a> {
    name: &'static str,
    recipe: &'a CaseRecipe,
    changes: std::collections::BTreeMap<String, Option<String>>,
    want: Files,
}

pub fn command(parity_dir: &Path, repos: &Repos, opts: &Options) -> Result<ExitCode> {
    let dir = tier2_dir(parity_dir);
    let manifest = Manifest::load(&dir.join("cases.json"))?;
    let kinds = KindsTable::load(&dir.join("kinds.json"))?;
    let cache_root = fetch::cache_root()?;
    let reference = if opts.tools.iter().any(|t| t == "reference") {
        Some(ReferenceEngine::locate(parity_dir)?)
    } else {
        None
    };
    let mut out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&opts.out)
        .with_context(|| format!("opening {}", opts.out.display()))?;
    let mut all_identical = true;
    for id in &opts.repos {
        let repo = repos
            .repos
            .iter()
            .find(|r| &r.id == id)
            .with_context(|| format!("no repository {id:?} in repos.json"))?;
        let rc = manifest
            .repo(id)
            .with_context(|| format!("{id} has no cases; run `tier2 cases` first"))?;
        if rc.commit != repo.commit {
            bail!(
                "cases.json is for {}, repos.json pins {}",
                rc.commit,
                repo.commit
            );
        }
        let pristine = fetch::repo_dir(&cache_root, repo);
        fetch::verify(&pristine, &repo.commit).context("run `tier2 fetch` first")?;
        let tree = RepoTree::load(
            pristine,
            &repo.url,
            kinds.generated(&rc.reference, &rc.languages)?,
            rc.hand_written.iter().cloned().collect(),
            rc.repo_config,
        )?;
        let mut scenarios = Vec::new();
        for name in SCENARIOS
            .iter()
            .filter(|s| opts.scenarios.iter().any(|o| o == *s))
        {
            let mutation = if *name == "noop" {
                Mutation::Noop
            } else {
                Mutation::Regenerate
            };
            let recipe = rc
                .cases
                .iter()
                .find(|c| c.mutation == mutation)
                .with_context(|| format!("{id} has no {name} case"))?;
            let expected = recipe
                .expected
                .as_deref()
                .with_context(|| format!("{} is not settled", recipe.id))?;
            let changes = tree.mutate(mutation, None)?;
            if case::digest(&changes) != recipe.input {
                bail!("{} no longer produces its recorded input", recipe.id);
            }
            scenarios.push(Scenario {
                name,
                recipe,
                changes,
                want: case::expected(&tree, parity_dir, expected)?,
            });
        }
        let work = opts.work.join(id);
        if work.exists() {
            fs::remove_dir_all(&work)?;
        }
        let home = work.join("home");
        fs::create_dir_all(&home)?;
        let cache = work.join("cache");
        let base = work.join("tree");
        let bench = Bench {
            parity_dir,
            rc,
            tree: &tree,
            base: &base,
            home: &home,
            reference: reference.as_ref(),
            timings: opts.timings,
            jobs: opts.jobs,
        };
        for run in 1..=opts.runs {
            for s in &scenarios {
                let mut record = |tool: &str, state: &str, m: Measured| -> Result<()> {
                    all_identical &= m.mismatches == 0;
                    eprintln!(
                        "{id} {} {tool} {state} run {run}: {:.2}s, {} MB, {}",
                        s.name,
                        m.wall_s,
                        m.max_rss_bytes.unwrap_or(0) / 1_000_000,
                        if m.mismatches == 0 {
                            "identical"
                        } else {
                            "DIFFERENT"
                        }
                    );
                    let line = serde_json::to_string(&Record {
                        repo: id,
                        scenario: s.name,
                        tool,
                        state,
                        run,
                        wall_s: m.wall_s,
                        user_s: m.user_s,
                        sys_s: m.sys_s,
                        max_rss_bytes: m.max_rss_bytes,
                        peak_footprint_bytes: m.peak_footprint_bytes,
                        exit_code: m.exit_code,
                        identical: m.mismatches == 0,
                        mismatches: m.mismatches,
                        load: m.load,
                        timings: m.timings,
                    })?;
                    writeln!(out, "{line}")?;
                    out.flush()?;
                    Ok(())
                };
                if opts.tools.iter().any(|t| t == "reference") {
                    let root = bench.fresh(s)?;
                    record("reference", "-", bench.reference(s, &root)?)?;
                }
                if opts.tools.iter().any(|t| t == "orion") {
                    if cache.exists() {
                        fs::remove_dir_all(&cache)?;
                    }
                    let root = bench.fresh(s)?;
                    record("orion", "cold", bench.orion(s, &root, &cache)?)?;
                    let root = bench.fresh(s)?;
                    record("orion", "warm", bench.orion(s, &root, &cache)?)?;
                    if s.name == "noop" {
                        record("orion", "rerun", bench.orion(s, &root, &cache)?)?;
                    }
                }
            }
        }
        fs::remove_dir_all(&work)?;
    }
    if !all_identical {
        eprintln!("some runs wrote other BUILD files than the expected ones");
        return Ok(ExitCode::from(1));
    }
    Ok(ExitCode::SUCCESS)
}

struct Bench<'a> {
    parity_dir: &'a Path,
    rc: &'a RepoCases,
    tree: &'a RepoTree,
    base: &'a Path,
    home: &'a Path,
    reference: Option<&'a ReferenceEngine>,
    timings: bool,
    jobs: usize,
}

/// What one timed process cost and whether it wrote the expected files.
struct Measured {
    wall_s: f64,
    user_s: Option<f64>,
    sys_s: Option<f64>,
    max_rss_bytes: Option<u64>,
    peak_footprint_bytes: Option<u64>,
    exit_code: i32,
    mismatches: usize,
    load: String,
    timings: Option<String>,
}

impl Bench<'_> {
    /// A fresh copy of the scenario's tree at the same path every time.
    fn fresh(&self, s: &Scenario<'_>) -> Result<PathBuf> {
        if self.base.exists() {
            fs::remove_dir_all(self.base)?;
        }
        fs::create_dir_all(self.base)?;
        case::materialize_in(self.tree, &s.changes, &self.base.canonicalize()?)
    }

    fn input<'i>(&'i self, root: &'i Path) -> EngineInput<'i> {
        EngineInput {
            root,
            arguments: &self.rc.arguments,
            env: &self.rc.env,
            languages: &self.rc.languages,
            reference: &self.rc.reference,
            reference_skew: None,
            orion_only: None,
            oracle: Oracle::Tree,
            module: None,
        }
    }

    fn reference(&self, s: &Scenario<'_>, root: &Path) -> Result<Measured> {
        let engine = self.reference.expect("located when the tool is selected");
        let input = self.input(root);
        let cmd = engine
            .command(&input, self.home)
            .map_err(|e| anyhow::anyhow!("{}: the reference cannot run it: {e}", self.rc.id))?;
        let reformat = engine.reformat(&input)?;
        self.measure(s, root, cmd, reformat)
    }

    fn orion(&self, s: &Scenario<'_>, root: &Path, cache: &Path) -> Result<Measured> {
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.args(["--parity-dir"])
            .arg(self.parity_dir)
            .args(["tier2", "bench-orion", "--repo", &self.rc.id, "--root"])
            .arg(root)
            .arg("--cache")
            .arg(cache)
            .arg("--jobs")
            .arg(self.jobs.to_string())
            .current_dir(root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.home)
            .stdin(Stdio::null());
        if self.timings {
            cmd.env(orion_axl::timing::ENV, "1");
        }
        self.measure(s, root, cmd, None)
    }

    /// Runs `cmd` (which must clear its environment, as both tools' commands
    /// do) under `/usr/bin/time -l`, then `reformat`, untimed, and compares the
    /// tree with the expected BUILD files.
    fn measure(
        &self,
        s: &Scenario<'_>,
        root: &Path,
        cmd: Command,
        reformat: Option<Reformat>,
    ) -> Result<Measured> {
        let mut timed = Command::new("/usr/bin/time");
        timed
            .arg(if cfg!(target_os = "macos") {
                "-l"
            } else {
                "-v"
            })
            .arg(cmd.get_program())
            .args(cmd.get_args())
            .env_clear();
        for (k, v) in cmd.get_envs() {
            if let Some(v) = v {
                timed.env(k, v);
            }
        }
        if let Some(dir) = cmd.get_current_dir() {
            timed.current_dir(dir);
        }
        timed.stdin(Stdio::null());
        let load = load_average();
        let start = Instant::now();
        let output = timed.output().context("running /usr/bin/time")?;
        let wall_s = start.elapsed().as_secs_f64();
        let stderr = String::from_utf8_lossy(&output.stderr);
        let rusage = Rusage::parse(&stderr);
        let exit_code = output.status.code().unwrap_or(-1);
        if let Some(reformat) = reformat {
            reformat
                .apply()
                .with_context(|| format!("{}: formatting the reference's output", self.rc.id))?;
        }
        let got = super::tree::build_files(root)?;
        let mismatches = case::compare(&s.want, &got, s.recipe.exit_code, exit_code).len();
        let timings = stderr.find("generate timings (ms):").map(|at| {
            stderr[at..]
                .lines()
                .take_while(|l| !l.trim_start().starts_with(|c: char| c.is_ascii_digit()))
                .collect::<Vec<_>>()
                .join("\n")
        });
        Ok(Measured {
            wall_s,
            user_s: rusage.user_s,
            sys_s: rusage.sys_s,
            max_rss_bytes: rusage.max_rss_bytes,
            peak_footprint_bytes: rusage.peak_footprint_bytes,
            exit_code,
            mismatches,
            load,
            timings,
        })
    }
}

/// What `/usr/bin/time -l` reports, from the end of a process's stderr.
#[derive(Debug, Default, PartialEq)]
struct Rusage {
    user_s: Option<f64>,
    sys_s: Option<f64>,
    max_rss_bytes: Option<u64>,
    peak_footprint_bytes: Option<u64>,
}

impl Rusage {
    /// Reads the `real/user/sys` line and the `maximum resident set size`
    /// and `peak memory footprint` lines of macOS's `time -l`, and GNU
    /// time's `Maximum resident set size (kbytes)` on Linux.
    fn parse(stderr: &str) -> Rusage {
        let mut r = Rusage::default();
        for line in stderr.lines() {
            let words: Vec<&str> = line.split_whitespace().collect();
            match words.as_slice() {
                [_, "real", user, "user", sys, "sys"] => {
                    r.user_s = user.parse().ok();
                    r.sys_s = sys.parse().ok();
                }
                [n, "maximum", "resident", "set", "size"] => r.max_rss_bytes = n.parse().ok(),
                [n, "peak", "memory", "footprint"] => r.peak_footprint_bytes = n.parse().ok(),
                ["Maximum", "resident", "set", "size", "(kbytes):", n] => {
                    r.max_rss_bytes = n.parse::<u64>().ok().map(|k| k * 1024)
                }
                ["User", "time", "(seconds):", n] => r.user_s = n.parse().ok(),
                ["System", "time", "(seconds):", n] => r.sys_s = n.parse().ok(),
                _ => {}
            }
        }
        r
    }
}

/// The 1, 5 and 15 minute load averages, as the system prints them.
fn load_average() -> String {
    if let Ok(s) = fs::read_to_string("/proc/loadavg") {
        return s.split_whitespace().take(3).collect::<Vec<_>>().join(" ");
    }
    Command::new("sysctl")
        .args(["-n", "vm.loadavg"])
        .output()
        .ok()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .trim()
                .trim_start_matches('{')
                .trim_end_matches('}')
                .trim()
                .to_owned()
        })
        .unwrap_or_default()
}

/// `tier2 bench-orion`: one Orion run on the case tree `root` of repository
/// `id`, as `tier2 bench` times it.
pub fn orion_child(
    parity_dir: &Path,
    id: &str,
    root: &Path,
    cache: &Path,
    jobs: usize,
) -> Result<ExitCode> {
    let manifest = Manifest::load(&tier2_dir(parity_dir).join("cases.json"))?;
    let rc = manifest
        .repo(id)
        .with_context(|| format!("{id} has no cases"))?;
    let engine = OrionEngine::standalone(
        parity_dir,
        jobs,
        Arc::new(orion_extract::Cache::open(cache)),
    );
    let out = engine.run(&EngineInput {
        root,
        arguments: &rc.arguments,
        env: &rc.env,
        languages: &rc.languages,
        reference: &rc.reference,
        reference_skew: None,
        orion_only: None,
        oracle: Oracle::Tree,
        module: None,
    });
    print!("{}", out.stdout);
    eprint!("{}", out.stderr);
    if let Some(report) = orion_axl::timing::report() {
        eprint!("{report}");
    }
    Ok(ExitCode::from(u8::try_from(out.exit_code).unwrap_or(1)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_macos_time() {
        let stderr = "gazelle: x\n        8.48 real        61.33 user         3.21 sys\n\
                      \x20         5478481920  maximum resident set size\n\
                      \x20                  0  average shared memory size\n\
                      \x20         4512651048  peak memory footprint\n";
        assert_eq!(
            Rusage::parse(stderr),
            Rusage {
                user_s: Some(61.33),
                sys_s: Some(3.21),
                max_rss_bytes: Some(5478481920),
                peak_footprint_bytes: Some(4512651048),
            }
        );
    }

    #[test]
    fn parses_gnu_time() {
        let stderr = "\tUser time (seconds): 1.50\n\tSystem time (seconds): 0.25\n\
                      \tMaximum resident set size (kbytes): 2048\n";
        assert_eq!(
            Rusage::parse(stderr),
            Rusage {
                user_s: Some(1.5),
                sys_s: Some(0.25),
                max_rss_bytes: Some(2048 * 1024),
                peak_footprint_bytes: None,
            }
        );
    }
}
