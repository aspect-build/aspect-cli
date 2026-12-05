//! `orion-parity`: run the parity corpus, enforce the ratchet, rank failure groups.
//!
//! ```text
//! cargo run -p orion-parity -- run [--suite S]... [--case C]... [--update-scoreboard] [--keep-output DIR] [--stderr enforce|report]
//! cargo run -p orion-parity -- ratchet
//! cargo run -p orion-parity -- groups [--by suite,shape,kind,attr] [--limit N] [--json]
//! cargo run -p orion-parity -- settle --case C [--expect-exit-code N]
//! cargo run -p orion-parity -- tier2 fetch|cases|settle|run|ratchet|watch [--repo ID] [--size tiny,small]
//! cargo run -p orion-parity -- fuzz [--repo ID] [--size tiny,small] [--seed S] [--budget N | --time T] [--step N] [--record]
//! cargo run -p orion-parity -- watch [--suite S]... [--case C]...
//! ```
//!
//! `run` scores with the engine `--engine` names, else `ORION_PARITY_ENGINE`, else
//! `engine::DEFAULT`. `--keep-output` leaves each case's expected and actual output
//! under the directory (see `runner`). `--stderr=report` lists the cases whose
//! messages differ by cause from the reference's instead of failing them (see
//! `stderr`). `settle` writes the expected output of a
//! hand-authored case from the pinned reference (see `settle`).
//!
//! `watch` holds watch mode to fresh runs on the tier-1 cases whose oracle is
//! the tree (see `orion_parity::watch`), and exits 1 when a cycle differs.
//!
//! `fuzz` runs a tier-3 differential fuzzing session against the pinned
//! reference (see `orion_parity::tier3`), and exits 1 when it finds a
//! difference no recorded tier-3 case has or the engine's output varies, and 2
//! when it could not run, more than half of its steps included.
//!
//! `run` writes the results file that `ratchet` and `groups` read. Its exit code is
//! 0 whether cases pass or fail; it fails (2) when a case could not be run (an
//! unreadable fixture, or a corpus entry that disagrees with it), when
//! `docs/orion/plan.md` does not name a known difference of the corpus or one of
//! its matching cases, and when it refuses a scoreboard update. `ratchet` exits 1 on a violation. `groups --json` prints
//! each group with its stable id, every member case, and the members' suites,
//! languages, tiers and held-out cases (tiers and held-out cases from
//! `corpus.json`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use orion_parity::corpus::{self, Case, Corpus};
use orion_parity::engine;
use orion_parity::groups;
use orion_parity::repos::Repos;
use orion_parity::runner::{self, Results, Status};
use orion_parity::scoreboard::{self, Scoreboard};
use orion_parity::stderr;
use orion_parity::tier2;
use orion_parity::tier3;

