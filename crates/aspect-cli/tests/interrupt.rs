//! Ctrl+C and SIGTERM reach the AXL task as cancellation, not as a force
//! exit: the task ends with the conventional code, its post-task hooks and
//! `ctx.defer` callbacks run, and every child it spawned is stopped. A second
//! signal is the backstop that ends the process whatever the task does. A
//! process the task starts after the signal and leaves running is stopped
//! as the CLI exits, after cleanup the task waits on has run to its end.
//!
//! Each test starts the real CLI on a fixture task that announces itself on
//! stderr once its child is running, sends the signal to the CLI process
//! alone (a CI cancel), or to its whole process group as a terminal does
//! where the test says so, and reads what the task printed on the way out.
//!
//! A process a signal ends (SIGKILLed, or crashed), a Bazel client or a
//! tool a task runs, has no exit code; the built-in tasks end with the code
//! a shell reports for it, 128 + the signal, and never retry a Bazel client
//! that way. (Ctrl-C itself the Bazel client handles: it exits 8.)
//!
//! The task history records a build Ctrl+C stops as interrupted, as it does
//! one whose Bazel client a SIGINT reached on its own (exit 8, with no build
//! event to say so), and one whose Bazel server is lost mid-build, its event
//! stream ending without a BuildFinished, as a disconnect.
//!
//! A stop before the task begins (while the CLI loads its AXL files, runs
//! a config or a feature) ends the run at once, its task never run, and the
//! history keeps it as a stopped run, naming the start-up stage it came in.
//!
//! The verdict reads `Cancelled` for a run that failed, whatever its exit
//! code, after a cancel that came before its last terminal status update
//! went out (or before its body ended, if none did or a status surface was
//! still open); `Failed` for one that failed with no cancel, exit 130
//! included, by an error, or was cancelled only afterwards; and `Passed` for
//! a cancelled run that exits 0. The task history, the post-task hooks'
//! conclusion and the status surfaces agree.

#![cfg(unix)]

mod common;

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

use axl_runtime::engine::task_record;
use common::{base_env, basil_bin, describe};

/// How long a fixture may take to say it is ready: past a minute under a
/// whole-repo `bazel test` on a laptop, where every CLI of a binary stalled
/// at once and then went on.
const READY_WITHIN: Duration = Duration::from_secs(120);

/// How long a fixture may take to end once signalled.
const END_WITHIN: Duration = Duration::from_secs(60);

/// Kill `pid` and everything under it, the children first, as a test that
/// gives up on a run leaves nothing behind.
fn kill_tree(pid: u32) {
    for p in common::descendants(pid).into_iter().rev() {
        unsafe { libc::kill(p as libc::pid_t, libc::SIGKILL) };
    }
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
}

/// A fixture task running in a scratch workspace.
struct Run {
    dir: tempfile::TempDir,
    child: Child,
    /// Stderr's lines, read on a thread, so a wait for one has a deadline.
    stderr: Receiver<String>,
    /// What stderr showed before `finish`: through `ready`, and anything a
    /// [`Run::wait_for`] read.
    seen: String,
}

impl Run {
    /// Start `task` from `source` and wait for its `ready` line. The line may
    /// carry `pid=<n>`, the child the task spawned.
    fn start(source: &str, task: &str) -> Self {
        Self::launch(source, task, Stdio::null(), false, false)
    }

    /// [`Run::start`] with basil as Bazel and the temp dir the run's own
    /// `tmp` ([`Run::temp_consoles`]).
    fn start_building(source: &str, task: &str) -> Self {
        Self::launch(source, task, Stdio::null(), false, true)
    }

    /// As [`Run::start`], with SIGHUP inherited ignored, as `nohup` starts a
    /// program.
    fn start_ignoring_hangup(source: &str, task: &str) -> Self {
        Self::launch(source, task, Stdio::null(), true, false)
    }

    /// [`Run::start`] with stdin an open pipe nothing ever writes to.
    fn start_with_stdin(source: &str, task: &str) -> Self {
        Self::launch(source, task, Stdio::piped(), false, false)
    }

