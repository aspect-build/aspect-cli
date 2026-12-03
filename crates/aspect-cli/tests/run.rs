//! `aspect run` builds a target for running and runs what it built, as
//! `bazel run` does: the rule's `args` ahead of the forwarded ones, its
//! environment, the runfiles tree as the working directory, and the target's
//! exit code as the task's. `aspect run --watch` runs it once the first build
//! is done, rebuilds after each settled batch of workspace changes, runs a
//! target that has exited again after a rebuild that changed it, and keeps
//! a running target through a rebuild that changed nothing it runs.
//!
//! Each case runs the task in a fresh workspace against basil's `runnable`
//! scenario, which builds `//:t` from `t.basil.json` (see basil's
//! `runnable.rs`): its executable is a copy of the workspace's `t.sh`, and
//! its runfiles hold `data.txt`. Every run of the target appends one record
//! to a log beside the workspace, so a test reads how many times it ran and
//! what it saw. A `build_end` hook prints each build's exit code and a
//! `task_update` hook each progress line. The fake's state and the CLI's own
//! files live beside the workspace, not in it, so the only change a session
//! sees is the one the test makes.

#![cfg(unix)]

mod common;

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use common::{aspect_cli, base_env, basil_bin, describe};

/// How long a build, a run, or the end of a session may take.
const WITHIN: Duration = Duration::from_secs(120);

/// A target that records its run and exits: what it saw, one
/// tab-separated `key=value` per field.
const RECORDING_TARGET: &str = r#"#!/bin/sh
printf 'version=1\tpid=%s\targs=%s\tpwd=%s\tdata=%s\trule_env=%s\tworkspace=%s\tworking=%s\n' \
  "$$" "$*" "$PWD" "$(cat "$RUNFILES_DIR/_main/data.txt")" "$RULE_ENV" \
  "$BUILD_WORKSPACE_DIRECTORY" "$BUILD_WORKING_DIRECTORY" >> "$RUN_LOG"
"#;

/// `t.basil.json` for `RECORDING_TARGET`.
const RULE: &str = r#"{"executable": "t.sh", "data": ["data.txt"], "args": ["--from-rule"], "env": {"RULE_ENV": "set"}}"#;

/// A workspace whose `//:t` runs `script`, with the state basil and the CLI
/// keep beside it.
struct Workspace {
    dir: tempfile::TempDir,
}

impl Workspace {
    fn new(script: &str) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let this = Self { dir };
        let ws = this.root();
        std::fs::create_dir_all(ws.join(".aspect")).expect(".aspect");
        std::fs::write(ws.join("MODULE.bazel"), "").expect("MODULE.bazel");
        std::fs::write(ws.join("MODULE.aspect"), "").expect("MODULE.aspect");
        std::fs::write(
            ws.join(".aspect").join("config.axl"),
            r#"load("@aspect//traits.axl", "BazelTrait", "Phases")

def _progress(ctx, update):
    if update.kind == "bazel_results" and update.progress.body:
        print("progress=%s" % update.progress.body)

def config(ctx: ConfigContext):
    ctx.traits[Phases].task_update.append(_progress)
    t = ctx.traits[BazelTrait]
    t.extra_flags.append("--scenario=runnable")
    t.build_end.append(lambda ctx, code: print("build_end=%d" % code))
"#,
        )
        .expect("config.axl");
        this.write("t.sh", script);
        this.write("t.basil.json", RULE);
        this.write("data.txt", "data 1");
        this.write("other.txt", "other 1");
        std::fs::create_dir_all(this.state().join("tmp")).expect("state");
        this
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("ws")
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    /// Write a workspace file, as an editor save does.
    fn write(&self, name: &str, content: &str) {
        std::fs::write(self.root().join(name), content)
            .unwrap_or_else(|e| panic!("writing {name}: {e}"));
    }

    /// Start `aspect <args>` in the workspace.
    fn start(self, args: &[&str]) -> Session {
        let state = self.state();
        let mut child = Command::new(aspect_cli())
            .args(args)
            .current_dir(self.root())
            .env_clear()
            .envs(base_env())
            .env("BAZEL_REAL", basil_bin())
            .env("BASIL_ARGV_LOG", state.join("argv.log"))
            .env("BASIL_OUTPUT_BASE", state.join("output_base"))
            .env("ASPECT_HISTORY_DIR", state.join("history"))
            .env("ASPECT_CREDENTIALS_FILE", state.join("credentials.json"))
            .env("HOME", state.join("home"))
            .env("TMPDIR", state.join("tmp"))
            .env("DO_NOT_TRACK", "1")
            .env("RUN_LOG", state.join("runs.log"))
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
        Session {
            ws: Some(self),
            child,
            lines,
            stderr: String::new(),
        }
    }
}

