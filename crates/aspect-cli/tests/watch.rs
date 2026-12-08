//! `build --watch` and `test --watch` run the Bazel command again after each
//! settled batch of workspace changes, each run concluded from its own
//! results, until Ctrl-C ends the session with the last run's result. A
//! change in a local repository outside the workspace runs it again too,
//! though not `gazelle --watch`. An edit to an rc file the session read
//! warns that it takes a restart, and CI refuses a session. A long
//! session's history record keeps only its newest builds. `gazelle --watch`
//! and `run --watch` share the Ctrl-C-as-Bazel-starts endings and the CI
//! refusal.
//!
//! Each case runs the task in a fresh workspace against the `basil` fake.
//! `BASIL_ARGV_LOG` records the command line of each Bazel invocation. A
//! `build_end` hook prints each run's exit code and phase, and a
//! `task_update` hook marks each run's conclusion (`concluded`) and the
//! session's closing update (`closed`) with their repro commands, and every
//! session's closing update with its Bazel stream's state.
//! The fake's state and the CLI's own files live beside the workspace, not in
//! it, so the only change the session sees is the one the test makes.

#![cfg(unix)]

mod common;
mod session;

use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use common::{base_env, basil_bin};
use session::Cli;

/// How long `Session::settle` waits with no run starting, and a test with
/// no run expected: on macOS, longer than the few seconds a busy fseventsd
/// delays most reports it does deliver; elsewhere, longer than a batch
/// takes to settle and a run takes to start.
const QUIET: Duration = Duration::from_secs(if cfg!(target_os = "macos") { 5 } else { 2 });

/// How long `Session::edit_until_next_run` waits for a run before writing
/// again: well past `QUIET`, so that an edit whose report is only late is
/// rarely written, and run, twice.
const REWRITE_AFTER: Duration = Duration::from_secs(20);

/// A watch session: the CLI and the dirs it runs in.
struct Session {
    /// First, so it is dropped first: a failed test kills the CLI and basil
    /// before their folder is removed.
    cli: Cli,
    dir: tempfile::TempDir,
}

impl Session {
    /// Start `aspect <verb> //... --watch` (`gazelle --watch`, `run //:t
    /// --watch`) in a fresh workspace whose builds run basil's `scenario`.
    fn start(verb: &str, scenario: &str) -> Self {
        Self::start_with(verb, scenario, &[], false, true)
    }