    fn launch(source: &str, task: &str, stdin: Stdio, ignore_hangup: bool, building: bool) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
        let aspect = dir.path().join(".aspect");
        std::fs::create_dir(&aspect).expect(".aspect");
        std::fs::write(aspect.join("fixture.axl"), source).expect("fixture");
        let mut command = common::aspect_command();
        if ignore_hangup {
            use std::os::unix::process::CommandExt;
            // SAFETY: signal is async-signal-safe.
            unsafe {
                command.pre_exec(|| {
                    libc::signal(libc::SIGHUP, libc::SIG_IGN);
                    Ok(())
                });
            }
        }
        command
            .arg(task)
            .current_dir(dir.path())
            .env_clear()
            .envs(base_env());
        if building {
            std::fs::create_dir(dir.path().join("tmp")).expect("tmp");
            command
                .env("BAZEL_REAL", basil_bin())
                .env("TMPDIR", dir.path().join("tmp"));
        }
        let mut child = command
            .env(
                "ASPECT_CREDENTIALS_FILE",
                dir.path().join("credentials.json"),
            )
            .env("DO_NOT_TRACK", "1")
            .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
            .stdin(stdin)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn aspect-cli");
        let stderr = read_lines(child.stderr.take().expect("piped stderr"));
        let mut seen = String::new();
        match read_until(&stderr, &mut seen, "ready", Instant::now() + READY_WITHIN) {
            Ok(_) => {}
            Err(RecvTimeoutError::Disconnected) => panic!("the fixture exited early:\n{seen}"),
            Err(RecvTimeoutError::Timeout) => {
                let doing = describe(child.id());
                kill_tree(child.id());
                let _ = child.wait();
                panic!("the fixture never became ready in {READY_WITHIN:?}:\n{seen}\n{doing}");
            }
        }
        Self {
            dir,
            child,
            stderr,
            seen,
        }
    }

    /// The pid the `ready` line announced.
    fn announced_pid(&self) -> i32 {
        let line = self
            .seen
            .lines()
            .find(|l| l.contains("ready"))
            .expect("a ready line");
        let pid = line.split("pid=").nth(1).expect("ready line carries pid=");
        pid.trim().parse().expect("a numeric pid")
    }

    fn signal(&self, signal: libc::c_int) {
        let rc = unsafe { libc::kill(self.child.id() as libc::pid_t, signal) };
        assert_eq!(rc, 0, "signalling aspect-cli");
    }

    /// Wait for a stderr line containing `text`, within [`END_WITHIN`]
    /// ([`read_until`]; lines already read count too). The CLI's `stopping`
    /// line says it saw a stop, so a second one sent after it cannot merge
    /// with the first.
    fn wait_for(&mut self, text: &str) {
        if let Err(e) = read_until(
            &self.stderr,
            &mut self.seen,
            text,
            Instant::now() + END_WITHIN,
        ) {
            self.give_up(&format!("(no {text:?} line: {e})\n"));
        }
    }

    /// Read the rest of stderr and reap the CLI, within [`END_WITHIN`]: past
    /// it, say what the CLI and its children were doing, kill them, and fail.
    fn finish(mut self) -> (ExitStatus, String) {
        self.drain()
    }

    /// [`Run::finish`], with the temp console folders the run left in its
    /// own temp dir ([`Run::start_building`]).
    fn finish_with_temp_consoles(mut self) -> (ExitStatus, String, Vec<String>) {
        let (status, stderr) = self.drain();
        let left = std::fs::read_dir(self.dir.path().join("tmp"))
            .expect("the run's tmp")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("aspect-console-"))
            .collect();
        (status, stderr, left)
    }

    /// [`Run::finish`], with the record the task history kept of the run.
    fn finish_recorded(mut self) -> (ExitStatus, String, task_record::TaskRecord) {
        let (status, stderr) = self.drain();
        let record = the_record(self.dir.path());
        (status, stderr, record)
    }

    fn drain(&mut self) -> (ExitStatus, String) {
        let deadline = Instant::now() + END_WITHIN;
        let mut rest = String::new();
        loop {
            match self
                .stderr
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(line) => {
                    rest.push_str(&line);
                    rest.push('\n');
                }
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => self.give_up(&rest),
            }
        }
        loop {
            if let Some(status) = self.child.try_wait().expect("waiting for aspect-cli") {
                return (status, format!("{}{rest}", self.seen));
            }
            if Instant::now() >= deadline {
                self.give_up(&rest);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn give_up(&mut self, rest: &str) -> ! {
        let doing = describe(self.child.id());
        kill_tree(self.child.id());
        let _ = self.child.wait();
        panic!(
            "the run did not end in {END_WITHIN:?}:\n{}{rest}\n{doing}",
            self.seen
        );
    }
}

/// Read `pipe`'s lines on a thread of its own, so every wait for one has a
/// deadline.
fn read_lines(pipe: impl std::io::Read + Send + 'static) -> Receiver<String> {
    let (tx, lines) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    lines
}

/// The first line containing `text`: one already in `seen`, else the first
/// `lines` brings by `deadline`, each line read added to `seen`.
fn read_until(
    lines: &Receiver<String>,
    seen: &mut String,
    text: &str,
    deadline: Instant,
) -> Result<String, RecvTimeoutError> {
    if let Some(line) = seen.lines().find(|l| l.contains(text)) {
        return Ok(line.to_owned());
    }
    loop {
        let line = lines.recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
        seen.push_str(&line);
        seen.push('\n');
        if line.contains(text) {
            return Ok(line);
        }
    }
}

fn alive(pid: i32) -> bool {
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Wait up to `timeout` for `pid` to go away.
fn wait_gone(pid: i32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while alive(pid) {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// A task waiting on a shell, with a post-task hook and a defer that each
/// leave a line on stderr. The shell says `ready` once its traps are set,
/// so no stop comes before them. It takes SIGINT, says so, and exits 130;
/// it ignores SIGTERM, so the stop sequence's SIGTERM rung, should it land
/// before a loaded machine has run the shell, cannot end it first. It waits
/// in a loop of short `sleep`s, not on a `wait`, whose start a SIGINT can
/// slip past, leaving its trap to run only once the job ends. The signal
/// stops the child, the wait returns, and the task ends on its own terms,
/// with its child's code.
const WAITING: &str = r#"
def _post(ctx, outcome):
    print("post-task hook saw exit code %d" % outcome.exit_code)

def _impl(ctx):
    ctx.hooks.post_task(_post)
    ctx.defer(print, "deferred cleanup ran")
    child = ctx.std.process.command("sh").args([
        "-c",
        "trap 'echo child took INT >&2; exit 130' INT; trap '' TERM; " +
        "echo ready pid=$$ >&2; while :; do sleep 0.05; done",
    ]).spawn()
    status = child.wait()
    return status.code

waiting = task(summary = "Test fixture.", implementation = _impl)
"#;

fn assert_default_ending(stderr: &str, code: i32) {
    assert!(
        stderr.contains(&format!("post-task hook saw exit code {code}")),
        "the post-task hook did not run with the exit code:\n{stderr}"
    );
    assert!(
        stderr.contains("deferred cleanup ran"),
        "the defer did not run:\n{stderr}"
    );
    assert!(
        !stderr.contains("Traceback"),
        "a cancellation must not render a traceback:\n{stderr}"
    );
}

#[test]
fn ctrl_c_stops_the_child_and_the_task_ends_on_its_own() {
    let run = Run::start(WAITING, "waiting");
    let child_pid = run.announced_pid();
    run.signal(libc::SIGINT);
    let (status, stderr) = run.finish();
    assert_eq!(
        status.code(),
        Some(130),
        "exit code\n--- stderr ---\n{stderr}"
    );
    assert!(stderr.contains("child took INT"), "{stderr}");
    assert!(
        !stderr.contains("ERROR: interrupted"),
        "the body returned on its own:\n{stderr}"
    );
    assert_default_ending(&stderr, 130);
    assert!(
        wait_gone(child_pid, Duration::from_secs(5)),
        "the task's child outlived aspect-cli"
    );
}

/// SIGTERM to aspect-cli alone (a CI cancel): the child is still stopped
/// through its own sequence, SIGINT first, which the fixture's child takes.
#[test]
fn sigterm_stops_the_child_the_same_way() {
    let run = Run::start(WAITING, "waiting");
    let child_pid = run.announced_pid();
    run.signal(libc::SIGTERM);
    let (status, stderr) = run.finish();
    assert_eq!(
        status.code(),
        Some(130),
        "exit code\n--- stderr ---\n{stderr}"
    );
    assert!(stderr.contains("child took INT"), "{stderr}");
    assert_default_ending(&stderr, 130);
    assert!(wait_gone(child_pid, Duration::from_secs(5)));
}

/// A child stopped by job control (SIGSTOP) has not ended: a Ctrl+C still
/// runs its stop sequence, whose SIGINT ends it. Linux holds even a fatal
/// SIGINT for a stopped process until it resumes, so it is the SIGCONT
/// after the SIGINT that ends it there. The body's wait returns as the
/// child ends, inside the 5s grace of a task with a child alive, and the
/// body returns on its own with its own code, rather than being ended
/// after the 1s grace of a task with none.
#[test]
fn a_stopped_child_still_gets_the_stop_sequence() {
    const STOPPED: &str = r#"
def _impl(ctx):
    child = ctx.std.process.command("sleep").arg("30").spawn()
    print("ready pid=%d" % child.id)
    status = child.wait()
    print("child ended with signal %s" % status.signal)
    return 3

stopped = task(summary = "Test fixture.", implementation = _impl)
"#;
    let run = Run::start(STOPPED, "stopped");
    let child_pid = run.announced_pid();
    let _cleanup = common::KillIfRunning {
        pid: child_pid,
        command: "sleep 30",
    };
    // SAFETY: a signal to the `sleep` this test's run started.
    assert_eq!(unsafe { libc::kill(child_pid, libc::SIGSTOP) }, 0);
    common::wait_stopped(child_pid);
    run.signal(libc::SIGINT);
    let (status, stderr) = run.finish();
    assert_eq!(status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains(&format!("child ended with signal {}", libc::SIGINT)),
        "{stderr}"
    );
    assert!(!stderr.contains("ERROR: interrupted"), "{stderr}");
    assert!(wait_gone(child_pid, Duration::from_secs(5)));
}

/// A stop another process sent is still told from the terminal's where the
/// hook that notes its sender runs late, after tokio's part of the handler
/// has woken the signal watcher (`ASPECT_TEST_SIGNAL_ORIGIN_DELAY_MS`, as a
/// loaded machine can preempt the thread between the two): the child gets
/// the SIGINT the runtime owes it, not only the SIGTERM a rung later, which
/// [`WAITING`]'s shell ignores.
#[test]
fn a_late_origin_hook_still_reads_a_kill_as_from_a_process() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
        std::fs::create_dir(dir.path().join(".aspect")).expect(".aspect");
        std::fs::write(dir.path().join(".aspect/fixture.axl"), WAITING).expect("fixture");
        let mut cmd = cli_in(dir.path());
        cmd.arg("waiting")
            .env("ASPECT_TEST_SIGNAL_ORIGIN_DELAY_MS", "300");
        let mut run = Watched::spawn(cmd);
        run.wait_for("ready");
        run.signal(signal);
        let (status, seen) = run.finish();
        assert_eq!(status.code(), Some(130), "signal {signal}: {seen}");
        assert!(seen.contains("child took INT"), "signal {signal}: {seen}");
    }
}

/// A task that ignores the cancel and has nothing bound is ended a second
/// after the signal, with the conventional code, its hooks and defers intact.
#[test]
fn a_task_that_ignores_the_cancel_is_ended_after_the_grace() {
    const IGNORES: &str = r#"
load("@std//time.axl", "sleep_iter")

def _post(ctx, outcome):
    print("post-task hook saw exit code %d" % outcome.exit_code)

def _impl(ctx):
    ctx.hooks.post_task(_post)
    ctx.defer(print, "deferred cleanup ran")
    print("ready")
    for _tick in sleep_iter(50):
        pass
    return 0

ignores = task(summary = "Test fixture.", implementation = _impl)
"#;
    let run = Run::start(IGNORES, "ignores");
    run.signal(libc::SIGTERM);
    let (status, stderr) = run.finish();
    assert_eq!(
        status.code(),
        Some(143),
        "exit code\n--- stderr ---\n{stderr}"
    );
    assert!(stderr.contains("ERROR: terminated"), "{stderr}");
    assert_default_ending(&stderr, 143);
    assert!(
        stderr.contains("\n■ Cancelled ignores task (exit 143) "),
        "{stderr}"
    );
}

/// A child alive at the stop gives the body the grace of a task with
/// children, not the prompt's, though it has exited by the time the signal
/// watcher looks: a Ctrl+C to the run's whole group, as a terminal sends it,
/// reaches the child, a shell whose trap exits 0.3s later (it ignores the
/// stop sequence's SIGTERM rung), while the watcher is held back 1s
/// (`ASPECT_TEST_SIGNAL_WATCHER_DELAY_MS`), as a loaded machine holds it.
/// The body reaps the child at once and then works on for 2.5s, or reaps it
/// only 1.5s after it sees the root cancelled, as a build drains its events
/// before its wait, so the watcher looks while the child has exited
/// unreaped. Either way the body is still at work for longer than the
/// prompt's grace, and returns on its own with its own code.
#[test]
fn a_child_the_stop_ended_before_the_watcher_looked_still_gets_the_grace() {
    const SLOW_END: &str = r#"
load("@std//time.axl", "sleep")

def _impl(ctx):
    child = ctx.std.process.command("sh").args([
        "-c",
        "trap 'sleep 0.3; exit 0' INT; trap '' TERM; echo ready >&2; while :; do sleep 0.05; done",
    ]).spawn()
    if REAP_LATE:
        for _ in range(6000):
            if ctx.cancellation.root.cancelled:
                break
            sleep(10)
        sleep(1500)
    status = child.wait()
    print("child exited %s" % status.code)
    sleep(TAIL_MS)
    print("body returned")
    return 3

slow_end = task(summary = "Test fixture.", implementation = _impl)
"#;
    for (reap_late, tail_ms) in [(false, 2500), (true, 0)] {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
        std::fs::create_dir(dir.path().join(".aspect")).expect(".aspect");
        std::fs::write(
            dir.path().join(".aspect/fixture.axl"),
            SLOW_END
                .replace("REAP_LATE", if reap_late { "True" } else { "False" })
                .replace("TAIL_MS", &tail_ms.to_string()),
        )
        .expect("fixture");
        let mut cmd = cli_in(dir.path());
        cmd.arg("slow-end")
            .env("ASPECT_TEST_SIGNAL_WATCHER_DELAY_MS", "1000");
        let mut run = Watched::spawn(cmd);
        run.wait_for("ready");
        run.signal_group(libc::SIGINT);
        let (status, seen) = run.finish();
        assert_eq!(status.code(), Some(3), "reaped late: {reap_late}: {seen}");
        assert!(seen.contains("child exited 0"), "{seen}");
        assert!(seen.contains("body returned"), "{seen}");
        assert!(!seen.contains("ERROR: interrupted"), "{seen}");
    }
}

/// The `run --watch` shape (PR #1540): the child leads its own process group,
/// so the terminal's Ctrl+C would never reach it; the runtime does, with a
/// terminate signal first so the child's own cleanup runs.
#[test]
fn a_child_in_its_own_process_group_is_terminated_gracefully() {
    let scratch = tempfile::tempdir().expect("scratch");
    let marker_path = scratch
        .path()
        .join("cleaned")
        .to_string_lossy()
        .into_owned();
    let ready_path = scratch.path().join("ready").to_string_lossy().into_owned();
    let source = format!(
        r#"
def _impl(ctx):
    child = ctx.std.process.command("sh").args([
        "-c",
        "trap 'echo cleaned > \"$MARKER\"; exit 0' INT TERM; touch \"$READY\"; sleep 30 & wait",
    ]).env("MARKER", "{marker_path}").env("READY", "{ready_path}").process_group(0).spawn()
    print("ready pid=%d" % child.id)
    child.wait()
    return 0

grouped = task(summary = "Test fixture.", implementation = _impl)
"#
    );
    let run = Run::start(&source, "grouped");
    let child_pid = run.announced_pid();
    // The shell has installed its trap once it touches the ready file.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !std::path::Path::new(&ready_path).exists() {
        assert!(Instant::now() < deadline, "the shell never became ready");
        std::thread::sleep(Duration::from_millis(10));
    }
    run.signal(libc::SIGINT);
    let (status, stderr) = run.finish();
    // The child's trap exits 0, so the task's own `return 0` stands.
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(wait_gone(child_pid, Duration::from_secs(5)));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !std::path::Path::new(&marker_path).exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        std::fs::read_to_string(&marker_path).is_ok_and(|s| s.contains("cleaned")),
        "the child's TERM handler did not run:\n{stderr}"
    );
}

/// A child that would otherwise sleep for ten minutes is stopped with the task.
#[test]
fn a_long_sleeping_child_is_stopped() {
    const SLEEPER: &str = r#"
def _impl(ctx):
    child = ctx.std.process.command("sleep").arg("600").spawn()
    print("ready pid=%d" % child.id)
    child.wait()
    return 0

sleeper = task(summary = "Test fixture.", implementation = _impl)
"#;
    let run = Run::start(SLEEPER, "sleeper");
    let sleep_pid = run.announced_pid();
    run.signal(libc::SIGINT);
    let (status, stderr) = run.finish();
    // `sleep` died of SIGINT, the wait returned, the task's `return 0` stands.
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(
        wait_gone(sleep_pid, Duration::from_secs(5)),
        "`sleep 600` outlived aspect-cli"
    );
}