/// The CLI running in a workspace, and its stderr so far.
struct Session {
    /// Handed back when the session ends.
    ws: Option<Workspace>,
    child: Child,
    lines: Receiver<String>,
    stderr: String,
}

impl Session {
    fn ws(&self) -> &Workspace {
        self.ws.as_ref().expect("a running session's workspace")
    }

    /// Read stderr until `done` holds of the session, failing after `WITHIN`.
    fn wait_until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let started = Instant::now();
        while !done(self) {
            if started.elapsed() > WITHIN {
                self.give_up(&format!("{what}: not within {WITHIN:?}"));
            }
            while let Ok(line) = self.lines.try_recv() {
                self.stderr.push_str(&line);
            }
            if matches!(self.child.try_wait(), Ok(Some(_))) && !done(self) {
                self.give_up(&format!("{what}: the session ended first"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Wait until the target has run `n` times; its records.
    fn wait_for_runs(&mut self, n: usize) -> Vec<HashMap<String, String>> {
        self.wait_until(&format!("run {n} of the target"), |s| {
            runs(&s.ws().state()).len() >= n
        });
        runs(&self.ws().state())
    }

    /// Ctrl-C, then the rest of stderr and the exit status.
    fn interrupt(self) -> (ExitStatus, String, Workspace) {
        let rc = unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGINT) };
        assert_eq!(rc, 0, "signalling aspect-cli");
        self.finish()
    }

    /// The rest of stderr and the exit status, once the CLI ends.
    fn finish(mut self) -> (ExitStatus, String, Workspace) {
        let started = Instant::now();
        loop {
            match self
                .lines
                .recv_timeout(WITHIN.saturating_sub(started.elapsed()))
            {
                Ok(line) => self.stderr.push_str(&line),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    self.give_up(&format!("the CLI did not end within {WITHIN:?}"))
                }
            }
        }
        let status = self.child.wait().expect("reaping aspect-cli");
        let ws = self.ws.take().expect("the session's workspace");
        (status, std::mem::take(&mut self.stderr), ws)
    }

    /// Say what the CLI and its children were doing, kill them, and fail.
    fn give_up(&mut self, why: &str) -> ! {
        let doing = describe(self.child.id());
        self.kill();
        panic!("{why}:\n{}\n{doing}", self.stderr);
    }

    fn kill(&mut self) {
        for p in common::descendants(self.child.id()).into_iter().rev() {
            unsafe { libc::kill(p as libc::pid_t, libc::SIGKILL) };
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Session {
    /// Kill a session a failed assertion left running, and its children.
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            self.kill();
        }
    }
}

impl Workspace {
    /// The build invocations basil logged.
    fn builds(&self) -> usize {
        std::fs::read_to_string(self.state().join("argv.log"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.split_whitespace().any(|a| a == "build"))
            .count()
    }
}

/// Each run's record, in order.
fn runs(state: &Path) -> Vec<HashMap<String, String>> {
    std::fs::read_to_string(state.join("runs.log"))
        .unwrap_or_default()
        .lines()
        .map(|line| {
            line.split('\t')
                .filter_map(|field| field.split_once('='))
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect()
        })
        .collect()
}

fn canonical(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    std::fs::canonicalize(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// The target runs once, as `bazel run` runs it: the rule's `args` ahead of
/// the forwarded ones, the rule's environment, `BUILD_WORKSPACE_DIRECTORY`
/// and `BUILD_WORKING_DIRECTORY`, and the runfiles tree, holding its data,
/// as the working directory.
#[test]
fn run_runs_the_built_target_as_bazel_run_does() {
    let ws = Workspace::new(RECORDING_TARGET);
    let root = canonical(ws.root());
    let (status, stderr, ws) = ws.start(&["run", "//:t", "--", "a", "b c"]).finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("Ran //:t"), "{stderr}");
    let runs = runs(&ws.state());
    assert_eq!(runs.len(), 1, "{runs:#?}");
    let run = &runs[0];
    assert_eq!(run["args"], "--from-rule a b c");
    assert_eq!(run["rule_env"], "set");
    assert_eq!(run["data"], "data 1");
    assert_eq!(canonical(&run["workspace"]), root);
    assert_eq!(canonical(&run["working"]), root);
    assert!(
        run["pwd"].ends_with("/bazel-out/basil-fastbuild/bin/t.runfiles/_main"),
        "the runfiles tree is the working directory: {run:#?}"
    );
}

/// A target that fails ends the task with its exit code.
#[test]
fn run_ends_with_the_targets_exit_code() {
    let ws = Workspace::new(&format!("{RECORDING_TARGET}exit 3\n"));
    let (status, stderr, ws) = ws.start(&["run", "//:t"]).finish();
    assert_eq!(status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("//:t exited 3"), "{stderr}");
    assert_eq!(runs(&ws.state()).len(), 1);
}

/// A target that does not build is not run.
#[test]
fn run_of_a_target_that_does_not_build_runs_nothing() {
    let ws = Workspace::new(RECORDING_TARGET);
    std::fs::remove_file(ws.root().join("t.sh")).expect("removing t.sh");
    let (status, stderr, ws) = ws.start(&["run", "//:t"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("missing input file 't.sh'"), "{stderr}");
    assert!(runs(&ws.state()).is_empty());
}

/// A target that exits runs once when the first build is done, and again,
/// with the new build, after an edit to its source, and Ctrl-C ends the
/// session.
#[test]
fn run_watch_runs_an_exited_target_again_after_an_edit_to_its_source() {
    let mut session = Workspace::new(RECORDING_TARGET).start(&["run", "//:t", "--watch"]);
    let first = session.wait_for_runs(1);
    assert_eq!(first[0]["version"], "1");
    session
        .ws()
        .write("t.sh", &RECORDING_TARGET.replace("version=1", "version=2"));
    let second = session.wait_for_runs(2);
    assert_eq!(second[1]["version"], "2", "runs the rebuilt target");
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(ws.builds(), 2, "{stderr}");
    assert_eq!(runs(&ws.state()).len(), 2, "{stderr}");
}

/// An edit to a data file in the target's runfiles runs it again, and it
/// reads the new content through its runfiles.
#[test]
fn run_watch_runs_an_exited_target_again_after_an_edit_to_its_data() {
    let mut session = Workspace::new(RECORDING_TARGET).start(&["run", "//:t", "--watch"]);
    session.wait_for_runs(1);
    session.ws().write("data.txt", "data 2");
    let runs = session.wait_for_runs(2);
    assert_eq!(runs[1]["data"], "data 2");
    let (status, stderr, _ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
}

/// A rebuild that fails runs nothing, and the build that fixes it runs the
/// target again.
#[test]
fn run_watch_runs_nothing_after_a_failed_rebuild_until_a_fixed_one() {
    let mut session = Workspace::new(RECORDING_TARGET).start(&["run", "//:t", "--watch"]);
    session.wait_for_runs(1);
    session
        .ws()
        .write("t.basil.json", &RULE.replace("t.sh", "missing.sh"));
    session.wait_until("the failed rebuild", |s| s.stderr.contains("build_end=1"));
    assert_eq!(runs(&session.ws().state()).len(), 1, "{}", session.stderr);
    session.ws().write("t.basil.json", RULE);
    session.wait_for_runs(2);
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(ws.builds(), 3, "{stderr}");
}

/// A target still running is kept through a rebuild that changed nothing it
/// runs: an edit to a file outside its runfiles rebuilds and reports it
/// unchanged. The test then stops the target itself, so the session ends as
/// one whose target has exited.
#[test]
fn run_watch_keeps_a_running_target_through_an_unrelated_edit() {
    let script = format!("{RECORDING_TARGET}exec sleep 600\n");
    let mut session = Workspace::new(&script).start(&["run", "//:t", "--watch"]);
    let first = session.wait_for_runs(1);
    let pid: libc::pid_t = first[0]["pid"].parse().expect("pid");
    session.ws().write("other.txt", "other 2");
    session.wait_until("the rebuild's verdict", |s| {
        s.stderr.contains("progress=//:t unchanged")
    });
    assert_eq!(session.ws().builds(), 2, "{}", session.stderr);
    assert_eq!(runs(&session.ws().state()).len(), 1, "{}", session.stderr);
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "the target still runs");

    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    session.wait_until("the target's exit", |s| {
        s.stderr.contains("progress=//:t exited with code")
    });
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(runs(&ws.state()).len(), 1, "{stderr}");
}
