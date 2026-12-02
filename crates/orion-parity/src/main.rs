//! `orion-parity`: run the parity corpus, enforce the ratchet, rank failure groups.
//!
//! ```text
//! cargo run -p orion-parity -- run [--suite S]... [--case C]... [--update-scoreboard]
//! cargo run -p orion-parity -- ratchet
//! cargo run -p orion-parity -- groups [--by suite,shape,kind,attr] [--limit N] [--json]
//! ```
//!
//! `run` writes the results file that `ratchet` and `groups` read. Its exit code is
//! 0 whether cases pass or fail; it fails (2) when a case could not be run (an
//! unreadable fixture, or a corpus entry that disagrees with it) and when it refuses
//! a scoreboard update. `ratchet` exits 1 on a violation. `groups --json` prints
//! each group with its stable id, every member case, and the members' suites,
//! languages, tiers and held-out cases (tiers and held-out cases from
//! `corpus.json`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

use orion_parity::corpus::{Case, Corpus};
use orion_parity::engine;
use orion_parity::groups;
use orion_parity::repos::Repos;
use orion_parity::runner::{self, Results, Status};
use orion_parity::scoreboard::{self, Scoreboard};

#[derive(Parser)]
#[command(name = "orion-parity", about = "Orion parity harness")]
struct Cli {
    /// The `orion/parity` directory.
    #[arg(long, global = true, default_value_os_t = default_parity_dir())]
    parity_dir: PathBuf,
    /// The results file `run` writes and `ratchet` and `groups` read.
    #[arg(long, global = true, default_value_os_t = default_results())]
    results: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run tier-1 cases and write the results file.
    Run {
        /// Only cases of this suite (the first component of the id). Repeatable.
        #[arg(long)]
        suite: Vec<String>,
        /// Only this case: its full id, or its id without the suite. Repeatable.
        #[arg(long)]
        case: Vec<String>,
        /// Record the results in scoreboard.json. Refused if a recorded pass fails.
        #[arg(long)]
        update_scoreboard: bool,
        /// The engine to score. `reference` runs the pinned reference binaries
        /// (a harness self-test, not run in CI).
        #[arg(long, default_value = "stub", value_parser = clap::builder::PossibleValuesParser::new(engine::NAMES))]
        engine: String,
        /// Worker threads; defaults to the available parallelism.
        #[arg(long)]
        jobs: Option<usize>,
    },
    /// Fail if a case scoreboard.json records as passing did not pass in the last
    /// run, or if the scoreboard and that run disagree on which cases exist.
    Ratchet,
    /// Rank the last run's failures by signature.
    Groups {
        /// Comma-separated dimensions: suite, language, shape, kind, attr, directive.
        #[arg(long, default_value = groups::DEFAULT_DIMS)]
        by: String,
        /// Show at most this many groups; 0 shows all.
        #[arg(long, default_value_t = 30)]
        limit: usize,
        /// Print JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
}

fn default_parity_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../orion/parity")
}

fn default_results() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/orion-parity/results.json")
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("orion-parity: error: {e:#}");
            ExitCode::from(2)
        }
    }
}