/// A shell whose own child sleeps for ten minutes, in a process group of its
/// own: both the shell and the sleeper are gone afterwards, not just the shell.
#[test]
fn a_shell_and_its_long_sleeping_child_are_both_stopped() {
    let scratch = tempfile::tempdir().expect("scratch");
    let pid_path = scratch
        .path()
        .join("sleep.pid")
        .to_string_lossy()
        .into_owned();
    let source = format!(
        r#"
def _impl(ctx):
    child = ctx.std.process.command("bash").args([
        "-c",
        "sleep 600 & echo $! > \"$PIDFILE\"; wait",
    ]).env("PIDFILE", "{pid_path}").process_group(0).spawn()
    print("ready pid=%d" % child.id)
    child.wait()
    return 0

shell = task(summary = "Test fixture.", implementation = _impl)
"#
    );
    let run = Run::start(&source, "shell");
    let shell_pid = run.announced_pid();
    let deadline = Instant::now() + Duration::from_secs(10);
    let sleep_pid: i32 = loop {
        if let Ok(text) = std::fs::read_to_string(&pid_path)
            && let Ok(pid) = text.trim().parse()
        {
            break pid;
        }
        assert!(
            Instant::now() < deadline,
            "the shell never started its sleeper"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(
        alive(sleep_pid),
        "the sleeper should be running before the signal"
    );
    run.signal(libc::SIGINT);
    let (status, stderr) = run.finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(
        wait_gone(shell_pid, Duration::from_secs(5)),
        "the shell survived"
    );
    assert!(
        wait_gone(sleep_pid, Duration::from_secs(5)),
        "`sleep 600` survived"
    );
}

/// A process the task starts after the stop and leaves running is stopped
/// as the CLI exits rather than outliving it, while a cleanup step a defer
/// starts after the stop and waits on runs to its end first.
#[test]
fn a_process_started_after_the_stop_does_not_outlive_the_run() {
    let scratch = tempfile::tempdir().expect("scratch");
    let at = scratch.path().to_string_lossy().into_owned();
    let _left = KillLeftSleep(scratch.path().join("left.pid"));
    let source = format!(
        r#"
load("@std//time.axl", "sleep")

def _impl(ctx):
    def _cleanup():
        c = ctx.std.process.command("sh").args(["-c", "sleep 0.5; touch '{at}/cleaned'"]).spawn()
        ctx.std.fs.write("{at}/cleanup.pid", str(c.id))
        c.wait()

    ctx.defer(_cleanup)
    print("ready")
    for _ in range(6000):
        if ctx.cancellation.root.cancelled:
            break
        sleep(10)
    left = ctx.std.process.command("sleep").args(["300"]).spawn()
    ctx.std.fs.write("{at}/left.pid", str(left.id))
    return 130

late = task(summary = "Test fixture.", implementation = _impl)
"#
    );
    let run = Run::start(&source, "late");
    run.signal(libc::SIGINT);
    let (status, stderr) = run.finish();
    let pid_in = |name: &str| -> i32 {
        std::fs::read_to_string(scratch.path().join(name))
            .unwrap_or_default()
            .trim()
            .parse()
            .unwrap_or_else(|_| panic!("no {name}:\n{stderr}"))
    };
    let (left, cleanup) = (pid_in("left.pid"), pid_in("cleanup.pid"));
    // An ended child not yet reaped, handed to init as the CLI exits, goes
    // a moment after.
    let deadline = Instant::now() + Duration::from_secs(5);
    while common::runs_command(left, "sleep 300") && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !common::runs_command(left, "sleep 300"),
        "`sleep 300` ({left}) outlived the run:\n{stderr}"
    );
    assert_eq!(status.code(), Some(130), "{stderr}");
    assert!(
        scratch.path().join("cleaned").exists(),
        "the cleanup ({cleanup}) did not run to its end:\n{stderr}"
    );
}

/// Kills, as the test ends however it ends, the `sleep 300` whose pid the
/// run wrote to the file, if it is still running.
struct KillLeftSleep(PathBuf);

impl Drop for KillLeftSleep {
    fn drop(&mut self) {
        let Ok(pid) = std::fs::read_to_string(&self.0)
            .unwrap_or_default()
            .trim()
            .parse::<i32>()
        else {
            return;
        };
        if common::runs_command(pid, "sleep 300") {
            // SAFETY: a signal to the `sleep` this test's run started.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
}

/// A task waiting on a `sleep 600` in a process group of its own, which a
/// hangup of the terminal never reaches by itself.
const SLEEPER: &str = r#"
def _impl(ctx):
    ctx.defer(print, "deferred cleanup ran")
    child = ctx.std.process.command("sleep").args(["600"]).process_group(0).spawn()
    print("ready pid=%d" % child.id)
    child.wait()
    return 0

sleeper = task(summary = "Test fixture.", implementation = _impl)
"#;

/// Checks `sleep_pid` went before draining the run's stderr, which the
/// `sleep` inherited: one left running would hold the drain open; it is
/// killed so the failure is reported.
fn assert_stopped(run: Run, sleep_pid: i32, why: &str) -> String {
    let gone = wait_gone(sleep_pid, Duration::from_secs(10));
    if !gone {
        unsafe { libc::kill(sleep_pid, libc::SIGKILL) };
    }
    let (_, stderr) = run.finish();
    assert!(gone, "`sleep 600` survived {why}:\n{stderr}");
    stderr
}

/// The terminal closed (SIGHUP): the run ends as on SIGTERM, its child in a
/// group of its own stopped rather than left running.
#[test]
fn a_hangup_stops_the_run_and_its_children() {
    let run = Run::start(SLEEPER, "sleeper");
    let sleep_pid = run.announced_pid();
    assert!(alive(sleep_pid));
    run.signal(libc::SIGHUP);
    let stderr = assert_stopped(run, sleep_pid, "the hangup");
    assert!(
        stderr.contains("deferred cleanup ran"),
        "the defer did not run:\n{stderr}"
    );
}

/// One terminal close can deliver SIGHUP twice (zsh sends two; bash on
/// Linux one, then the kernel another): the second is no repeat, so the run still winds down
/// with its defers rather than being killed at once.
#[test]
fn a_second_hangup_is_no_repeat() {
    // A defer still at work when the second hangup comes.
    const SLOW_DEFER: &str = r#"
load("@std//time.axl", "sleep")

def _cleanup():
    sleep(1500)
    print("deferred cleanup ran")

def _impl(ctx):
    ctx.defer(_cleanup)
    child = ctx.std.process.command("sleep").args(["600"]).process_group(0).spawn()
    print("ready pid=%d" % child.id)
    child.wait()
    return 0

sleeper = task(summary = "Test fixture.", implementation = _impl)
"#;
    let mut run = Run::start(SLOW_DEFER, "sleeper");
    let sleep_pid = run.announced_pid();
    run.signal(libc::SIGHUP);
    run.wait_for("stopping");
    run.signal(libc::SIGHUP);
    let stderr = assert_stopped(run, sleep_pid, "two hangups");
    assert!(
        stderr.contains("deferred cleanup ran"),
        "the defer did not run:\n{stderr}"
    );
}

/// Under `nohup` (SIGHUP inherited ignored) a hangup changes nothing.
#[test]
fn a_hangup_under_nohup_is_ignored() {
    let run = Run::start_ignoring_hangup(SLEEPER, "sleeper");
    let sleep_pid = run.announced_pid();
    run.signal(libc::SIGHUP);
    std::thread::sleep(Duration::from_millis(1500));
    assert!(alive(sleep_pid), "the hangup stopped a run under nohup");
    run.signal(libc::SIGTERM);
    assert_stopped(run, sleep_pid, "SIGTERM");
}

/// A prompt nobody will answer: a task blocked reading stdin still ends on the
/// first Ctrl+C.
#[test]
fn a_task_blocked_on_stdin_ends_on_the_first_ctrl_c() {
    const PROMPT: &str = r#"
def _impl(ctx):
    print("ready")
    answer = ctx.std.io.stdin.read_to_string()
    print("got %r" % answer)
    return 0

prompt = task(summary = "Test fixture.", implementation = _impl)
"#;
    let run = Run::start_with_stdin(PROMPT, "prompt");
    run.signal(libc::SIGINT);
    let (status, stderr) = run.finish();
    assert_eq!(status.code(), Some(130), "{stderr}");
    assert!(stderr.contains("ERROR: interrupted"), "{stderr}");
}

/// A task that ignores the cancel: the second Ctrl+C is the backstop and ends
/// the process at once, before the grace would have.
#[test]
fn a_second_ctrl_c_ends_a_task_that_never_stops() {
    const STUBBORN: &str = r#"
load("@std//time.axl", "sleep_iter")

def _impl(ctx):
    print("ready")
    for _tick in sleep_iter(50):
        pass
    return 0

stubborn = task(summary = "Test fixture.", implementation = _impl)
"#;
    let mut run = Run::start(STUBBORN, "stubborn");
    run.signal(libc::SIGINT);
    run.wait_for("stopping");
    run.signal(libc::SIGINT);
    let (status, stderr) = run.finish();
    assert_eq!(status.code(), Some(130), "{stderr}");
    assert!(stderr.contains("exiting with code 130"), "{stderr}");
}

/// The watch shape: a loop that reads the root on its tick. The child is
/// already stopping when it notices; it waits for it and returns 0.
#[test]
fn a_loop_that_watches_the_root_returns_on_its_own_terms() {
    const OWNER: &str = r#"
load("@std//time.axl", "sleep_iter")

def _impl(ctx):
    child = ctx.std.process.command("sleep").arg("30").spawn()
    print("ready pid=%d" % child.id)
    for _tick in sleep_iter(50):
        if ctx.cancellation.root.cancelled:
            status = child.wait()
            print("child ended with signal %s" % status.signal)
            return 0
    return 1

owner = task(summary = "Test fixture.", implementation = _impl)
"#;
    let run = Run::start(OWNER, "owner");
    run.signal(libc::SIGINT);
    let (status, stderr, record) = run.finish_recorded();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("child ended with signal 2"), "{stderr}");
    assert!(stderr.contains("\n✓ Passed owner task "), "{stderr}");
    assert_eq!((record.exit_code, record.cancelled), (Some(0), true));
}

/// A task that exits 130 with no cancel failed: only a cancel makes a run
/// read `Cancelled`, whatever its code.
#[test]
fn exit_130_without_a_cancel_reads_failed() {
    const EXITS: &str = r#"
def _impl(ctx):
    print("ready")
    return 130

exits = task(summary = "Test fixture.", implementation = _impl)
"#;
    let (status, stderr, record) = Run::start(EXITS, "exits").finish_recorded();
    assert_eq!(status.code(), Some(130), "{stderr}");
    assert!(
        stderr.contains("\n✗ Failed exits task (exit 130) "),
        "{stderr}"
    );
    assert_eq!((record.exit_code, record.cancelled), (Some(130), false));
}

/// A run cancelled before its body ends that fails reads `Cancelled` in
/// every console preset, each in its own style.
#[test]
fn every_preset_reads_a_cancelled_failure_as_cancelled() {
    const QUITS: &str = r#"
def _impl(ctx):
    ctx.cancellation.root.cancel()
    return 8

quits = task(summary = "Test fixture.", implementation = _impl)
"#;
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::create_dir(dir.path().join(".aspect")).expect(".aspect");
    std::fs::write(dir.path().join(".aspect").join("fixture.axl"), QUITS).expect("fixture");
    for (preset, want) in [
        ("full", "\n■ Cancelled quits task (exit 8) "),
        ("emoji", "\n■ Cancelled quits task (exit 8) "),
        ("compact", "→ ■ Cancelled quits task (exit 8) "),
        ("agent", "→ Cancelled quits task (exit 8) "),
    ] {
        let output = common::aspect_command()
            .args(["quits", &format!("--console:template-preset={preset}")])
            .current_dir(dir.path())
            .env_clear()
            .envs(base_env())
            .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
            .env(
                "ASPECT_CREDENTIALS_FILE",
                dir.path().join("credentials.json"),
            )
            .env("DO_NOT_TRACK", "1")
            .stdin(Stdio::null())
            .output()
            .expect("running the fixture");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(8), "{preset}: {stderr}");
        assert!(stderr.contains(want), "{preset}: {stderr}");
    }
}

/// Runs `aspect <args>` with `source` as a workspace task file and a
/// `config.axl` whose `Phases` handler prints each terminal status update,
/// as a status surface would see it, and whose `config(ctx)` also runs
/// `config_body`. Returns the exit, stderr and the run's history record.
fn run_observed(
    source: &str,
    args: &[&str],
    config_body: &str,
) -> (ExitStatus, String, task_record::TaskRecord) {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    let aspect = dir.path().join(".aspect");
    std::fs::create_dir(&aspect).expect(".aspect");
    std::fs::write(aspect.join("fixture.axl"), source).expect("fixture");
    std::fs::write(
        aspect.join("config.axl"),
        format!(
            r#"load("@aspect//private/lib/lifecycle.axl", "Phases")
load("@aspect//traits.axl", "DeliveryTrait")

def _surface(ctx, update):
    if update.final:
        print("surface final=%s cancelled=%s" % (update.status, update.cancelled))

def config(ctx):
    ctx.traits[Phases].task_update.append(_surface)
{config_body}"#
        ),
    )
    .expect("config.axl");
    let output = common::aspect_command()
        .args(args)
        .current_dir(dir.path())
        .env_clear()
        .envs(base_env())
        .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
        .env(
            "ASPECT_CREDENTIALS_FILE",
            dir.path().join("credentials.json"),
        )
        .env("DO_NOT_TRACK", "1")
        .stdin(Stdio::null())
        .output()
        .expect("running the fixture");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status, stderr, the_record(dir.path()))
}

