//! `build --watch` and `test --watch` run the Bazel command again after each
//! settled batch of workspace changes, each run concluded from its own
//! results, until Ctrl-C ends the session with exit 0.
//!
//! Each case runs the task in a fresh workspace against the `basil` fake.
//! `BASIL_ARGV_LOG` records the command line of each Bazel invocation. A
//! `build_end` hook prints each run's exit code and phase, and a
//! `task_update` hook marks each run's conclusion with its repro commands.
//! The fake's state and the CLI's own files live beside the workspace, not in
//! it, so the only change the session sees is the one the test makes.

#![cfg(unix)]

mod common;

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use common::{aspect_cli, base_env, basil_bin, describe};

/// How long one run, or the session's end after Ctrl-C, may take.
const WITHIN: Duration = Duration::from_secs(120);

/// A watch session: the CLI, its stderr so far, and the dirs it runs in.
struct Session {
    dir: tempfile::TempDir,
    child: Child,
    lines: Receiver<String>,
    stderr: String,
}

impl Session {
    /// Start `aspect <verb> //... --watch` in a fresh workspace whose builds
    /// run basil's `scenario`.
    fn start(verb: &str, scenario: &str) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join(".aspect")).expect(".aspect");
        std::fs::write(ws.join("MODULE.bazel"), "").expect("MODULE.bazel");
        std::fs::write(ws.join("MODULE.aspect"), "").expect("MODULE.aspect");
        std::fs::write(ws.join("src.txt"), "0").expect("src.txt");
        std::fs::write(
            ws.join(".aspect").join("config.axl"),
            format!(
                r#"load("@aspect//traits.axl", "BazelTrait", "Phases")

def _concluded(ctx, update):
    if update.kind == "bazel_results" and update.status in ("passed", "warning", "failed") and not update.final:
        print("concluded repro_commands=%d" % len(update.data["repro_commands"]))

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
        let mut child = Command::new(aspect_cli())
            .args([verb, "//...", "--watch"])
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
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn aspect-cli");
        let mut pipe = BufReader::new(child.stderr.take().expect("piped stderr"));
        let (send, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            while matches!(pipe.read_line(&mut line), Ok(n) if n > 0) {
                if send.send(std::mem::take(&mut line)).is_err() {
                    break;
                }
            }
        });
        Self {
            dir,
            child,
            lines,
            stderr: String::new(),
        }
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
        let from = self.stderr.len();
        let started = Instant::now();
        while self.stderr.matches("concluded ").count() < n {
            match self
                .lines
                .recv_timeout(WITHIN.saturating_sub(started.elapsed()))
            {
                Ok(line) => self.stderr.push_str(&line),
                Err(RecvTimeoutError::Disconnected) => {
                    self.give_up(&format!("the session ended before run {n}"))
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.give_up(&format!("run {n} did not end within {WITHIN:?}"))
                }
            }
        }
        self.stderr[from..].to_owned()
    }

    /// Change a workspace source, as an editor save does.
    fn edit(&self, content: &str) {
        std::fs::write(self.workspace().join("src.txt"), content).expect("editing src.txt");
    }

    /// Make every later `bazel info` hang until Ctrl-C, as one waiting on a
    /// server lock does.
    fn hold_bazel_start(&self) {
        std::fs::write(self.state().join("hold"), "").expect("hold");
    }

    /// Wait until a run is held in `bazel info` (see `hold_bazel_start`).
    fn wait_until_held(&mut self) {
        let held = self.state().join("hold.held");
        let started = Instant::now();
        while !held.exists() {
            if started.elapsed() > WITHIN {
                self.give_up(&format!("no run reached `bazel info` within {WITHIN:?}"));
            }
            while let Ok(line) = self.lines.try_recv() {
                self.stderr.push_str(&line);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Ctrl-C, then the rest of stderr and the exit status.
    fn interrupt(mut self) -> (ExitStatus, String, Vec<String>) {
        let rc = unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGINT) };
        assert_eq!(rc, 0, "signalling aspect-cli");
        let started = Instant::now();
        loop {
            match self
                .lines
                .recv_timeout(WITHIN.saturating_sub(started.elapsed()))
            {
                Ok(line) => self.stderr.push_str(&line),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    self.give_up(&format!("Ctrl-C did not end the session within {WITHIN:?}"))
                }
            }
        }
        let status = self.child.wait().expect("reaping aspect-cli");
        let runs = invocations(&self.state());
        (status, std::mem::take(&mut self.stderr), runs)
    }

    /// Say what the CLI and its children were doing, kill them, and fail.
    fn give_up(&mut self, why: &str) -> ! {
        let doing = describe(self.child.id());
        for p in common::descendants(self.child.id()).into_iter().rev() {
            unsafe { libc::kill(p as libc::pid_t, libc::SIGKILL) };
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        panic!("{why}:\n{}\n{doing}", self.stderr);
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
        let pointer = "INFO: Full logs and results: aspect history show ";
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

/// Ctrl-C while a run is still starting Bazel ends the session like Ctrl-C
/// between runs, with exit 0 and no traceback, for both tasks.
#[test]
fn ctrl_c_while_a_run_starts_bazel_ends_the_session() {
    for verb in ["build", "test"] {
        let mut session = Session::start(verb, "success");
        session.wait_for_runs(1);
        session.hold_bazel_start();
        session.edit("1");
        session.wait_until_held();
        let (status, stderr, _runs) = session.interrupt();
        assert_eq!(status.code(), Some(0), "{verb}: {stderr}");
        assert!(!stderr.contains("Traceback"), "{verb}: {stderr}");
    }
}