fn dispatch(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Command::Run {
            suite,
            case,
            update_scoreboard,
            engine,
            jobs,
        } => run(
            &cli.parity_dir,
            &cli.results,
            &suite,
            &case,
            update_scoreboard,
            &engine,
            jobs,
        ),
        Command::Ratchet => ratchet(&cli.parity_dir, &cli.results),
        Command::Groups { by, limit, json } => {
            let dims = groups::parse_dims(&by)?;
            let results = Results::load(&cli.results)?;
            let mut ranked = groups::group(&results.cases, &dims);
            let corpus = Corpus::load(&cli.parity_dir.join("corpus.json"))?;
            groups::annotate(&mut ranked, &corpus);
            if limit > 0 {
                ranked.truncate(limit);
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&ranked)?);
            } else {
                print!("{}", groups::table(&ranked, &dims));
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn run(
    parity_dir: &std::path::Path,
    results_path: &std::path::Path,
    suites: &[String],
    cases: &[String],
    update_scoreboard: bool,
    engine_name: &str,
    jobs: Option<usize>,
) -> Result<ExitCode> {
    let start = Instant::now();
    let corpus = Corpus::load(&parity_dir.join("corpus.json"))?;
    if let Some(repos) = Repos::load_if_present(&parity_dir.join("repos.json"))? {
        eprintln!(
            "repos.json: {} tier-2 repositories (case generation not implemented yet)",
            repos.repos.len()
        );
    }
    let filtered = !suites.is_empty() || !cases.is_empty();
    let selected: Vec<&Case> = corpus
        .cases
        .iter()
        .filter(|c| c.tier == 1)
        .filter(|c| suites.is_empty() || suites.iter().any(|s| s == c.suite()))
        .filter(|c| {
            cases.is_empty()
                || cases.iter().any(|want| {
                    *want == c.id
                        || c.id
                            .strip_prefix(c.suite())
                            .and_then(|r| r.strip_prefix('/'))
                            == Some(want)
                })
        })
        .collect();
    if selected.is_empty() {
        bail!("no tier-1 case matches the filters");
    }
    let engine = engine::by_name(engine_name, parity_dir)?;
    let jobs = jobs.unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
    let cases = runner::run(engine.as_ref(), parity_dir, &selected, jobs);
    let results = Results {
        engine: engine.name().to_string(),
        filtered,
        cases,
    };
    results.save(results_path)?;

    let columns = [Status::Pass, Status::Fail, Status::Error, Status::Skip];
    let mut per_suite: BTreeMap<&str, [usize; 4]> = BTreeMap::new();
    for c in &results.cases {
        let slot = per_suite.entry(c.suite.as_str()).or_default();
        slot[columns.iter().position(|s| *s == c.status).unwrap()] += 1;
    }
    let row = |name: &str, n: &[usize; 4]| {
        println!(
            "{:<28} {:>6} {:>6} {:>6} {:>6} {:>6}",
            name,
            n.iter().sum::<usize>(),
            n[0],
            n[1],
            n[2],
            n[3]
        )
    };
    println!(
        "{:<28} {:>6} {:>6} {:>6} {:>6} {:>6}",
        "suite", "cases", "pass", "fail", "error", "skip"
    );
    let mut total = [0usize; 4];
    for (suite, n) in &per_suite {
        row(suite, n);
        for i in 0..4 {
            total[i] += n[i];
        }
    }
    row("total", &total);
    let all: usize = total.iter().sum();
    println!(
        "{:.1}% passing with engine {:?} in {:.2}s; results in {}",
        100.0 * total[0] as f64 / all as f64,
        results.engine,
        start.elapsed().as_secs_f64(),
        results_path.display()
    );
    for c in results.cases.iter().filter(|c| c.status == Status::Error) {
        eprintln!("error: {}: {}", c.id, c.error.as_deref().unwrap_or(""));
    }
    if total[2] > 0 {
        bail!("{} cases could not be run", total[2]);
    }

    if update_scoreboard {
        let path = parity_dir.join("scoreboard.json");
        let board = Scoreboard::load(&path)?;
        match scoreboard::update(&board, &results) {
            Ok(next) => {
                next.save(&path)?;
                println!(
                    "scoreboard.json: {} of {} cases passing",
                    next.passing(),
                    next.cases.len()
                );
            }
            Err(regressions) => {
                for id in &regressions {
                    eprintln!("regression: {id}");
                }
                bail!(
                    "not updating scoreboard.json: {} recorded passes now fail",
                    regressions.len()
                );
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn ratchet(parity_dir: &std::path::Path, results_path: &std::path::Path) -> Result<ExitCode> {
    let path = parity_dir.join("scoreboard.json");
    if !path.exists() {
        bail!(
            "{} does not exist; create it with `run --update-scoreboard`",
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
        eprintln!("unrecorded: {id} ran but is not in scoreboard.json");
    }
    for id in &r.missing {
        eprintln!("missing: {id} is in scoreboard.json but did not run");
    }
    if !r.improvements.is_empty() {
        println!(
            "{} cases recorded as failing now pass; record them with `run --update-scoreboard`",
            r.improvements.len()
        );
    }
    if r.ok() {
        println!(
            "ratchet: ok ({} of {} recorded cases passing)",
            board.passing(),
            board.cases.len()
        );
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!("ratchet: failed");
        Ok(ExitCode::from(1))
    }
}