/// A task that concludes failed through its phases handle and is then
/// cancelled before it returns reads `Failed` everywhere: the surfaces get
/// one terminal update, not cancelled, and the verdict, the history record
/// and the post-task hooks agree.
#[test]
fn a_cancel_after_the_terminal_update_leaves_a_failure_failed() {
    const LATE: &str = r#"
load("@aspect//private/lib/lifecycle.axl", "phases")

def _report(ctx, outcome):
    print("hook saw cancelled=%s" % outcome.cancelled)

def _impl(ctx):
    ctx.hooks.post_task(_report)
    ph = phases.new(ctx, {})
    conclusion = ph.update("failed", "build failed", final = True, exit_code = 1)
    ctx.cancellation.root.cancel()
    return conclusion

late = task(summary = "Test fixture.", implementation = _impl)
"#;
    let (status, stderr, record) = run_observed(LATE, &["late"], "");
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert_eq!(stderr.matches("surface final=").count(), 1, "{stderr}");
    assert!(
        stderr.contains("surface final=failed cancelled=False"),
        "{stderr}"
    );
    assert!(stderr.contains("hook saw cancelled=False"), "{stderr}");
    assert!(
        stderr.contains("\n✗ Failed late task (exit 1) "),
        "{stderr}"
    );
    assert_eq!((record.exit_code, record.cancelled), (Some(1), false));
}

/// A task cancelled before it sends its terminal update, which then fails,
/// reads `Cancelled` everywhere.
#[test]
fn a_cancel_before_the_terminal_update_reads_cancelled_everywhere() {
    const EARLY: &str = r#"
load("@aspect//private/lib/lifecycle.axl", "phases")

def _report(ctx, outcome):
    print("hook saw cancelled=%s" % outcome.cancelled)

def _impl(ctx):
    ctx.hooks.post_task(_report)
    ph = phases.new(ctx, {})
    ctx.cancellation.root.cancel()
    return ph.update("failed", "build interrupted", final = True, exit_code = 8)

early = task(summary = "Test fixture.", implementation = _impl)
"#;
    let (status, stderr, record) = run_observed(EARLY, &["early"], "");
    assert_eq!(status.code(), Some(8), "{stderr}");
    assert_eq!(stderr.matches("surface final=").count(), 1, "{stderr}");
    assert!(
        stderr.contains("surface final=failed cancelled=True"),
        "{stderr}"
    );
    assert!(stderr.contains("hook saw cancelled=True"), "{stderr}");
    assert!(
        stderr.contains("\n■ Cancelled early task (exit 8) "),
        "{stderr}"
    );
    assert_eq!((record.exit_code, record.cancelled), (Some(8), true));
}

/// Two phases handles, as a task that builds then tests: the first concludes
/// failed before Ctrl+C, the second after it. Each surface gets the reading
/// at its own update, and the run reads `Cancelled` by the last one.
#[test]
fn each_terminal_update_carries_its_own_reading_and_the_last_decides() {
    const TWO: &str = r#"
load("@aspect//private/lib/lifecycle.axl", "phases")

def _report(ctx, outcome):
    print("hook saw cancelled=%s" % outcome.cancelled)

def _impl(ctx):
    ctx.hooks.post_task(_report)
    phases.new(ctx, {}).update("failed", "build failed", final = True, exit_code = 1)
    ctx.cancellation.root.cancel()
    return phases.new(ctx, {}).update("failed", "test interrupted", final = True, exit_code = 8)

two = task(summary = "Test fixture.", implementation = _impl)
"#;
    let (status, stderr, record) = run_observed(TWO, &["two"], "");
    assert_eq!(status.code(), Some(8), "{stderr}");
    let finals: Vec<&str> = stderr
        .lines()
        .filter(|l| l.starts_with("surface final="))
        .collect();
    assert_eq!(
        finals,
        [
            "surface final=failed cancelled=False",
            "surface final=failed cancelled=True"
        ],
        "{stderr}"
    );
    assert!(stderr.contains("hook saw cancelled=True"), "{stderr}");
    assert!(
        stderr.contains("\n■ Cancelled two task (exit 8) "),
        "{stderr}"
    );
    assert_eq!((record.exit_code, record.cancelled), (Some(8), true));
}

/// `delivery` concludes its status surface and writes its manifest, firing
/// `delivery_manifest`, even when it refuses arguments it cannot run with,
/// after `delivery_start` has fired, and then exits, so a run cancelled
/// first reads `Cancelled` on that surface, in the verdict and in the task
/// history alike. Two refusals come at startup, the third once the targets
/// have resolved.
#[test]
fn a_delivery_refusal_concludes_its_surface_and_manifest() {
    let refusals: [(&[&str], &str); 3] = [
        (
            &["--mode=selective", "--track-state=false"],
            "--mode=selective requires --track-state=true",
        ),
        (&["--track-state=true"], "Could not determine commit SHA"),
        (
            &[
                "--mode=always",
                "--dry-run",
                "--track-state=false",
                "--force-target=//:b",
                "//:a",
            ],
            "labels not in the resolved delivery set: //:b",
        ),
    ];
    for (flags, refusal) in refusals {
        for cancel in [false, true] {
            let out = tempfile::tempdir().expect("temp dir");
            let manifest = out.path().join("manifest.json");
            let mut config = String::from(concat!(
                "    ctx.traits[DeliveryTrait].delivery_start = lambda: print(\"delivery_start fired\")\n",
                "    ctx.traits[DeliveryTrait].delivery_manifest = lambda m: print(\"delivery_manifest fired\")\n",
            ));
            if cancel {
                config.push_str("    ctx.hooks.pre_task(lambda c: c.cancellation.root.cancel())\n");
            }
            let manifest_flag = format!("--manifest-file={}", manifest.display());
            let mut args = vec!["delivery", manifest_flag.as_str()];
            args.extend_from_slice(flags);
            let (status, stderr, record) = run_observed("", &args, &config);
            let case = format!("{flags:?} cancel={cancel}");
            assert_eq!(status.code(), Some(1), "{case}: {stderr}");
            let started = stderr.find("delivery_start fired");
            let refused = stderr.find(refusal);
            assert!(
                matches!((started, refused), (Some(s), Some(r)) if s < r),
                "{case}: delivery_start before the refusal: {stderr}"
            );
            assert!(
                stderr.contains("delivery_manifest fired"),
                "{case}: {stderr}"
            );
            assert!(manifest.is_file(), "{case}: no manifest: {stderr}");
            let finals: Vec<&str> = stderr
                .lines()
                .filter(|l| l.starts_with("surface final="))
                .collect();
            let want = format!(
                "surface final=failed cancelled={}",
                if cancel { "True" } else { "False" }
            );
            assert_eq!(finals, [want.as_str()], "{case}: {stderr}");
            let verdict = if cancel {
                "■ Cancelled"
            } else {
                "✗ Failed"
            };
            assert!(
                stderr.contains(&format!("\n{verdict} delivery")),
                "{case}: {stderr}"
            );
            assert_eq!(
                (record.exit_code, record.cancelled),
                (Some(1), cancel),
                "{case}: {stderr}"
            );
            assert!(record.error.is_empty(), "{case}: {record:?}");
        }
    }
}

/// A terminal update sent again on one handle, after a cancel, carries the
/// reading at its own dispatch, and the run reads as that last update did.
#[test]
fn a_repeat_terminal_update_decides_as_the_last_one() {
    const AGAIN: &str = r#"
load("@aspect//private/lib/lifecycle.axl", "phases")

def _report(ctx, outcome):
    print("hook saw cancelled=%s" % outcome.cancelled)

def _impl(ctx):
    ctx.hooks.post_task(_report)
    ph = phases.new(ctx, {})
    ph.update("failed", "build failed", final = True, exit_code = 1)
    ctx.cancellation.root.cancel()
    return ph.update("failed", "interrupted", final = True, exit_code = 8)

again = task(summary = "Test fixture.", implementation = _impl)
"#;
    let (status, stderr, record) = run_observed(AGAIN, &["again"], "");
    assert_eq!(status.code(), Some(8), "{stderr}");
    let finals: Vec<&str> = stderr
        .lines()
        .filter(|l| l.starts_with("surface final="))
        .collect();
    assert_eq!(
        finals,
        [
            "surface final=failed cancelled=False",
            "surface final=failed cancelled=True"
        ],
        "{stderr}"
    );
    assert!(stderr.contains("hook saw cancelled=True"), "{stderr}");
    assert!(
        stderr.contains("\n■ Cancelled again task (exit 8) "),
        "{stderr}"
    );
    assert_eq!((record.exit_code, record.cancelled), (Some(8), true));
}