    /// `start`, with `env` set as well, with every `bazel info` held from the
    /// first run on when `held` (see `hold_bazel_start`), and without
    /// `--watch` unless `watch`.
    fn start_with(
        verb: &str,
        scenario: &str,
        env: &[(&str, &str)],
        held: bool,
        watch: bool,
    ) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join(".aspect")).expect(".aspect");
        std::fs::write(ws.join("MODULE.bazel"), "").expect("MODULE.bazel");
        std::fs::write(ws.join("MODULE.aspect"), "").expect("MODULE.aspect");
        std::fs::write(ws.join("src.txt"), "0").expect("src.txt");
        std::fs::write(ws.join(".bazelrc"), "# the session reads this\n").expect(".bazelrc");
        std::fs::write(
            ws.join(".aspect").join("config.axl"),
            format!(
                r#"load("@aspect//traits.axl", "BazelTrait", "Phases")

def _concluded(ctx, update):
    if update.kind == "bazel_results" and update.status in ("passed", "warning", "failed"):
        print("%s repro_commands=%d" % ("closed" if update.final else "concluded", len(update.data["repro_commands"])))
    if update.kind in ("gazelle_results", "bazel_results") and update.final:
        print("closed stream=%s" % update.data.get("bazel", {{}}).get("stream", ""))

def config(ctx: ConfigContext):
    ctx.traits[Phases].task_update.append(_concluded)
    t = ctx.traits[BazelTrait]
    t.extra_flags.append("--scenario={scenario}")
    t.build_end.append(lambda ctx, code: print("build_end=%d phase=%s" % (code, ctx.task.current_phase().name)))
"#
            ),
        )
        .expect("config.axl");
        let state = dir.path().join("state");
        std::fs::create_dir_all(state.join("tmp")).expect("state");
        if held {
            std::fs::write(state.join("hold"), "").expect("hold");
        }
        let cli = Cli::spawn(
            common::aspect_command()
                .args(
                    match verb {
                        "gazelle" => vec![verb],
                        "run" => vec![verb, "//:t"],
                        _ => vec![verb, "//..."],
                    }
                    .into_iter()
                    .chain(watch.then_some("--watch")),
                )
                .current_dir(&ws)
                .env_clear()
                .envs(base_env())
                .env("BAZEL_REAL", basil_bin())
                .env("BASIL_ARGV_LOG", state.join("argv.log"))
                .env("BASIL_FAILED_ONCE", state.join("failed"))
                .env("BASIL_HOLD_INFO", state.join("hold"))
                .env("ASPECT_HISTORY_DIR", state.join("history"))
                .env("ASPECT_CREDENTIALS_FILE", state.join("credentials.json"))
                .env("HOME", state.join("home"))
                .env("TMPDIR", state.join("tmp"))
                .env("DO_NOT_TRACK", "1")
                .envs(env.iter().copied())
                .stdin(Stdio::null())
                .stdout(Stdio::null()),
        );
        Self { cli, dir }
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn workspace(&self) -> PathBuf {
        self.dir.path().join("ws")
    }

    /// Read stderr until `n` runs have concluded, returning what this call
    /// read.
    fn wait_for_runs(&mut self, n: usize) -> String {
        self.cli.wait_until(&format!("run {n}"), |stderr| {
            stderr.matches("concluded ").count() >= n
        })
    }

    /// Wait until every run has concluded and none has started for
    /// [`QUIET`], a run starting with its `Rebuild`/`Retest` heading or its
    /// basil invocation, whichever comes first. A busy fseventsd can report
    /// a change seconds late, and report one edit twice, its file and its
    /// directory seconds apart, and each report that comes alone runs the
    /// command again; a test that counts runs settles before each edit it
    /// counts them for.
    fn settle(&mut self) {
        let state = self.state();
        let started = |stderr: &str| {
            let headings =
                stderr.matches("▸ Rebuild ").count() + stderr.matches("▸ Retest ").count();
            (headings + 1).max(invocations(&state).len())
        };
        let mut seen = started(&self.cli.stderr);
        let mut quiet_since = Instant::now();
        self.cli
            .wait_until("no run starting for a while", |stderr| {
                let now = started(stderr);
                if now != seen {
                    seen = now;
                    quiet_since = Instant::now();
                }
                quiet_since.elapsed() >= QUIET && stderr.matches("concluded ").count() >= now
            });
    }

    /// Write `path` until one more run has concluded, writing it again every
    /// [`REWRITE_AFTER`] while none comes, as a busy fseventsd can lose a report
    /// or hold it back for minutes. Returns how many times it wrote `path`.
    fn edit_until_next_run(&mut self, path: &Path) -> usize {
        let n = self.cli.stderr.matches("concluded ").count() + 1;
        let mut written: Option<Instant> = None;
        let mut edits = 0;
        self.cli
            .wait_until(&format!("run {n} for {}", path.display()), |stderr| {
                if stderr.matches("concluded ").count() >= n {
                    return true;
                }
                if written.is_none_or(|t| t.elapsed() >= REWRITE_AFTER) {
                    edits += 1;
                    std::fs::write(path, edits.to_string()).expect("editing");
                    written = Some(Instant::now());
                }
                false
            });
        if edits > 1 {
            eprintln!("{} took {edits} writes to run again", path.display());
        }
        edits
    }

    /// Change a workspace source, as an editor save does.
    fn edit(&self, content: &str) {
        std::fs::write(self.workspace().join("src.txt"), content).expect("editing src.txt");
    }

    /// Change the workspace's `.bazelrc`, which the session read as it started.
    fn edit_rc(&self, content: &str) {
        std::fs::write(self.workspace().join(".bazelrc"), content).expect("editing .bazelrc");
    }

    /// Make every later `bazel info` hang until Ctrl-C, as one waiting on a
    /// server lock does.
    fn hold_bazel_start(&self) {
        std::fs::write(self.state().join("hold"), "").expect("hold");
    }

    /// Wait until basil has logged `n` build or test invocations.
    fn wait_for_bazel(&mut self, n: usize) {
        let state = self.state();
        self.cli.wait_until(&format!("Bazel build {n}"), |_| {
            invocations(&state).len() >= n
        });
    }

    /// Wait until a run is held in `bazel info` (see `hold_bazel_start`).
    fn wait_until_held(&mut self) {
        let held = self.state().join("hold.held");
        self.cli
            .wait_until("a run held in `bazel info`", |_| held.exists());
    }

    /// Ctrl-C, then the rest of stderr and the exit status.
    fn interrupt(self) -> (ExitStatus, String, Vec<String>) {
        let (status, stderr, runs, _dir) = self.interrupt_keeping_state();
        (status, stderr, runs)
    }

    /// `interrupt`, handing back the session's folder, which dropping the
    /// session removes, for a test that reads what it left (its history).
    fn interrupt_keeping_state(mut self) -> (ExitStatus, String, Vec<String>, tempfile::TempDir) {
        self.cli.signal(libc::SIGINT);
        let (status, stderr) = self.cli.finish();
        let runs = invocations(&self.state());
        (status, stderr, runs, self.dir)
    }

    /// The rest of stderr and the exit status, once the session ends.
    fn finish(mut self) -> (ExitStatus, String, Vec<String>) {
        let (status, stderr) = self.cli.finish();
        (status, stderr, invocations(&self.state()))
    }
}

