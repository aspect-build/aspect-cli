//! Tier 3: differential fuzzing. The plan is `docs/orion/plan.md`, "Tier 3".
//!
//! Tier 2 replays a fixed set of mutations. Tier 3 generates new ones: each
//! step of a seeded session mutates a tier-2 repository at random
//! ([`mutations`]), runs the pinned reference and Orion on the same tree, and
//! compares the BUILD files byte for byte ([`fuzz`]). A difference is a
//! finding. Findings are grouped by signature (the reference, then each
//! mismatch's shape, rule kind and attribute), the first step of each
//! signature that a second run confirms is minimised ([`minimize`]), and with
//! `--record` each new one becomes a recorded case.
//!
//! # Reproducibility
//!
//! A step's random numbers depend only on the session seed, the step number
//! and the repository id ([`rng`]), so
//! `orion-parity fuzz --seed S --repo R --step N` replays step N of any session
//! with seed S that picked R for it, whatever else that session selected.
//! Every finding prints that command.
//!
//! # Recorded cases
//!
//! A recorded finding is a tier-2 case of the mutation `fuzz` in
//! `orion/parity/tier2/cases.json`, named `<repo>/fuzz/s<seed>-<step>`: its
//! minimised input is a patch against the pinned checkout,
//! `orion/parity/tier3/<repo>/s<seed>-<step>.patch`, and the arguments a
//! partial run appends to the invocation are its `extra_arguments`; `tier2
//! settle` records the reference's output on it as for any tier-2 case; and
//! `tier2 run` runs it with no reference, so the PR job holds Orion to it. Its `signature` makes
//! later sessions count the same difference as known. A case whose reference
//! output varies between runs carries `accepted` with the reason, which the
//! plan's known differences must name, and `tier2 run` skips it; one that
//! shows a known difference carries `reference_skew`, the tier-1 case of that
//! difference, and is settled with Orion's output; an open one may carry a
//! `note`.
//!
//! # Files
//!
//! - `orion/parity/tier3/<repo>/<name>.patch`: recorded inputs.
//! - `<out>/findings.json` (`target/orion-parity/fuzz/` by default): the last
//!   session's signatures, minimised findings and errors.
//! - With `--keep DIR`, `DIR/<repo>-s<seed>-<step>/`: a minimised finding's
//!   input tree and each engine's output tree and messages.

pub mod fuzz;
pub mod minimize;
pub mod mutations;
pub mod rng;
pub mod view;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Result, bail};
use clap::Args;

use crate::engine;
use crate::repos::Repos;
use crate::tier2::cli::SelectionArgs;

/// `orion-parity fuzz`.
#[derive(Args, Debug, Clone)]
pub struct FuzzArgs {
    #[command(flatten)]
    sel: SelectionArgs,
    /// The session seed.
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Steps to run (default 100 when no --time is given).
    #[arg(long)]
    budget: Option<u64>,
    /// Keep starting steps for this long: `90s`, `20m` or `2h`.
    #[arg(long, value_parser = parse_duration)]
    time: Option<Duration>,
    /// Replay only this step, printing its ops; needs one --repo.
    #[arg(long)]
    step: Option<u64>,
    /// The most ops one step makes.
    #[arg(long, default_value_t = fuzz::DEFAULT_OPS)]
    ops: usize,
    /// The engine under test.
    #[arg(long, default_value_t = engine::default_name(), value_parser = clap::builder::PossibleValuesParser::new(engine::NAMES))]
    engine: String,
    /// Findings minimised per signature.
    #[arg(long, default_value_t = 1)]
    per_signature: usize,
    /// Trials one minimisation may run, each a run of both engines.
    #[arg(long, default_value_t = 300)]
    trials: usize,
    /// Where findings.json goes; defaults to target/orion-parity/fuzz.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Record each minimised finding with a new signature as a tier-3 case,
    /// settle it and record its result in tier2/scoreboard.json.
    #[arg(long)]
    record: bool,
    /// Leave each minimised finding's input tree and both engines' output
    /// trees under this directory, for triage.
    #[arg(long)]
    keep: Option<PathBuf>,
    /// Instead of fuzzing, record the findings of an earlier session's
    /// findings.json on the selected repositories (with --step, that step's
    /// only), as --record does: for a finding Orion no longer shows.
    #[arg(long)]
    record_from: Option<PathBuf>,
}

/// Parses `90s`, `20m`, `2h` or a number of seconds.
fn parse_duration(s: &str) -> Result<Duration> {
    let (n, unit) = match s.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => s.split_at(i),
        None => (s, "s"),
    };
    let n: u64 = n.parse()?;
    Ok(Duration::from_secs(match unit {
        "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        _ => bail!("bad duration {s:?}: want a number with s, m or h"),
    }))
}

pub fn dispatch(parity_dir: &Path, target_dir: &Path, args: FuzzArgs) -> Result<ExitCode> {
    let repos = Repos::load_if_present(&parity_dir.join("repos.json"))?
        .ok_or_else(|| anyhow::anyhow!("{}/repos.json does not exist", parity_dir.display()))?;
    let budget = match (args.budget, args.time) {
        (None, None) => Some(100),
        (b, _) => b,
    };
    fuzz::command(
        parity_dir,
        &repos,
        &args.sel.selection(),
        &fuzz::Options {
            seed: args.seed,
            budget,
            time: args.time,
            step: args.step,
            max_ops: args.ops.max(1),
            engine: args.engine,
            jobs: args.sel.jobs(),
            per_signature: args.per_signature,
            trials: args.trials,
            out: args.out.unwrap_or_else(|| target_dir.join("fuzz")),
            record: args.record,
            keep: args.keep,
            record_from: args.record_from,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_durations() {
        assert_eq!(parse_duration("90").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("20m").unwrap(), Duration::from_secs(1200));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        assert!(parse_duration("2d").is_err());
        assert!(parse_duration("m").is_err());
    }
}