/// A task whose second phases handle is still open when the body ends,
/// after a cancel, reads as the same task with one handle does: the
/// post-task hook concludes the open surface with the reading the verdict
/// and the history take.
#[test]
fn an_open_second_surface_reads_as_one_handle_does() {
    const TWO_OPEN: &str = r#"
load("@aspect//private/lib/lifecycle.axl", "phases")

def _report(ctx, outcome):
    print("hook saw cancelled=%s" % outcome.cancelled)

def _impl(ctx):
    ctx.hooks.post_task(_report)
    phases.new(ctx, {}).update("failed", "build failed", final = True, exit_code = 1)
    phases.new(ctx, {}).update("running", "testing", kind = "bazel_results")
    ctx.cancellation.root.cancel()
    return 8

twoopen = task(summary = "Test fixture.", implementation = _impl)
"#;
    const ONE_OPEN: &str = r#"
load("@aspect//private/lib/lifecycle.axl", "phases")

def _report(ctx, outcome):
    print("hook saw cancelled=%s" % outcome.cancelled)

def _impl(ctx):
    ctx.hooks.post_task(_report)
    phases.new(ctx, {}).update("running", "testing", kind = "bazel_results")
    ctx.cancellation.root.cancel()
    return 8

oneopen = task(summary = "Test fixture.", implementation = _impl)
"#;
    let (status, stderr, record) = run_observed(TWO_OPEN, &["twoopen"], "");
    assert_eq!(status.code(), Some(8), "{stderr}");
    let finals: Vec<&str> = stderr
        .lines()
        .filter(|l| l.starts_with("surface final="))
        .collect();
    assert_eq!(
        finals,
        [
            "surface final=failed cancelled=False",
            "surface final=failed cancelled=True"
        ],
        "{stderr}"
    );
    assert!(stderr.contains("hook saw cancelled=True"), "{stderr}");
    assert!(
        stderr.contains("\n■ Cancelled twoopen task (exit 8) "),
        "{stderr}"
    );
    assert_eq!((record.exit_code, record.cancelled), (Some(8), true));

    let (status, stderr, record) = run_observed(ONE_OPEN, &["oneopen"], "");
    assert_eq!(status.code(), Some(8), "{stderr}");
    let finals: Vec<&str> = stderr
        .lines()
        .filter(|l| l.starts_with("surface final="))
        .collect();
    assert_eq!(finals, ["surface final=failed cancelled=True"], "{stderr}");
    assert!(stderr.contains("hook saw cancelled=True"), "{stderr}");
    assert!(
        stderr.contains("\n■ Cancelled oneopen task (exit 8) "),
        "{stderr}"
    );
    assert_eq!((record.exit_code, record.cancelled), (Some(8), true));
}

/// An error that ends a cancelled run is an error: the history records it
/// so, and the post-task hooks and surfaces do not call it cancelled.
#[test]
fn an_error_after_a_cancel_is_not_cancelled() {
    const BOOM: &str = r#"
load("@aspect//private/lib/lifecycle.axl", "phases")

def _report(ctx, outcome):
    print("hook saw cancelled=%s" % outcome.cancelled)

def _impl(ctx):
    ctx.hooks.post_task(_report)
    ph = phases.new(ctx, {})
    ph.update("running", "working", kind = "bazel_results")
    ctx.cancellation.root.cancel()
    fail("boom")

boom = task(summary = "Test fixture.", implementation = _impl)
"#;
    let (status, stderr, record) = run_observed(BOOM, &["boom"], "");
    assert_ne!(status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("hook saw cancelled=False"), "{stderr}");
    assert!(
        stderr.contains("surface final=failed cancelled=False"),
        "{stderr}"
    );
    assert!(!record.error.is_empty(), "{record:?}");
}

/// A run that failed on its own and is cancelled only once its body ended,
/// by a post-task hook and a defer, reads `Failed` in the verdict, the
/// history record and the conclusion later post-task hooks see.
#[test]
fn a_cancel_after_the_body_ends_leaves_a_failure_failed() {
    const LATE: &str = r#"
def _cancel(ctx, outcome):
    ctx.cancellation.root.cancel()

def _report(ctx, outcome):
    print("hook saw cancelled=%s, root=%s" % (outcome.cancelled, ctx.cancellation.root.cancelled))

def _impl(ctx):
    ctx.hooks.post_task(_cancel)
    ctx.hooks.post_task(_report)
    ctx.defer(ctx.cancellation.root.cancel)
    print("ready")
    return 1

late = task(summary = "Test fixture.", implementation = _impl)
"#;
    let (status, stderr, record) = Run::start(LATE, "late").finish_recorded();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("hook saw cancelled=False, root=True"),
        "{stderr}"
    );
    assert!(
        stderr.contains("\n✗ Failed late task (exit 1) "),
        "{stderr}"
    );
    assert_eq!((record.exit_code, record.cancelled), (Some(1), false));
}

/// The `run --watch` ending: Ctrl+C ends the supervisor's loop, which stops
/// the watched target (its own process group, as `run --watch` starts it)
/// gracefully, and the run exits 0. The watch is started before the target,
/// whose `ready` line the Ctrl+C waits for, so it lands on a running session,
/// not on one a loaded machine is still starting. The target ignores
/// SIGTERM, so the stop sequence's SIGTERM rung cannot end it before its
/// SIGINT trap has run.
#[test]
fn ctrl_c_ends_a_watch_session_and_stops_its_target() {
    const WATCH: &str = r#"
load("@aspect//private/lib/watch.axl", "watch")
load("@aspect//private/lib/watch_supervisor.axl", "watch_supervisor")

def _spawn(ctx):
    return ctx.std.process.command("sh").args([
        "-c",
        "trap 'echo target handled SIGINT >&2; exit 0' INT; trap '' TERM; echo ready pid=$$ >&2; while :; do sleep 0.1; done",
    ]).process_group(0).spawn()

def _impl(ctx):
    ws = watch.new(ctx)
    supervisor = watch_supervisor.new(ctx, lambda environment, stdin: _spawn(ctx))
    supervisor.restart()
    return watch_supervisor.run(ws, [supervisor], lambda batch: None)

watching = task(summary = "Test fixture.", implementation = _impl)
"#;
    let run = Run::start(WATCH, "watching");
    let target_pid = run.announced_pid();
    run.signal(libc::SIGINT);
    let (status, stderr) = run.finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("target handled SIGINT"), "{stderr}");
    assert!(!stderr.contains("Traceback"), "{stderr}");
    assert!(
        wait_gone(target_pid, Duration::from_secs(5)),
        "the watched target outlived aspect-cli"
    );
}

/// A Bazel client a signal ends has no exit code: `aspect build` ends with
/// 128 + the signal, its hooks get that code, and it is not retried, however
/// willing the retry policy, rather than failing on the missing code.
#[test]
fn a_bazel_client_a_signal_ends_ends_the_build_with_its_shell_code() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    let argv = root.join("argv.log");
    let output = build_in(
        root,
        r#"    t = ctx.traits[BazelTrait]
    t.extra_flags.append("--scenario=signal_killed_sigkill")
    t.build_retry = lambda code: True
    t.bazel_attempt_end.append(lambda ctx, code: print("attempt_end=%d" % code))
    t.build_end.append(lambda ctx, code: print("build_end=%d" % code))
"#,
    )
    .env("BASIL_ARGV_LOG", &argv)
    .output()
    .expect("running aspect build");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(128 + 9), "{stderr}");
    assert!(!stderr.contains("Traceback"), "{stderr}");
    assert_eq!(stderr.matches("attempt_end=137").count(), 1, "{stderr}");
    assert!(stderr.contains("build_end=137"), "{stderr}");
    let builds = std::fs::read_to_string(&argv)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.split_whitespace().any(|a| a == "build"))
        .count();
    assert_eq!(
        builds, 1,
        "a client a signal ended is never retried:\n{stderr}"
    );
}

/// A tool a task runs that a signal ends has no exit code either: the
/// warming archiver SIGKILLing itself ends `aspect ci warming` with 137,
/// rather than with a traceback from formatting the missing code.
#[test]
fn a_tool_a_signal_ends_ends_the_task_with_its_shell_code() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    std::fs::write(root.join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::write(root.join("MODULE.aspect"), "").expect("MODULE.aspect");
    let archiver = root.join("archiver.sh");
    std::fs::write(&archiver, "#!/bin/sh\nkill -9 $$\n").expect("archiver");
    std::fs::set_permissions(&archiver, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    // The Workflows feature asks the `bazel` on PATH for its version.
    let bin = root.join("bin");
    std::fs::create_dir(&bin).expect("bin");
    std::os::unix::fs::symlink(basil_bin(), bin.join("bazel")).expect("bazel on PATH");
    let mut env = base_env();
    let path = format!(
        "{}:{}",
        bin.display(),
        env.get("PATH").cloned().unwrap_or_default()
    );
    env.insert("PATH".into(), path);
    let output = common::aspect_command()
        .args(["ci", "warming", "//..."])
        .current_dir(root)
        .env_clear()
        .envs(env)
        .env("BAZEL_REAL", basil_bin())
        .env("ASPECT_WORKFLOWS_RUNNER", "1")
        .env("ASPECT_WORKFLOWS_RUNNER_WARMING_ARCHIVER", &archiver)
        .env("ASPECT_CREDENTIALS_FILE", root.join("credentials.json"))
        .env("HOME", root.join("home"))
        .env("DO_NOT_TRACK", "1")
        .stdin(Stdio::null())
        .output()
        .expect("running aspect ci warming");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(128 + 9), "{stderr}");
    assert!(!stderr.contains("Traceback"), "{stderr}");
}