/// The command lines of the Bazel build and test invocations basil logged.
fn invocations(state: &Path) -> Vec<String> {
    std::fs::read_to_string(state.join("argv.log"))
        .unwrap_or_default()
        .lines()
        .filter(|l| l.split_whitespace().any(|a| a == "build" || a == "test"))
        .map(str::to_owned)
        .collect()
}

/// The phase each run's `build_end` hook read, in order.
fn phases(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .filter_map(|l| l.split("build_end=").nth(1))
        .filter_map(|l| l.split("phase=").nth(1))
        .map(|p| p.trim().to_owned())
        .collect()
}

/// One run at the start, one more per change, and Ctrl-C ends the session
/// with exit 0, for both tasks.
#[test]
fn each_change_runs_the_command_again_until_ctrl_c() {
    for verb in ["build", "test"] {
        let mut session = Session::start(verb, "success");
        session.wait_for_runs(1);
        session.edit("1");
        session.wait_for_runs(2);
        session.edit("2");
        session.wait_for_runs(3);
        let (status, stderr, runs) = session.interrupt();
        assert_eq!(status.code(), Some(0), "{verb}: {stderr}");
        assert_eq!(
            runs.len(),
            3,
            "{verb}: a run per change:\n{runs:#?}\n{stderr}"
        );
        let rerun = if verb == "test" { "retest" } else { "rebuild" };
        assert_eq!(
            phases(&stderr),
            [verb.to_owned(), format!("{rerun}_1"), format!("{rerun}_2")],
            "{verb}: a phase per run:\n{stderr}"
        );
        assert!(
            runs.iter().all(|l| l.split_whitespace().any(|a| a == verb)),
            "{verb}: every run is a `{verb}`:\n{runs:#?}"
        );
        let pointer = "INFO: Full logs and results: aspect history info ";
        assert_eq!(
            stderr.matches(pointer).count(),
            1,
            "{verb}: where the session is kept, once, not after each run:\n{stderr}"
        );
        let last_run = stderr.rfind("build_end=").expect("a run");
        assert!(
            stderr.find(pointer) > Some(last_run),
            "{verb}: as the session ends, after the last run:\n{stderr}"
        );
    }
}

/// Make a local repository `lib` in `outside`, holding a `data.txt`,
/// linked as Bazel links one in an output base there,
/// `user_root/output_base`. Returns the repository, the output base and its
/// execroot, for `BASIL_LOCAL_EXEC_ROOT`.
fn link_local_repository(outside: &Path) -> (PathBuf, PathBuf, String) {
    let repository = outside.join("lib");
    let output_base = outside.join("user_root").join("output_base");
    std::fs::create_dir_all(&repository).expect("repository");
    std::fs::write(repository.join("data.txt"), "0").expect("data.txt");
    std::fs::create_dir_all(output_base.join("external")).expect("external");
    std::os::unix::fs::symlink(&repository, output_base.join("external").join("lib+"))
        .expect("link");
    let exec_root = output_base.join("execroot").join("_main");
    let exec_root = exec_root.to_str().expect("utf-8 path").to_owned();
    (repository, output_base, exec_root)
}