#[derive(Parser)]
#[command(name = "orion-parity", about = "Orion parity harness")]
struct Cli {
    /// The `orion/parity` directory.
    #[arg(long, global = true, default_value_os_t = default_parity_dir())]
    parity_dir: PathBuf,
    /// The results file `run` writes and `ratchet` and `groups` read.
    #[arg(long, global = true)]
    results: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run tier-1 cases and write the results file.
    Run(RunArgs),
    /// Settle the expected output of hand-authored cases, and of imported cases
    /// sources.json lists as settled, with the reference engine: run it on each
    /// case's inputs and write the `.out` and `expected*.txt` files. Refused for
    /// other imported cases and when the reference cannot run the case or exits
    /// with another code.
    Settle {
        /// The case's full id. Repeatable.
        #[arg(long, required = true)]
        case: Vec<String>,
        /// The exit code the reference must exit with.
        #[arg(long, default_value_t = 0)]
        expect_exit_code: i32,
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
    /// Hold watch mode to fresh runs on tier-1 cases, over a script of edits
    /// per case; fail if a cycle differs.
    Watch {
        /// Only cases of this suite. Repeatable.
        #[arg(long)]
        suite: Vec<String>,
        /// Only this case: its full id, or its id without the suite. Repeatable.
        #[arg(long)]
        case: Vec<String>,
        /// Worker threads; defaults to the available parallelism.
        #[arg(long)]
        jobs: Option<usize>,
    },
    /// Tier 2: open-source repositories pinned by commit. Its `run` writes
    /// `target/orion-parity/tier2.json` unless `--results` is given.
    Tier2 {
        #[command(subcommand)]
        command: tier2::cli::Command,
    },
    /// Tier 3: a seeded differential fuzzing session on tier-2 repositories,
    /// against the pinned reference. Exits 1 when it finds a difference no
    /// recorded tier-3 case has or the engine's output varies, 2 when most
    /// steps could not run.
    Fuzz(tier3::FuzzArgs),
}

#[derive(clap::Args)]
struct RunArgs {
    /// Only cases of this suite (the first component of the id). Repeatable.
    #[arg(long)]
    suite: Vec<String>,
    /// Only this case: its full id, or its id without the suite. Repeatable.
    #[arg(long)]
    case: Vec<String>,
    /// Record the results in scoreboard.json. Refused if a recorded pass fails.
    #[arg(long)]
    update_scoreboard: bool,
    /// The engine to score; defaults to `ORION_PARITY_ENGINE`, else the
    /// branch's default engine. `reference` runs the pinned reference
    /// binaries (a harness self-test, not run in CI).
    #[arg(long, default_value_t = engine::default_name(), value_parser = clap::builder::PossibleValuesParser::new(engine::NAMES))]
    engine: String,
    /// Worker threads; defaults to the available parallelism.
    #[arg(long)]
    jobs: Option<usize>,
    /// Write each case's expected and actual output under this directory.
    #[arg(long)]
    keep_output: Option<PathBuf>,
    /// Whether a case whose messages differ by cause from the reference's
    /// fails (`enforce`) or only lists them (`report`); see `stderr`.
    #[arg(long, value_enum, default_value_t = stderr::Mode::default())]
    stderr: stderr::Mode,
}

/// The allocator `aspect configure` runs with, so the engine performs here as it
/// does there.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// The repository root: the cargo workspace's, or under `bazel run` the
/// workspace it ran in, since a Bazel-built binary must not embed its build path.
fn repo_root() -> PathBuf {
    #[cfg(feature = "bazel")]
    {
        std::env::var_os("BUILD_WORKSPACE_DIRECTORY")
            .map(PathBuf::from)
            .unwrap_or_default()
    }
    #[cfg(not(feature = "bazel"))]
    {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }
}

fn default_parity_dir() -> PathBuf {
    repo_root().join("orion/parity")
}

fn target_dir() -> PathBuf {
    repo_root().join("target/orion-parity")
}

/// mimalloc's `mi_option_purge_delay`, index 15 in `mi_option_e`
/// (`include/mimalloc.h`), which libmimalloc-sys does not name.
const MI_OPTION_PURGE_DELAY: libmimalloc_sys::mi_option_t = 15;

/// The milliseconds mimalloc waits before returning freed pages to the OS.
const PURGE_DELAY_MS: std::ffi::c_long = 10;

/// Return freed memory to the OS after [`PURGE_DELAY_MS`] rather than v3's
/// default of a second, unless the environment sets mimalloc's purge delay,
/// as the CLI's `main` does, so the engine's memory here is what
/// `aspect configure` uses.
///
/// mimalloc keeps a value it read from the environment (under any spelling it
/// accepts) and replaces only its built-in default, so a user's setting wins.
/// Call it before any other thread starts: mimalloc writes the option without
/// synchronisation.
fn set_default_purge_delay() {
    // SAFETY: `main` calls this before starting any other thread.
    unsafe { libmimalloc_sys::mi_option_set_default(MI_OPTION_PURGE_DELAY, PURGE_DELAY_MS) };
}

fn main() -> ExitCode {
    set_default_purge_delay();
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
    if let Command::Tier2 { command } = cli.command {
        let results = cli
            .results
            .unwrap_or_else(|| tier2::cli::default_results(&target_dir()));
        return tier2::cli::dispatch(&cli.parity_dir, &results, command);
    }
    if let Command::Fuzz(args) = cli.command {
        return tier3::dispatch(&cli.parity_dir, &target_dir(), args);
    }
    let results_path = cli
        .results
        .unwrap_or_else(|| target_dir().join("results.json"));
    match cli.command {
        Command::Run(args) => run(&cli.parity_dir, &results_path, &args),
        Command::Settle {
            case,
            expect_exit_code,
        } => settle(&cli.parity_dir, &case, expect_exit_code),
        Command::Ratchet => ratchet(&cli.parity_dir, &results_path),
        Command::Watch { suite, case, jobs } => {
            let corpus = Corpus::load(&cli.parity_dir.join("corpus.json"))?;
            let selected = select(&corpus, &suite, &case);
            if selected.is_empty() {
                bail!("no tier-1 case matches the filters");
            }
            let jobs =
                jobs.unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
            let reports = orion_parity::watch::tier1(&cli.parity_dir, &selected, jobs);
            Ok(if orion_parity::watch::print_reports(&reports) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            })
        }
        Command::Groups { by, limit, json } => {
            let dims = groups::parse_dims(&by)?;
            let results = Results::load(&results_path)?;
            let mut ranked = groups::group(&results.cases, &dims);
            let corpus = Corpus::load(&cli.parity_dir.join("corpus.json"))?;
            let mut meta: BTreeMap<String, (u8, bool)> = corpus
                .cases
                .iter()
                .map(|c| (c.id.clone(), (c.tier, c.holdout)))
                .collect();
            if let Some(repos) = Repos::load_if_present(&cli.parity_dir.join("repos.json"))? {
                meta.extend(tier2::case_meta(&cli.parity_dir, &repos)?);
            }
            groups::annotate_with(&mut ranked, &meta);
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
        Command::Tier2 { .. } | Command::Fuzz(_) => unreachable!("handled above"),
    }
}

/// Fails unless the plan, `docs/orion/plan.md` two levels above `parity_dir`,
/// names every known difference of `corpus` and its matching cases
/// ([`Corpus::check_documented`]). A missing plan names none.
fn check_documented(parity_dir: &std::path::Path, corpus: &Corpus) -> Result<()> {
    corpus
        .check_documented(&corpus::read_plan(parity_dir)?)
        .context("checking docs/orion/plan.md")
}

fn run(
    parity_dir: &std::path::Path,
    results_path: &std::path::Path,
    args: &RunArgs,
) -> Result<ExitCode> {
    let start = Instant::now();
    let (suites, cases) = (&args.suite, &args.case);
    let corpus = Corpus::load(&parity_dir.join("corpus.json"))?;
    check_documented(parity_dir, &corpus)?;
    if let Some(repos) = Repos::load_if_present(&parity_dir.join("repos.json"))? {
        eprintln!(
            "repos.json: {} tier-2 repositories (run them with `tier2 run`)",
            repos.repos.len()
        );
    }
    let filtered = !suites.is_empty() || !cases.is_empty();
    let selected = select(&corpus, suites, cases);
    if selected.is_empty() {
        bail!("no tier-1 case matches the filters");
    }
    let engine = engine::by_name(&args.engine, parity_dir)?;
    let jobs = args
        .jobs
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
    let cases = runner::run_keeping(
        engine.as_ref(),
        parity_dir,
        &selected,
        jobs,
        args.keep_output.as_deref(),
        Some(&stderr::Check::load(parity_dir, args.stderr)?),
    );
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
    stderr::print_report(&results.cases);
    for c in results.cases.iter().filter(|c| c.status == Status::Error) {
        eprintln!("error: {}: {}", c.id, c.error.as_deref().unwrap_or(""));
    }
    if total[2] > 0 {
        bail!("{} cases could not be run", total[2]);
    }

    if args.update_scoreboard {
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

/// The tier-1 cases not retired of `suites` (all when empty) named by
/// `cases` (all when empty), by full id or by id without the suite.
fn select<'c>(corpus: &'c Corpus, suites: &[String], cases: &[String]) -> Vec<&'c Case> {
    corpus
        .cases
        .iter()
        .filter(|c| c.tier == 1 && c.retired.is_none())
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
        .collect()
}

fn settle(parity_dir: &std::path::Path, ids: &[String], expect_exit_code: i32) -> Result<ExitCode> {
    let corpus = Corpus::load(&parity_dir.join("corpus.json"))?;
    let cases: Vec<&Case> = ids
        .iter()
        .map(|id| {
            corpus
                .cases
                .iter()
                .find(|c| c.id == *id)
                .ok_or_else(|| anyhow::anyhow!("no case {id:?} in corpus.json"))
        })
        .collect::<Result<_>>()?;
    let engine = engine::by_name("reference", parity_dir)?;
    for case in cases {
        let s = orion_parity::settle::settle(engine.as_ref(), parity_dir, case, expect_exit_code)?;
        println!("{}: settled with the reference", case.id);
        for (from, to) in &s.renamed {
            println!("  renamed {from} -> {to}");
        }
        for path in &s.written {
            println!("  wrote {path}");
        }
        for path in &s.ignored {
            println!("  left out new file {path}");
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

#[cfg(test)]
mod purge_delay_tests {
    use super::MI_OPTION_PURGE_DELAY;
    use std::ffi::{CStr, c_char, c_void};

    unsafe extern "C" {
        /// Writes mimalloc's version, then one `option '<name>': ...` line per
        /// option in `mi_option_e` order, to `out`.
        fn mi_options_print_out(out: libmimalloc_sys::mi_output_fun, arg: *mut c_void);
    }

    unsafe extern "C" fn collect(msg: *const c_char, arg: *mut c_void) {
        // SAFETY: `arg` is the `String` passed below, and mimalloc passes a
        // NUL-terminated message.
        let out = unsafe { &mut *(arg as *mut String) };
        out.push_str(&unsafe { CStr::from_ptr(msg) }.to_string_lossy());
    }

    /// The constant names mimalloc's purge delay, read from mimalloc's own
    /// option table, whatever the environment sets the option to.
    #[test]
    fn purge_delay_option_index_matches_mimalloc() {
        let mut printed = String::new();
        // SAFETY: `collect` only appends to `printed`, which outlives the call.
        unsafe { mi_options_print_out(Some(collect), &mut printed as *mut String as *mut c_void) };
        let names: Vec<&str> = printed
            .lines()
            .filter_map(|line| line.strip_prefix("option '")?.split('\'').next())
            .collect();
        assert_eq!(
            names.get(MI_OPTION_PURGE_DELAY as usize),
            Some(&"purge_delay"),
            "{printed}"
        );
    }
}