/// `aspect build //...` in `root` against basil, with a task history of
/// its own; `config` is the body of the workspace's `config(ctx)`, which
/// picks basil's scenario.
fn build_in(root: &Path, config: &str) -> Command {
    std::fs::write(root.join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::write(root.join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::create_dir(root.join(".aspect")).expect(".aspect");
    std::fs::write(
        root.join(".aspect").join("config.axl"),
        format!(
            "load(\"@aspect//traits.axl\", \"BazelTrait\")\n\ndef config(ctx: ConfigContext):\n{config}"
        ),
    )
    .expect("config.axl");
    let mut cmd = cli_in(root);
    cmd.args(["build", "//..."]).env("BAZEL_REAL", basil_bin());
    cmd
}

/// The CLI to run in the workspace at `root`, of the test's environment
/// alone: its history, credentials and `$HOME` under `root`, no usage
/// report, stdin from nowhere.
fn cli_in(root: &Path) -> Command {
    let mut cmd = common::aspect_command();
    cmd.current_dir(root)
        .env_clear()
        .envs(base_env())
        .env("ASPECT_HISTORY_DIR", root.join("history"))
        .env("ASPECT_CREDENTIALS_FILE", root.join("credentials.json"))
        .env("HOME", root.join("home"))
        .env("DO_NOT_TRACK", "1")
        .stdin(Stdio::null());
    cmd
}

/// The `config(ctx)` body that runs basil's `scenario`.
fn scenario(name: &str) -> String {
    format!("    ctx.traits[BazelTrait].extra_flags.append(\"--scenario={name}\")\n")
}

/// The record of the one run the history in `root` holds.
fn the_record(root: &Path) -> task_record::TaskRecord {
    let runs: Vec<PathBuf> = common::history_entries(&root.join("history"));
    assert_eq!(runs.len(), 1, "one run: {runs:?}");
    task_record::read(&runs[0].join(task_record::FILE_NAME)).expect("its record")
}

/// How long a build against basil gets to reach basil's prompt, and to end
/// once signalled.
const BUILD_DEADLINE: Duration = Duration::from_secs(60);

/// How long the CLI's stderr may stay open once it has exited: a child that
/// outlived it can hold the pipe.
const STDERR_DRAIN: Duration = Duration::from_secs(5);

/// A CLI whose stderr a thread of its own reads, so every wait on it has a
/// deadline. It leads a process group of its own, which a missed deadline
/// kills whole, basil with it.
struct Watched {
    child: Child,
    lines: std::sync::mpsc::Receiver<String>,
    seen: String,
}

impl Watched {
    fn spawn(cmd: Command) -> Self {
        Self::spawn_with_stdout(cmd, Stdio::null())
    }

    /// [`Watched::spawn`], its stdout `stdout`.
    fn spawn_with_stdout(mut cmd: Command, stdout: Stdio) -> Self {
        use std::os::unix::process::CommandExt;
        let mut child = cmd
            .process_group(0)
            .stdout(stdout)
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn aspect-cli");
        let lines = read_lines(child.stderr.take().expect("piped stderr"));
        Self {
            child,
            lines,
            seen: String::new(),
        }
    }

    /// The first line containing `text`, within [`BUILD_DEADLINE`]
    /// ([`read_until`]; lines already read count too).
    fn wait_for(&mut self, text: &str) -> String {
        match read_until(
            &self.lines,
            &mut self.seen,
            text,
            Instant::now() + BUILD_DEADLINE,
        ) {
            Ok(line) => line,
            Err(e) => {
                self.kill();
                panic!("no {text:?} line ({e}):\n{}", self.seen);
            }
        }
    }

    fn signal(&self, signal: libc::c_int) {
        // SAFETY: signalling a child this test spawned and has not reaped.
        assert_eq!(
            unsafe { libc::kill(self.child.id() as libc::pid_t, signal) },
            0
        );
    }

    /// Kill its whole process group, and reap it.
    fn kill(&mut self) {
        // SAFETY: signalling the group this test's child leads.
        unsafe {
            libc::kill(-(self.child.id() as libc::pid_t), libc::SIGKILL);
        }
        let _ = self.child.wait();
    }

    /// Its exit within [`BUILD_DEADLINE`], and all it printed: its stderr
    /// read until it closes, for at most [`STDERR_DRAIN`] more.
    fn finish(self) -> (ExitStatus, String) {
        let (status, seen, _) = self.finish_timed();
        (status, seen)
    }

    /// [`Watched::finish`], with how long it took to exit from this call.
    fn finish_timed(mut self) -> (ExitStatus, String, Duration) {
        let called = Instant::now();
        let deadline = called + BUILD_DEADLINE;
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("waiting for aspect-cli") {
                break status;
            }
            if Instant::now() >= deadline {
                self.kill();
                panic!("aspect-cli did not end:\n{}", self.seen);
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let took = called.elapsed();
        let drained = Instant::now() + STDERR_DRAIN;
        while let Ok(line) = self
            .lines
            .recv_timeout(drained.saturating_duration_since(Instant::now()))
        {
            self.seen.push_str(&line);
            self.seen.push('\n');
        }
        (status, self.seen, took)
    }

    /// Send `signal` to its whole process group, as a terminal does.
    fn signal_group(&self, signal: libc::c_int) {
        // SAFETY: signalling the group this test's child leads.
        assert_eq!(
            unsafe { libc::kill(-(self.child.id() as libc::pid_t), signal) },
            0
        );
    }
}

/// Ctrl+C mid-build: Bazel ends its stream with BuildFinished(INTERRUPTED)
/// and exits 8, the verdict reads `Cancelled`, and the history records the
/// run as cancelled and interrupted, not as a disconnect.
#[test]
fn a_build_ctrl_c_stops_is_recorded_as_interrupted() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut run = Watched::spawn(build_in(dir.path(), &scenario("interrupted")));
    run.wait_for("basil: waiting for interrupt");
    run.signal(libc::SIGINT);
    let (status, seen) = run.finish();
    assert_eq!(status.code(), Some(8), "{seen}");
    assert!(
        seen.contains("\n■ Cancelled build task (exit 8) "),
        "{seen}"
    );
    let record = the_record(dir.path());
    assert_eq!(
        (
            record.exit_code,
            record.cancelled,
            record.conclusion.as_str()
        ),
        (Some(8), true, "Interrupted"),
        "{seen}"
    );
}

/// A SIGINT that reaches the Bazel client alone, before its stream starts:
/// no build event says what happened, the client's exit 8 does, and the
/// history records the run as interrupted, though not cancelled, so the
/// verdict reads `Failed`.
#[test]
fn a_bazel_client_interrupted_on_its_own_is_recorded_as_interrupted() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut run = Watched::spawn(build_in(dir.path(), &scenario("stderr_after_interrupt")));
    let line = run.wait_for("basil: waiting for interrupt");
    let pid: libc::pid_t = line
        .split("pid=")
        .nth(1)
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or_else(|| panic!("no pid in {line:?}"));
    // SAFETY: signalling basil, which runs until it is signalled.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
    let (status, seen) = run.finish();
    assert_eq!(status.code(), Some(8), "{seen}");
    assert!(seen.contains("\n✗ Failed build task (exit 8) "), "{seen}");
    let record = the_record(dir.path());
    assert_eq!(
        (
            record.exit_code,
            record.cancelled,
            record.conclusion.as_str()
        ),
        (Some(8), false, "Interrupted"),
        "{seen}"
    );
}

/// Bazel's server lost mid-build: the stream ends without a BuildFinished
/// and the client exits 37, and the history records the run as that code
/// says, a server crash, rather than a bare disconnect.
#[test]
fn a_build_whose_server_is_lost_is_recorded_as_a_server_crash() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (status, seen) = Watched::spawn(build_in(dir.path(), &scenario("server_lost"))).finish();
    assert_eq!(status.code(), Some(37), "{seen}");
    let record = the_record(dir.path());
    assert_eq!(
        (
            record.exit_code,
            record.cancelled,
            record.conclusion.as_str()
        ),
        (Some(37), false, "Bazel server crashed"),
        "{seen}"
    );
}

/// A task whose post-task hook is still running when Ctrl+C comes: the body
/// had ended with 0.
const HOOKED: &str = r#"
load("@std//time.axl", "sleep")

def _slow(ctx, outcome):
    print("ready")
    sleep(3000)

def _impl(ctx):
    ctx.hooks.post_task(_slow)
    return 0

hooked = task(summary = "Test fixture.", implementation = _impl)
"#;

/// Ctrl+C during a post-task hook, after the body has ended, changes no
/// outcome: the task exits 0 and its record says it was not cancelled.
#[test]
fn a_signal_during_a_post_task_hook_leaves_the_outcome_alone() {
    let run = Run::start(HOOKED, "hooked");
    run.signal(libc::SIGINT);
    let (status, stderr, record) = run.finish_recorded();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(
        (record.exit_code, record.cancelled),
        (Some(0), false),
        "{stderr}"
    );
}

/// A task without history whose build passed with nothing hidden has its
/// temp console folder removed however the run ends: cancelled by Ctrl+C or
/// SIGTERM, which its end still runs for, or by the second Ctrl+C, the
/// backstop that exits without ending the task. A build the signal cut off
/// did not pass, so its folder stays.
#[test]
fn a_signal_leaves_no_temp_console_of_a_passed_build() {
    const PASSED: &str = r#"
load("@std//time.axl", "sleep_iter")

def _impl(ctx):
    build = ctx.bazel.build(flags = ["--scenario=success"])
    build.wait()
    if build.output_log_kept: fail("a passing build's temp log is kept")
    print("ready")
    for _tick in sleep_iter(50):
        if ctx.args.stops and ctx.cancellation.root.cancelled:
            return 1
    return 0

passed = task(summary = "Test fixture.", implementation = _impl, keep_history = False, args = {"stops": args.boolean(default = True)})
"#;
    for (signals, stops, code) in [
        (&[libc::SIGINT][..], true, 1),
        (&[libc::SIGTERM][..], true, 1),
        (&[libc::SIGINT, libc::SIGINT][..], false, 130),
    ] {
        let source = PASSED.replace(
            "default = True",
            if stops {
                "default = True"
            } else {
                "default = False"
            },
        );
        let mut run = Run::start_building(&source, "passed");
        for (i, &signal) in signals.iter().enumerate() {
            if i > 0 {
                run.wait_for("stopping");
            }
            run.signal(signal);
        }
        let (status, stderr, left) = run.finish_with_temp_consoles();
        assert_eq!(status.code(), Some(code), "{signals:?}: {stderr}");
        if !stops {
            assert!(
                stderr.contains("exiting with code 130"),
                "the backstop: {stderr}"
            );
        }
        assert_eq!(left, Vec::<String>::new(), "{signals:?}: {stderr}");
    }
}

/// A build a Ctrl+C interrupted, which Bazel ends with exit 8, failed, so
/// `wait()` keeps its temp console folder: its raw log may hold what went
/// wrong.
#[test]
fn a_build_a_ctrl_c_interrupted_keeps_its_temp_console() {
    const CUT: &str = r#"
def _impl(ctx):
    build = ctx.bazel.build(flags = ["--scenario=stderr_after_interrupt"])
    print("ready")
    build.wait()
    return 0

cut = task(summary = "Test fixture.", implementation = _impl, keep_history = False)
"#;
    let run = Run::start_building(CUT, "cut");
    run.signal(libc::SIGINT);
    let (_status, stderr, left) = run.finish_with_temp_consoles();
    assert_eq!(left.len(), 1, "{stderr}");
}