/// A local repository outside the workspace, linked in the output base
/// the first build reports as Bazel links one, is watched: an edit in it
/// runs the command again, for both tasks. Once a build re-points the link
/// at another directory, as a changed `local_path_override` path does, an
/// edit there runs it again and one in the old directory does not.
///
/// The session settles before each edit (`Session::settle`), and each edit
/// that should run it is written again until it does
/// (`Session::edit_until_next_run`). Every edit rewrites a file that is
/// there before its watch starts, so on APFS it is reported once, for the
/// file alone, and the edit in the new directory makes at most one run per
/// write. The edit in the old directory comes last, with nothing else
/// pending: a report of it more than `QUIET` late goes unseen, and a report
/// of an earlier edit that late fails the check.
#[test]
fn an_edit_in_a_local_repository_runs_the_command_again() {
    for verb in ["build", "test"] {
        let outside = tempfile::tempdir().expect("temp dir");
        let (repository, output_base, exec_root) = link_local_repository(outside.path());
        let mut session = Session::start_with(
            verb,
            "success",
            &[("BASIL_LOCAL_EXEC_ROOT", &exec_root)],
            false,
            true,
        );
        session.wait_for_runs(1);
        session.settle();
        session.edit_until_next_run(&repository.join("data.txt"));
        session.settle();

        // The next build links it to another directory.
        let moved = outside.path().join("lib2");
        std::fs::create_dir_all(&moved).expect("moved repository");
        std::fs::write(moved.join("data.txt"), "0").expect("data.txt");
        let link = output_base.join("external").join("lib+");
        std::fs::remove_file(&link).expect("unlink");
        std::os::unix::fs::symlink(&moved, &link).expect("re-link");
        session.edit_until_next_run(&session.workspace().join("src.txt"));
        session.settle();
        let runs = invocations(&session.state()).len();
        let writes = session.edit_until_next_run(&moved.join("data.txt"));
        session.settle();
        let after_moved = invocations(&session.state()).len();
        assert!(
            after_moved - runs <= writes,
            "{verb}: no more runs than writes to the new directory:\n{}",
            session.cli.stderr
        );
        std::fs::write(repository.join("data.txt"), "left").expect("editing data.txt");
        std::thread::sleep(QUIET);
        let (status, stderr, all) = session.interrupt();
        assert_eq!(status.code(), Some(0), "{verb}: {stderr}");
        assert_eq!(
            all.len(),
            after_moved,
            "{verb}: no run for the directory the link left:\n{all:#?}\n{stderr}"
        );
    }
}

/// `gazelle --watch` writes BUILD files for the workspace alone, so an
/// edit in a local repository its builds use does not run it again.
#[test]
fn gazelle_does_not_watch_local_repositories() {
    let outside = tempfile::tempdir().expect("temp dir");
    let (repository, _output_base, exec_root) = link_local_repository(outside.path());
    let mut session = Session::start_with(
        "gazelle",
        "success",
        &[("BASIL_LOCAL_EXEC_ROOT", &exec_root)],
        false,
        true,
    );
    session.wait_for_bazel(1);
    // A second run means the first has ended, when a watch on the
    // repository would have started.
    session.edit("1");
    session.wait_for_bazel(2);
    std::fs::write(repository.join("data.txt"), "1").expect("editing data.txt");
    // Longer than a batch takes to settle and a run takes to start.
    std::thread::sleep(std::time::Duration::from_secs(3));
    let (_status, stderr, runs) = session.interrupt();
    assert_eq!(
        runs.len(),
        2,
        "no run for the local repository edit:\n{runs:#?}\n{stderr}"
    );
}

/// A long session's record keeps only its newest builds, the older ones
/// summed up as dropped, and their folders go, however many runs it makes.
#[test]
fn a_long_sessions_record_keeps_its_newest_builds() {
    // The first build is dropped as the 11th starts, the 2nd having
    // proved its upload over.
    const RUNS: usize = 14;
    let mut session = Session::start("build", "success");
    session.wait_for_runs(1);
    for n in 2..=RUNS {
        session.edit(&n.to_string());
        session.wait_for_runs(n);
    }
    let history = session.state().join("history");
    let (status, stderr, runs, _kept) = session.interrupt_keeping_state();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(runs.len(), RUNS, "{stderr}");
    let entries: Vec<PathBuf> = std::fs::read_dir(&history)
        .expect("the history")
        .filter_map(|f| std::fs::read_dir(f.ok()?.path()).ok())
        .flatten()
        .filter_map(|e| Some(e.ok()?.path()))
        .filter(|e| e.join("task.json").is_file())
        .collect();
    assert_eq!(entries.len(), 1, "{entries:#?}");
    let record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(entries[0].join("task.json")).expect("task.json"))
            .expect("a record");
    let kept = record["bazel"].as_array().expect("builds").len();
    let dropped = record["dropped"]["builds"].as_u64().unwrap_or(0) as usize;
    assert!(kept <= 11, "{kept} builds kept:\n{record:#}");
    assert!(dropped > 0, "{record:#}");
    assert_eq!(kept + dropped, RUNS, "{record:#}");
    assert_eq!(record["bazel"][kept - 1]["number"], RUNS, "{record:#}");
    let folders = std::fs::read_dir(entries[0].join("bazel"))
        .expect("bazel")
        .count();
    assert!(folders <= 11, "{folders} build folders left");
}