/// The backstop exits without ending the task. A build still running when
/// it fires (bound to a token of its own, so the first Ctrl+C does not stop
/// it, under a body that ignores the cancel) keeps its temp console folder,
/// and the backstop names its raw log, the one line that points at it. The
/// stops wait for its console to show basil waiting, so the build is running.
#[test]
fn the_backstop_names_the_raw_log_of_a_build_it_cut_off() {
    const RUNNING: &str = r#"
load("@std//time.axl", "sleep_iter")

def _impl(ctx):
    ctx.bazel.build(flags = ["--scenario=stderr_after_interrupt"], cancellation = ctx.cancellation.new())
    print("ready")
    for _tick in sleep_iter(50):
        pass
    return 0

running = task(summary = "Test fixture.", implementation = _impl, keep_history = False)
"#;
    let mut run = Run::start_building(RUNNING, "running");
    run.wait_for("basil: waiting for interrupt");
    run.signal(libc::SIGINT);
    run.wait_for("stopping");
    run.signal(libc::SIGINT);
    let (status, stderr, left) = run.finish_with_temp_consoles();
    assert_eq!(status.code(), Some(130), "{stderr}");
    assert_eq!(left.len(), 1, "kept: {stderr}");
    let line = stderr
        .lines()
        .find(|l| l.starts_with("Bazel's raw log: "))
        .unwrap_or_else(|| panic!("no raw log named: {stderr}"));
    assert!(
        line.contains(&left[0]) && line.ends_with("/console.log"),
        "{line}"
    );
}

/// A build the body never waited for that stopped before the backstop fired
/// (here while a post-task hook ignores the cancel) is no build cut off: its
/// folder goes as a normal end's would, and nothing is named.
#[test]
fn the_backstop_removes_the_folder_of_a_build_that_had_stopped() {
    const STOPPED: &str = r#"
load("@std//time.axl", "sleep_iter")

def _busy(ctx, outcome):
    print("ready")
    for _tick in sleep_iter(50):
        pass

def _impl(ctx):
    ctx.bazel.build(flags = ["--scenario=success"])
    ctx.hooks.post_task(_busy)
    return 0

stopped = task(summary = "Test fixture.", implementation = _impl, keep_history = False)
"#;
    let mut run = Run::start_building(STOPPED, "stopped");
    run.signal(libc::SIGINT);
    run.wait_for("stopping");
    run.signal(libc::SIGINT);
    let (status, stderr, left) = run.finish_with_temp_consoles();
    assert_eq!(status.code(), Some(130), "{stderr}");
    assert_eq!(left, Vec::<String>::new(), "{stderr}");
    assert!(!stderr.contains("raw log"), "{stderr}");
}

/// A task that says so if it ever runs.
const UNSTARTED: &str = r#"
def _impl(ctx):
    print("task body ran")
    return 0

t = task(summary = "Test fixture.", implementation = _impl)
"#;

/// The CLI running `args` in `root`, a workspace with task `t`
/// ([`UNSTARTED`]) and `files` (paths under `root`, and their text), with
/// `env` set over [`cli_in`]'s.
fn start_up_in(
    root: &Path,
    args: &[&str],
    files: &[(&str, &str)],
    env: &[(&str, &str)],
) -> Command {
    std::fs::write(root.join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::create_dir(root.join(".aspect")).expect(".aspect");
    std::fs::write(root.join(".aspect/fixture.axl"), UNSTARTED).expect("fixture");
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("its folder");
        std::fs::write(path, text).expect("a fixture file");
    }
    let mut cmd = cli_in(root);
    cmd.args(args).envs(env.iter().copied());
    cmd
}

/// AXL that says `ready` and then waits, in a blocking call, for longer
/// than any test.
const WAITS: &str = r#"
    print("ready")
    for _ in range(600):
        sleep(100)
"#;

/// A `config.axl` that waits ([`WAITS`]).
fn waiting_config() -> String {
    format!("load(\"@std//time.axl\", \"sleep\")\n\ndef config(ctx):\n{WAITS}")
}

/// How soon a run stopped in its start-up ends, at most: below a task's 5s
/// grace, which a stop with a child alive would have waited out, and loose
/// for loaded machines; the record is what these tests check.
const STARTUP_STOP_WITHIN: Duration = Duration::from_millis(4500);

/// The record of the one run whose history is in `root`, checked as a run
/// a stop ended in start-up `stage`, with `code`, its task never run, and
/// started with the CLI, before it said `ready` at `ready`.
fn assert_stopped_in(root: &Path, stage: &str, code: u8, ready: SystemTime, seen: &str) {
    assert!(!seen.contains("task body ran"), "{stage}: {seen}");
    let runs = common::history_entries(&root.join("history"));
    assert_eq!(runs.len(), 1, "{stage}: one run: {runs:?}\n{seen}");
    let record = the_record(root);
    assert_eq!(
        (
            record.status.as_str(),
            record.exit_code,
            record.cancelled,
            record.stopped_in.as_deref()
        ),
        ("ended", Some(code), true, Some(stage)),
        "{stage}: {seen}"
    );
    // Both are RFC 3339 in UTC to the millisecond, which sort as times do.
    let ready = task_record::timestamp(ready);
    assert!(
        record.started < ready,
        "{stage}: started {} after it was ready at {ready}",
        record.started
    );
}

/// Start `cmd` and wait for its `ready` line: the run, and when it said so.
fn spawn_until_ready(cmd: Command) -> (Watched, SystemTime) {
    let mut run = Watched::spawn(cmd);
    run.wait_for("ready");
    (run, SystemTime::now())
}

/// A stop in each stage of the CLI's start-up, before its task begins
/// (loading the AXL files, running a config, running a feature), ends the
/// run once the processes start-up spawned are gone, rather than after a
/// task's grace (5s, with a child alive): the task never runs, the run exits
/// 130, and the history keeps it as a stopped run, from the CLI's start,
/// with the stage the stop came in ([`STARTUP_STOP_WITHIN`]). The config
/// holds a child, which a Ctrl+C ends; the file that waits while the AXL
/// loads is the last one loaded (the root module's `use_task`), so little
/// is left to load after the stop.
#[test]
fn a_stop_during_start_up_is_recorded_as_stopped_in_its_stage() {
    let load = format!(
        "load(\"@std//time.axl\", \"sleep\")\n\ndef _impl(ctx):\n    return 0\n\n\
         w = task(summary = \"Test fixture.\", implementation = _impl)\n\n\
         def _wait():\n{WAITS}\n_wait()\n"
    );
    let configs = format!(
        "load(\"@std//time.axl\", \"sleep\")\n\ndef config(ctx):\n    \
         ctx.std.process.command(\"sleep\").arg(\"30\").spawn()\n{WAITS}"
    );
    let feature = format!(
        "load(\"@std//time.axl\", \"sleep\")\n\ndef _impl(ctx):\n{WAITS}\n\
         Waits = feature(implementation = _impl, summary = \"Test fixture.\")\n"
    );
    let stages: [(&str, Vec<(&str, &str)>); 3] = [
        (
            "load",
            vec![
                (".aspect/lib/waits.axl", load.as_str()),
                (
                    "MODULE.aspect",
                    "use_task(\".aspect/lib/waits.axl\", \"w\")\n",
                ),
            ],
        ),
        ("configs", vec![(".aspect/config.axl", configs.as_str())]),
        (
            "features",
            vec![
                (".aspect/lib/waits.axl", feature.as_str()),
                (
                    "MODULE.aspect",
                    "use_feature(\".aspect/lib/waits.axl\", \"Waits\")\n",
                ),
            ],
        ),
    ];
    for (stage, files) in stages {
        let dir = tempfile::tempdir().expect("temp dir");
        let (run, ready_at) = spawn_until_ready(start_up_in(dir.path(), &["t"], &files, &[]));
        run.signal(libc::SIGINT);
        let (status, seen, took) = run.finish_timed();
        assert_eq!(status.code(), Some(130), "{stage}: {seen}");
        assert!(
            took < STARTUP_STOP_WITHIN,
            "{stage}: took {took:?} to end: {seen}"
        );
        assert_stopped_in(dir.path(), stage, 130, ready_at, &seen);
    }
}

/// A file whose own code runs long as the AXL loads (a loop at its top
/// level, which never blocks) ends at the evaluator's next check: one
/// Ctrl+C, or a second once the first is seen, end the run at once, and
/// the task, whose file loaded first, is kept as stopped while loading.
#[test]
fn a_stop_ends_a_long_running_file_as_it_loads() {
    let spins = "print(\"ready\")\n\ndef _impl(ctx):\n    return 0\n\n\
                 w = task(summary = \"Test fixture.\", implementation = _impl)\n\n\
                 def _spin():\n    n = 0\n    for i in range(1000000000):\n        n += i\n    \
                 return n\n\n_N = _spin()\n";
    for stops in [1, 2] {
        let dir = tempfile::tempdir().expect("temp dir");
        let (mut run, ready_at) = spawn_until_ready(start_up_in(
            dir.path(),
            &["t"],
            &[
                (".aspect/lib/spins.axl", spins),
                (
                    "MODULE.aspect",
                    "use_task(\".aspect/lib/spins.axl\", \"w\")\n",
                ),
            ],
            &[],
        ));
        stop(&mut run, stops);
        let (status, seen, took) = run.finish_timed();
        assert_eq!(status.code(), Some(130), "{stops} stop(s): {seen}");
        assert!(
            took < STARTUP_STOP_WITHIN,
            "{stops} stop(s): took {took:?} to end: {seen}"
        );
        assert_stopped_in(dir.path(), "load", 130, ready_at, &seen);
    }
}

/// A stop while a file's own code runs long as the AXL loads leaves the
/// files loaded after it to load and register their tasks: the root
/// module's `use_task` files load in declaration order, so `zzz_later.axl`
/// loads after `aaa_spin.axl` is stopped, and the task it defines is still
/// found and its run kept as stopped while loading.
#[test]
fn a_stop_while_a_file_loads_keeps_a_task_loaded_after_it() {
    let spins = "print(\"ready\")\n\ndef _impl(ctx):\n    return 0\n\n\
                 spin = task(summary = \"Test fixture.\", implementation = _impl)\n\n\
                 def _spin():\n    n = 0\n    for i in range(1000000000):\n        n += i\n    \
                 return n\n\n_N = _spin()\n";
    let later = "def _impl(ctx):\n    print(\"task body ran\")\n    return 0\n\n\
                 later = task(summary = \"Test fixture.\", implementation = _impl)\n";
    for attempt in 0..3 {
        let dir = tempfile::tempdir().expect("temp dir");
        let (run, ready_at) = spawn_until_ready(start_up_in(
            dir.path(),
            &["later"],
            &[
                (".aspect/lib/aaa_spin.axl", spins),
                (".aspect/lib/zzz_later.axl", later),
                (
                    "MODULE.aspect",
                    "use_task(\".aspect/lib/aaa_spin.axl\", \"spin\")\n\
                     use_task(\".aspect/lib/zzz_later.axl\", \"later\")\n",
                ),
            ],
            &[],
        ));
        run.signal(libc::SIGINT);
        let (status, seen) = run.finish();
        assert_eq!(status.code(), Some(130), "attempt {attempt}: {seen}");
        assert_stopped_in(dir.path(), "load", 130, ready_at, &seen);
        assert_eq!(the_record(dir.path()).task.kind, "later", "{seen}");
    }
}

/// A stop while a workspace script's own code runs long finds the builtin
/// tasks already registered, as the builtin module loads before the
/// workspace's scripts: `aspect build` is kept as stopped while loading,
/// without loading anything big after the stop.
#[test]
fn a_stop_while_a_script_loads_keeps_a_builtin_task() {
    let spins = "print(\"ready\")\n\n\
                 def _spin():\n    n = 0\n    for i in range(1000000000):\n        n += i\n    \
                 return n\n\n_N = _spin()\n";
    for attempt in 0..3 {
        let dir = tempfile::tempdir().expect("temp dir");
        let (run, ready_at) = spawn_until_ready(start_up_in(
            dir.path(),
            &["build", "//..."],
            &[(".aspect/spin.axl", spins)],
            &[],
        ));
        run.signal(libc::SIGINT);
        let (status, seen, took) = run.finish_timed();
        assert_eq!(status.code(), Some(130), "attempt {attempt}: {seen}");
        assert!(
            took < STARTUP_STOP_WITHIN,
            "attempt {attempt}: took {took:?} to end: {seen}"
        );
        assert_stopped_in(dir.path(), "load", 130, ready_at, &seen);
        assert_eq!(the_record(dir.path()).task.kind, "build", "{seen}");
    }
}

/// A Ctrl+C and a SIGTERM sent together, in either order of arrival: the
/// run is kept as stopped with the code it exits with, that of whichever
/// the CLI noted first.
#[test]
fn two_stops_at_once_during_start_up_record_the_code_the_run_exits_with() {
    for attempt in 0..5 {
        let dir = tempfile::tempdir().expect("temp dir");
        let (run, ready_at) = spawn_until_ready(start_up_in(
            dir.path(),
            &["t"],
            &[(".aspect/config.axl", &waiting_config())],
            &[],
        ));
        let (first, second) = if attempt % 2 == 0 {
            (libc::SIGINT, libc::SIGTERM)
        } else {
            (libc::SIGTERM, libc::SIGINT)
        };
        run.signal(first);
        run.signal(second);
        let (status, seen) = run.finish();
        let code = status.code().expect("an exit code") as u8;
        assert!(code == 130 || code == 143, "attempt {attempt}: {seen}");
        assert_stopped_in(dir.path(), "configs", code, ready_at, &seen);
    }
}

/// A SIGTERM or a hangup during start-up ends the run as a Ctrl+C does,
/// with 143.
#[test]
fn a_sigterm_or_hangup_during_start_up_is_recorded_with_143() {
    let config = waiting_config();
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        let dir = tempfile::tempdir().expect("temp dir");
        let (run, ready_at) = spawn_until_ready(start_up_in(
            dir.path(),
            &["t"],
            &[(".aspect/config.axl", &config)],
            &[],
        ));
        run.signal(signal);
        let (status, seen) = run.finish();
        assert_eq!(status.code(), Some(143), "signal {signal}: {seen}");
        assert_stopped_in(dir.path(), "configs", 143, ready_at, &seen);
    }
}

/// A Ctrl+C to the run's whole process group, as a terminal sends it, ends
/// the child a config waits on at once, while the signal watcher is held
/// back before it records the stop (`ASPECT_TEST_SIGNAL_WATCHER_DELAY_MS`),
/// as a loaded machine holds it: the config goes on as if its child had
/// failed, but the start-up still reads the stop the signal handler noted,
/// so the task never runs and the run is kept as stopped in its configs,
/// not as a run that passed.
#[test]
fn a_stop_that_ends_a_configs_child_still_ends_the_start_up() {
    let config = r#"
def config(ctx):
    child = ctx.std.process.command("sleep").arg("30").spawn()
    print("ready")
    child.wait()
"#;
    let dir = tempfile::tempdir().expect("temp dir");
    let (run, ready_at) = spawn_until_ready(start_up_in(
        dir.path(),
        &["t"],
        &[(".aspect/config.axl", config)],
        &[("ASPECT_TEST_SIGNAL_WATCHER_DELAY_MS", "300")],
    ));
    run.signal_group(libc::SIGINT);
    let (status, seen) = run.finish();
    assert_eq!(status.code(), Some(130), "{seen}");
    assert_stopped_in(dir.path(), "configs", 130, ready_at, &seen);
}

/// A config whose child ignores SIGINT and SIGTERM: one Ctrl+C waits for
/// the child's stop sequence, which ends it with SIGKILL 3s after the stop,
/// while a second stop once the first is seen (a SIGTERM) ends the run at
/// once, the backstop killing the child. Either way the run is kept as
/// stopped in its configs, and exits with the code its record has, the
/// first stop's.
#[test]
fn a_second_ctrl_c_ends_a_start_up_waiting_on_a_stubborn_child() {
    let config = r#"load("@std//time.axl", "sleep")

def config(ctx):
    up = ctx.std.env.current_dir() + "/up"
    ctx.std.process.command("sh").args(["-c", "trap '' INT TERM; touch \"$0\"; exec sleep 30", up]).spawn()
    for _ in range(600):
        if ctx.std.fs.exists(up):
            break
        sleep(10)
    print("ready")
    for _ in range(600):
        sleep(100)
"#;
    const KILLED: &str = "killed 1 child process(es) that were still running";
    for stops in [1, 2] {
        let dir = tempfile::tempdir().expect("temp dir");
        let (mut run, ready_at) = spawn_until_ready(start_up_in(
            dir.path(),
            &["t"],
            &[(".aspect/config.axl", config)],
            &[],
        ));
        run.signal(libc::SIGINT);
        if stops == 2 {
            run.wait_for("stopping");
            run.signal(libc::SIGTERM);
        }
        let (status, seen) = run.finish();
        assert_eq!(status.code(), Some(130), "{stops} stop(s): {seen}");
        assert_eq!(seen.contains(KILLED), stops == 2, "{stops} stop(s): {seen}");
        assert_stopped_in(dir.path(), "configs", 130, ready_at, &seen);
    }
}

/// Send `run` `stops` SIGINTs, at most two, the second once the CLI said it
/// saw the first (`stopping`, which it says once), so the two never merge
/// into one.
fn stop(run: &mut Watched, stops: usize) {
    assert!(stops <= 2, "`stopping` marks the first stop alone");
    for n in 0..stops {
        if n > 0 {
            run.wait_for("stopping");
        }
        run.signal(libc::SIGINT);
    }
}

/// Two Ctrl+Cs during start-up, the second once the first is seen: the
/// second ends what start-up runs at once, and start-up still records the
/// run.
#[test]
fn a_second_ctrl_c_during_start_up_still_records_the_run() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (mut run, ready_at) = spawn_until_ready(start_up_in(
        dir.path(),
        &["t"],
        &[(".aspect/config.axl", &waiting_config())],
        &[],
    ));
    stop(&mut run, 2);
    let (status, seen) = run.finish();
    assert_eq!(status.code(), Some(130), "{seen}");
    assert_stopped_in(dir.path(), "configs", 130, ready_at, &seen);
}

/// A command that runs no task (`aspect version`), stopped while a config
/// runs, prints nothing of its own and exits with the stop's code, keeping
/// no record.
#[test]
fn a_stopped_command_that_runs_no_task_exits_with_the_stop() {
    let dir = tempfile::tempdir().expect("temp dir");
    let stdout_path = dir.path().join("stdout");
    let stdout = std::fs::File::create(&stdout_path).expect("stdout file");
    let mut run = Watched::spawn_with_stdout(
        start_up_in(
            dir.path(),
            &["version"],
            &[(".aspect/config.axl", &waiting_config())],
            &[],
        ),
        stdout.into(),
    );
    run.wait_for("ready");
    run.signal(libc::SIGINT);
    let (status, seen) = run.finish();
    assert_eq!(status.code(), Some(130), "{seen}");
    let printed = std::fs::read_to_string(&stdout_path).expect("stdout");
    assert!(printed.is_empty(), "printed {printed:?}: {seen}");
    assert!(
        common::history_entries(&dir.path().join("history")).is_empty(),
        "{seen}"
    );
}

/// A config's own exit (`ctx.std.process.exit(code, ...)`) that ends
/// start-up after a stop came is the run's end, not the stop, whatever its
/// code, 130 included: its message is printed and the run exits with its
/// code, keeping no record. The config holds a child that ignores the
/// stop, so it reads the cancel before start-up is ended.
#[test]
fn a_configs_own_exit_after_a_stop_keeps_its_code() {
    for code in [3, 130] {
        let config = format!(
            r#"load("@std//time.axl", "sleep")

def config(ctx):
    up = ctx.std.env.current_dir() + "/up"
    ctx.std.process.command("sh").args(["-c", "trap '' INT TERM; touch \"$0\"; exec sleep 30", up]).spawn()
    for _ in range(600):
        if ctx.std.fs.exists(up):
            break
        sleep(10)
    print("ready")
    for _ in range(600):
        if ctx.cancellation.root.cancelled:
            ctx.std.process.exit({code}, "the config gave up")
        sleep(10)
"#
        );
        let dir = tempfile::tempdir().expect("temp dir");
        let (run, _) = spawn_until_ready(start_up_in(
            dir.path(),
            &["t"],
            &[(".aspect/config.axl", &config)],
            &[],
        ));
        run.signal(libc::SIGINT);
        let (status, seen) = run.finish();
        assert_eq!(status.code(), Some(code), "{seen}");
        assert!(seen.contains("the config gave up"), "{seen}");
        assert!(
            common::history_entries(&dir.path().join("history")).is_empty(),
            "{code}: {seen}"
        );
    }
}

/// A run with a task ID an earlier run used, stopped during start-up, keeps
/// no record of its own, as the task would have been refused that ID: the
/// history still holds the one run of it.
#[test]
fn a_stop_during_start_up_adds_no_run_of_a_used_task_id() {
    const ID: &str = "0123abcd-1111-4222-8333-444455556666";
    let id = format!("--task:id={ID}");
    let earlier = tempfile::tempdir().expect("temp dir");
    let (status, seen) =
        Watched::spawn(start_up_in(earlier.path(), &["t", &id], &[], &[])).finish();
    assert_eq!(status.code(), Some(0), "{seen}");
    let history = earlier.path().join("history");
    let dir = tempfile::tempdir().expect("temp dir");
    let (run, _) = spawn_until_ready(start_up_in(
        dir.path(),
        &["t", &id],
        &[(".aspect/config.axl", &waiting_config())],
        &[(
            "ASPECT_HISTORY_DIR",
            history.to_str().expect("a UTF-8 path"),
        )],
    ));
    run.signal(libc::SIGINT);
    let (status, seen) = run.finish();
    assert_eq!(status.code(), Some(130), "{seen}");
    let record = the_record(earlier.path());
    assert_eq!(
        (record.task.id.as_str(), record.exit_code, record.cancelled),
        (ID, Some(0), false),
        "{seen}"
    );
}