/// A run concludes from its own results: the one after a failed run reads
/// passed, with none of the failure carried over.
#[test]
fn a_run_after_a_failure_concludes_from_its_own_results() {
    let mut session = Session::start("build", "failed_action_once");
    let first = session.wait_for_runs(1);
    assert!(
        first.contains("build_end=1"),
        "the first run fails:\n{first}"
    );
    assert!(
        first.contains("Failures (1)"),
        "and lists its failure:\n{first}"
    );
    assert!(
        !first.contains("repro_commands=0"),
        "with repro commands for it:\n{first}"
    );
    session.edit("1");
    let second = session.wait_for_runs(2);
    assert!(
        second.contains("build_end=0"),
        "the second run passes:\n{second}"
    );
    assert!(
        !second.contains("Failures") && second.contains("repro_commands=0"),
        "the second run lists no failure and no repro commands:\n{second}"
    );
    let (status, stderr, runs) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(runs.len(), 2, "{runs:#?}\n{stderr}");
}

/// Ctrl-C while a rerun is still starting Bazel ends the session like
/// Ctrl-C between runs, with the result of the run before it (here a failed one,
/// exit 2) and no traceback, for both tasks.
#[test]
fn ctrl_c_while_a_rerun_starts_bazel_ends_the_session() {
    for verb in ["build", "test"] {
        let mut session = Session::start(verb, "nonzero_exit");
        session.wait_for_runs(1);
        session.hold_bazel_start();
        session.edit("1");
        session.wait_until_held();
        let (status, stderr, _runs) = session.interrupt();
        assert_eq!(status.code(), Some(2), "{verb}: {stderr}");
        assert!(!stderr.contains("Traceback"), "{verb}: {stderr}");
    }
}

/// The surfaces of a session whose rerun Ctrl-C stopped as it started Bazel
/// close on the run before's results, not on the rerun's empty ones.
#[test]
fn a_rerun_stopped_as_it_starts_bazel_closes_on_the_run_before() {
    let mut session = Session::start("build", "failed_action_once");
    let first = session.wait_for_runs(1);
    assert!(
        !first.contains("concluded repro_commands=0"),
        "the first run fails with repro commands:\n{first}"
    );
    session.hold_bazel_start();
    session.edit("1");
    session.wait_until_held();
    let (_status, stderr, _runs) = session.interrupt();
    let repro_commands = stderr
        .lines()
        .find_map(|l| l.strip_prefix("closed repro_commands="))
        .unwrap_or_else(|| panic!("no closing update:\n{stderr}"));
    assert_ne!(repro_commands, "0", "{stderr}");
    assert!(
        stderr.lines().any(|l| l == "closed stream=finished"),
        "{stderr}"
    );
}

/// gazelle and run too: Ctrl-C while a rerun starts Bazel ends the session
/// quietly, as one between reruns, the surfaces closing on the run before's
/// results (a finished Bazel stream, not the held rerun's unstarted one).
#[test]
fn gazelle_and_run_ctrl_c_while_a_rerun_starts_bazel_ends_the_session() {
    for (verb, code) in [("gazelle", 1), ("run", 0)] {
        let mut session = Session::start(verb, "success");
        session.wait_for_bazel(1);
        session.hold_bazel_start();
        session.edit("1");
        session.wait_until_held();
        let (status, stderr, _runs) = session.interrupt();
        assert_eq!(status.code(), Some(code), "{verb}: {stderr}");
        assert!(!stderr.contains("Traceback"), "{verb}: {stderr}");
        assert!(!stderr.contains("did not start"), "{verb}: {stderr}");
        assert!(
            stderr.lines().any(|l| l == "closed stream=finished"),
            "{verb}: closes on the run before's results:\n{stderr}"
        );
    }
}

/// Ctrl-C while the first run is still starting Bazel ends the task as it
/// would without `--watch`: cancelled, with the stop's code (130), not
/// passed, with no traceback, for every `--watch` task, and so does one
/// without `--watch`.
#[test]
fn ctrl_c_while_the_first_run_starts_bazel_cancels_the_task() {
    for verb in ["build", "test", "run", "gazelle"] {
        for watch in [true, false] {
            let mut session = Session::start_with(verb, "success", &[], true, watch);
            session.wait_until_held();
            let (status, stderr, runs) = session.interrupt();
            assert_eq!(status.code(), Some(130), "{verb} watch={watch}: {stderr}");
            assert!(
                stderr
                    .lines()
                    .any(|l| l.starts_with(&format!("■ Cancelled {verb} task"))),
                "{verb} watch={watch}: the verdict:\n{stderr}"
            );
            assert!(
                !stderr.contains("Traceback"),
                "{verb} watch={watch}: {stderr}"
            );
            assert!(
                stderr.contains("did not start: the task was cancelled"),
                "{verb} watch={watch}: held as Bazel starts:\n{stderr}"
            );
            assert!(
                runs.is_empty(),
                "{verb} watch={watch}: no build:\n{runs:#?}"
            );
        }
    }
}

/// Ctrl-C after a failed run ends the session cancelled, `■ Cancelled`, with
/// the failed run's exit code, for both tasks.
#[test]
fn ctrl_c_after_a_failed_run_ends_the_session_cancelled_with_its_code() {
    for verb in ["build", "test"] {
        let mut session = Session::start(verb, "nonzero_exit");
        session.wait_for_runs(1);
        let (status, stderr, _runs) = session.interrupt();
        assert_eq!(status.code(), Some(2), "{verb}: {stderr}");
        assert!(
            stderr
                .lines()
                .any(|l| l.starts_with(&format!("■ Cancelled {verb} task (exit 2)"))),
            "{verb}: the verdict:\n{stderr}"
        );
    }
}

/// An edit to the `.bazelrc` the session read warns, once, that the session
/// keeps the flags it started with; an edit elsewhere does not warn again.
#[test]
fn an_rc_file_edit_warns_that_it_takes_a_restart() {
    let mut session = Session::start("build", "success");
    let first = session.wait_for_runs(1);
    let warning = ".bazelrc changed; this --watch session keeps the Bazel flags it read when it started. Restart it to use the change.";
    assert!(!first.contains(warning), "{first}");
    session.edit_rc("build --jobs=2\n");
    let second = session.wait_for_runs(2);
    assert!(
        second
            .lines()
            .any(|l| l.starts_with("WARNING: ") && l.ends_with(warning)),
        "the edit warns:\n{second}"
    );
    session.edit("1");
    let third = session.wait_for_runs(3);
    assert!(!third.contains(warning), "once per edit:\n{third}");
    let (status, stderr, runs) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(
        runs.iter().all(|l| !l.contains("--jobs=2")),
        "the session keeps the flags it started with:\n{runs:#?}"
    );
}

/// In CI a session would never end, so every `--watch` task refuses it
/// before setup runs or any build, whatever told it it is in CI; `CI=false`
/// or `CI=0` alone is not CI.
#[test]
fn ci_refuses_a_watch_session() {
    let cases: [(&str, (&str, &str), &str); 5] = [
        ("build", ("CI", "true"), "CI=true"),
        ("test", ("CI", "true"), "CI=true"),
        ("run", ("CI", "true"), "CI=true"),
        ("gazelle", ("CI", "true"), "CI=true"),
        ("build", ("GITHUB_ACTIONS", "true"), "github detected"),
    ];
    for (verb, env, why) in cases {
        let session = Session::start_with(verb, "success", &[env], false, true);
        let (status, stderr, runs) = session.finish();
        assert_eq!(status.code(), Some(1), "{verb} {env:?}: {stderr}");
        assert!(
            stderr.contains(&format!(
                "--watch runs until Ctrl-C and would never end in CI ({why}); drop --watch"
            )),
            "{verb} {env:?}: {stderr}"
        );
        assert!(
            !stderr.contains("Running setup"),
            "{verb} {env:?}: refused before setup:\n{stderr}"
        );
        assert!(runs.is_empty(), "{verb} {env:?}: no build:\n{runs:#?}");
    }
    for value in ["false", "0"] {
        let mut session = Session::start_with("build", "success", &[("CI", value)], false, true);
        session.wait_for_runs(1);
        let (status, stderr, _runs) = session.interrupt();
        assert_eq!(status.code(), Some(0), "CI={value} watches:\n{stderr}");
    }
}
