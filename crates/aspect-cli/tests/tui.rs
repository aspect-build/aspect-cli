//! The TUI, from the runtime's side, and the task history it reads.
//!
//! - A bridged child (`ASPECT_BRIDGE` naming its parent, fd 3 the bridge's
//!   write end) reports on fd 3 alone: the messages its task sends, then
//!   what is left of the CLI's own output (`cli`) and `exit`; nothing of it
//!   reaches its stdout or stderr, while its output files keep the run as
//!   any run's. It keeps one record, its command line as typed. Neither the
//!   variable nor the descriptor reaches what it starts. A task that needs
//!   the terminal says so (`terminal`) and runs nothing. It stops itself
//!   once its parent dies or stops reading, never asked twice, and runs
//!   nothing when its parent was gone before it started (one started ahead
//!   for the TUI exits unseen, with no record); its last message is `exit`
//!   with its code and whether it was cancelled.
//! - A task that keeps history and becomes another command (`exec()`)
//!   ends its record first.
//! - `--tui` off a terminal changes nothing a run prints; on one it
//!   says why it is ignored for a task that needs the terminal, or where
//!   the TUI cannot take the terminal; a bad value is a usage error; the
//!   `--tui=false` keeps a bare `aspect` printing the help, and the
//!   user's `"tui": "auto"` leaves a task that keeps no history or writes
//!   for a program to run plainly, once; `--output=json` is a program's only for a task
//!   that takes `--output`; `__tui` cannot be typed.
//! - the TUI on a pseudo-terminal, read through `vt100`: opening and
//!   leaving, the run's process group getting Ctrl+C, stopping its run on a
//!   signal or a hangup, waiting for a run slow to stop, a terminal task
//!   typed, a failed build reopened from the list as it ended, and the
//!   repository's task hooks running around its runs, not around it.
//! - `aspect history list` and `show` print only what they show, and say
//!   when a newer aspect wrote a run they cannot read, or its record does
//!   not read; `list --workspace` takes a root however it is spelled.

#![cfg(unix)]

mod common;

use common::{aspect_cli, base_env};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// A scratch folder, a workspace (a `MODULE.aspect`) or not, with a history
/// folder and a `$HOME` of its own, `seed` given the history to put entries
/// in.
fn scratch(workspace: bool, seed: impl FnOnce(&std::path::Path)) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    if workspace {
        std::fs::write(dir.path().join("MODULE.aspect"), "").expect("MODULE.aspect");
    }
    std::fs::create_dir(dir.path().join("history")).expect("history");
    std::fs::create_dir_all(dir.path().join("home/.aspect")).expect("home");
    seed(&dir.path().join("history"));
    dir
}

/// A scratch workspace whose `.aspect/t.axl` is `axl`, a task file.
fn with_task(axl: &str) -> tempfile::TempDir {
    let dir = scratch(true, |_| {});
    std::fs::create_dir_all(dir.path().join(".aspect")).expect(".aspect");
    std::fs::write(dir.path().join(".aspect/t.axl"), axl).expect("t.axl");
    dir
}

/// This CLI, to run in `dir` ([`scratch`]): its history and `$HOME` the
/// folder's, stdin from nowhere, no coding agent's variables.
fn cli(dir: &std::path::Path) -> Command {
    let mut cmd = Command::new(aspect_cli());
    cmd.current_dir(dir)
        .env_clear()
        .envs(base_env())
        .env("ASPECT_HISTORY_DIR", dir.join("history"))
        .env("HOME", dir.join("home"))
        .stdin(Stdio::null());
    cmd
}

/// `aspect history <args>` run in `dir` ([`scratch`]), with piped stdio.
fn history_in(dir: &std::path::Path, args: &[&str]) -> Output {
    cli(dir)
        .arg("history")
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("running `aspect history {}`: {e}", args.join(" ")))
}

/// The records `dir`'s history keeps.
fn records(dir: &std::path::Path) -> Vec<(std::path::PathBuf, serde_json::Value)> {
    std::fs::read_dir(dir.join("history"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let record = std::fs::read(e.path().join("task.json")).ok()?;
            Some((e.path(), serde_json::from_slice(&record).ok()?))
        })
        .collect()
}

/// `ASPECT_BRIDGE` naming `pid`, the bridge on fd 3, a 100x30 screen.
fn bridge_var(pid: u32) -> String {
    serde_json::json!({"pid": pid, "fd": 3, "cols": 100, "rows": 30}).to_string()
}

/// Put `write`, a bridge's write end, on fd 3 of what `cmd` spawns, left
/// open across the exec, and `cmd` in a process group of its own: a bridged
/// child stops itself with a SIGINT to its own group, which must not reach
/// this test.
fn on_fd_3(cmd: &mut Command, write: &std::io::PipeWriter) {
    let fd = write.as_raw_fd();
    cmd.process_group(0);
    // SAFETY: only dup2 and fcntl, async-signal-safe, between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            let placed = if fd == 3 {
                libc::fcntl(3, libc::F_SETFD, 0)
            } else {
                libc::dup2(fd, 3)
            };
            if placed < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// What a bridge's read end carries until every writer has closed it, read
/// on a thread of its own so a child never waits on a full pipe.
fn read_all(mut read: std::io::PipeReader) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut got = String::new();
        let _ = read.read_to_string(&mut got);
        got
    })
}

/// `aspect <args>` in `dir` as this test's bridged child: its output, and
/// the bridge's messages, one JSON object a line.
fn bridged(dir: &std::path::Path, args: &[&str]) -> (Output, Vec<serde_json::Value>) {
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir);
    cmd.args(args)
        .env("ASPECT_BRIDGE", bridge_var(std::process::id()));
    on_fd_3(&mut cmd, &write);
    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    drop(cmd);
    drop(write);
    let messages = read_all(read);
    let output = wait_output(child, 60);
    let messages = messages.join().expect("bridge reader");
    let parsed = messages
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("{e}: {l:?}")))
        .collect();
    (output, parsed)
}

/// `child`'s output, waited for at most `secs`, else it and its group are
/// killed and the test fails.
fn wait_output(child: std::process::Child, secs: u64) -> Output {
    let pid = child.id() as i32;
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watch = done.clone();
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while !watch.load(std::sync::atomic::Ordering::SeqCst) {
            if Instant::now() >= deadline {
                // SAFETY: a signal to the group this test started.
                unsafe { libc::kill(-pid, libc::SIGKILL) };
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    let output = child.wait_with_output().expect("wait");
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        output.status.code().is_some(),
        "killed past {secs}s: {output:?}"
    );
    output
}

/// Wait at most `secs` for `pid`, no child of this test's (which would
/// stay as a zombie), to be gone, else kill it and its group and fail
/// saying `what`.
fn gone_within(pid: i32, secs: u64, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    // SAFETY: probing a pid this test started.
    while unsafe { libc::kill(pid, 0) } == 0 {
        if Instant::now() >= deadline {
            // SAFETY: signals to a process this test started, and the group
            // it may lead.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
                libc::kill(pid, libc::SIGKILL);
            }
            panic!("{what}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A task that sends a `task` message, writes a line to stderr (`print`)
/// and one to stdout, then waits for nothing.
const SENDER: &str = r#"def _impl(ctx):
    if ctx.std.bridge == None:
        print("no bridge")
        return 1
    ctx.std.bridge.send({"t": "task", "kind": "sender"})
    print("printed line")
    ctx.std.io.stdout.write("stdout line\n")
    return 0

sender = task(keep_history = True, implementation = _impl, summary = "x")
"#;

/// The texts of the CLI lines in `messages`' `cli` messages, in order.
fn cli_texts(messages: &[serde_json::Value]) -> Vec<String> {
    messages
        .iter()
        .filter(|m| m["t"] == "cli")
        .flat_map(|m| m["lines"].as_array().cloned().unwrap_or_default())
        .map(|l| l[0].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// A bridged child's messages go to fd 3 alone: its task's own first, then
/// the CLI's lines (its own, as `[line, links, coloured, seq]`) and `exit`
/// last, nothing of them on its stdout or stderr. Its record is its one,
/// its command line as typed, and its history entry keeps its output and
/// the messages it sent (`ui.jsonl`).
#[test]
fn a_bridged_child_reports_on_its_bridge_alone() {
    let dir = with_task(SENDER);
    let (output, messages) = bridged(dir.path(), &["sender"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{stdout}{stderr}\n{messages:?}"
    );
    assert!(
        stdout.is_empty() && stderr.is_empty(),
        "nothing on stdout or stderr: {stdout:?} {stderr:?}"
    );
    let task_at = messages
        .iter()
        .position(|m| m["t"] == "task" && m["kind"] == "sender")
        .unwrap_or_else(|| panic!("no task message: {messages:?}"));
    assert_eq!(
        messages.last().map(|m| m["t"].clone()),
        Some(serde_json::json!("exit")),
        "{messages:?}"
    );
    // The CLI's lines the task printed come after its own message.
    let cli_at = messages
        .iter()
        .skip(task_at)
        .position(|m| m["t"] == "cli")
        .map(|at| at + task_at)
        .unwrap_or_else(|| panic!("no cli message after the task's: {messages:?}"));
    let lines = cli_texts(&messages);
    for want in ["printed line", "stdout line"] {
        assert!(lines.iter().any(|l| l == want), "{want}: {lines:?}");
    }
    let line = &messages[cli_at]["lines"][0];
    assert!(
        line[1].is_array() && line[2].is_string() && line[3].is_u64(),
        "[line, links, coloured, seq]: {line}"
    );

    let records = records(dir.path());
    assert_eq!(records.len(), 1, "{records:?}");
    let (entry, record) = &records[0];
    let argv: Vec<&str> = record["argv"]
        .as_array()
        .expect("argv")
        .iter()
        .filter_map(|a| a.as_str())
        .collect();
    assert_eq!(argv[1..], ["sender"], "{record}");
    let log = std::fs::read_to_string(entry.join("output.log")).unwrap_or_default();
    assert!(
        log.contains("printed line") && log.contains("stdout line"),
        "{log}"
    );
    let ui = std::fs::read_to_string(entry.join("ui.jsonl")).unwrap_or_default();
    assert!(ui.contains(r#""t":"task""#), "{ui}");
}

/// Neither `ASPECT_BRIDGE` nor the bridge's descriptor reaches what a
/// bridged child starts; and a CLI given the variable with some other
/// process as its parent (the Bazel server's credential helper keeps the
/// client's environment) runs plainly.
#[test]
fn what_a_bridged_child_starts_has_no_bridge() {
    let dir = with_task(
        r#"def _impl(ctx):
    script = 'echo "var=$ASPECT_BRIDGE" > inner.txt; if { true >&3; } 2>/dev/null; then echo fd=open >> inner.txt; else echo fd=closed >> inner.txt; fi'
    return ctx.std.process.command("sh").args(["-c", script]).spawn().wait().code

outer = task(keep_history = True, implementation = _impl, summary = "x")

def _plain(ctx):
    print("plain err")
    return 0 if ctx.std.bridge == None else 1

plain = task(keep_history = True, implementation = _plain, summary = "x")
"#,
    );
    let (output, messages) = bridged(dir.path(), &["outer"]);
    let inner = std::fs::read_to_string(dir.path().join("inner.txt")).unwrap_or_default();
    assert_eq!(output.status.code(), Some(0), "{inner}\n{messages:?}");
    assert_eq!(inner, "var=\nfd=closed\n");

    let output = cli(dir.path())
        .arg("plain")
        .env("ASPECT_BRIDGE", bridge_var(1))
        .output()
        .expect("plain");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("plain err"), "{stderr}");
}

/// A bridged child asked for a task that needs the terminal says so and
/// runs nothing: `{"t": "terminal"}` alone, exit 0, no record.
#[test]
fn a_bridged_terminal_task_asks_for_the_terminal() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.fs.write("ran.txt", "")
    return 0

needs = task(keep_history = True, implementation = _impl, summary = "x", terminal = True)
"#,
    );
    let (output, messages) = bridged(dir.path(), &["needs"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(messages, vec![serde_json::json!({"t": "terminal"})]);
    assert!(!dir.path().join("ran.txt").exists());
    assert!(records(dir.path()).is_empty(), "no record");
}

/// A task that writes `up.txt` once running, then waits to be cancelled.
const SLEEPER: &str = r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    ctx.std.fs.write("up.txt", "")
    for _ in range(600):
        if ctx.cancellation.root.cancelled:
            return 130
        sleep(100)
    return 0

sleeper = task(keep_history = True, implementation = _impl, summary = "x")
"#;

/// Wait at most 60s for `dir/up.txt`.
fn wait_up(dir: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !dir.join("up.txt").exists() {
        assert!(Instant::now() < deadline, "the task never started");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A bridged child whose parent is killed outright stops itself, as an
/// interrupt stops it, its record written.
#[test]
fn a_bridged_child_stops_when_its_parent_dies() {
    let dir = with_task(SLEEPER);
    let (read, write) = std::io::pipe().expect("pipe");
    // A shell stands in as the parent, the bridge on its fd 3, which its
    // child inherits.
    let mut sh = Command::new("/bin/sh");
    sh.args([
        "-c",
        r#"ASPECT_BRIDGE="{\"pid\": $$, \"fd\": 3, \"cols\": 100, \"rows\": 30}" "$0" sleeper > out.txt 2>&1 & echo $! > child.txt; wait"#,
        &aspect_cli(),
    ])
    .current_dir(dir.path())
    .env_clear()
    .envs(base_env())
    .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
    .env("HOME", dir.path().join("home"))
    .stdin(Stdio::null());
    on_fd_3(&mut sh, &write);
    let mut sh = sh.spawn().expect("sh");
    drop(write);
    let messages = read_all(read);
    wait_up(dir.path());
    let pid: i32 = std::fs::read_to_string(dir.path().join("child.txt"))
        .expect("child.txt")
        .trim()
        .parse()
        .expect("pid");
    sh.kill().expect("kill -9");
    let _ = sh.wait();
    gone_within(pid, 30, "the child ran on after its parent died");
    let messages = messages.join().expect("bridge reader");
    let exit = messages
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|m| m["t"] == "exit");
    assert_eq!(
        exit,
        Some(serde_json::json!({"t": "exit", "code": 130, "cancelled": true})),
        "{messages}"
    );
    let records = records(dir.path());
    let record = &records
        .iter()
        .find(|(_, r)| r["task"]["kind"] == "sleeper")
        .unwrap_or_else(|| panic!("{records:?}"))
        .1;
    assert_eq!(
        (&record["status"], &record["cancelled"]),
        (&serde_json::json!("ended"), &serde_json::json!(true)),
        "{record}"
    );
}

/// A bridged child whose parent stops reading the bridge (closes its end)
/// stops itself too.
#[test]
fn a_bridged_child_stops_once_nothing_reads_it() {
    let dir = with_task(SLEEPER);
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("sleeper")
        .env("ASPECT_BRIDGE", bridge_var(std::process::id()))
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    on_fd_3(&mut cmd, &write);
    let mut child = cmd.spawn().expect("spawn");
    drop(write);
    wait_up(dir.path());
    drop(read);
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() >= deadline {
            // SAFETY: a signal to the group this test started.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            let _ = child.wait();
            panic!("the child ran on with nothing reading it");
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(status.code(), Some(130));
}

/// A bridged child already asked to stop (the TUI's SIGINT to its group)
/// whose parent then goes is not asked again: a second would be the hard
/// stop, ending the run before it is done stopping.
#[test]
fn a_bridged_child_asked_to_stop_is_not_asked_again() {
    let dir = with_task(
        r#"def _impl(ctx):
    script = 'trap "sleep 1; exit 0" INT; echo up > up.txt; while :; do sleep 0.1; done'
    ctx.std.process.command("sh").args(["-c", script]).spawn().wait()
    ctx.std.fs.write("done.txt", "done")
    return 130

slow_stop = task(keep_history = True, implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut sh = Command::new("/bin/sh");
    sh.args([
        "-c",
        r#"set -m; ASPECT_BRIDGE="{\"pid\": $$, \"fd\": 3, \"cols\": 100, \"rows\": 30}" "$0" slow-stop > out.txt 2>&1 & p=$!; echo $p; for _ in $(seq 300); do [ -f up.txt ] && break; sleep 0.1; done; kill -INT -$p; sleep 0.3"#,
        &aspect_cli(),
    ])
    .current_dir(dir.path())
    .env_clear()
    .envs(base_env())
    .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
    .env("HOME", dir.path().join("home"))
    .stdin(Stdio::null())
    .stdout(Stdio::piped());
    on_fd_3(&mut sh, &write);
    let sh = sh.spawn().expect("sh");
    drop(write);
    let _messages = read_all(read);
    let output = wait_output(sh, 60);
    let pid: i32 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("the child's pid");
    gone_within(pid, 30, "the child did not stop");
    let out = std::fs::read_to_string(dir.path().join("out.txt")).unwrap_or_default();
    assert!(
        dir.path().join("done.txt").exists(),
        "it was stopped hard:\n{out}"
    );
}

/// Start `aspect sleeper` in `dir` offered a bridge (`extra` added to the
/// offer) by a shell that has exited by the time it starts: named, not its
/// parent, and no process. SIGINT inherited ignored with `ignored`, as a
/// non-interactive shell's `&` job has it. The pid it runs as.
fn orphaned_bridged_child(dir: &std::path::Path, extra: &str, ignored: bool) -> i32 {
    // The child execs the CLI only once the shell that named itself has
    // exited.
    let script = format!(
        r#"{}export ASPECT_BRIDGE="{{\"pid\": $$, \"fd\": 3, \"cols\": 100, \"rows\": 30{extra}}}"; sh -c 'sleep 0.5; exec "$0" sleeper' "$0" > out.txt 2>&1 & echo $!"#,
        if ignored { "" } else { "set -m; " }
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut sh = Command::new("/bin/sh");
    sh.args(["-c", &script, &aspect_cli()])
        .current_dir(dir)
        .env_clear()
        .envs(base_env())
        .env("ASPECT_HISTORY_DIR", dir.join("history"))
        .env("HOME", dir.join("home"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped());
    on_fd_3(&mut sh, &write);
    // SAFETY: signal is async-signal-safe and takes plain values.
    unsafe {
        sh.pre_exec(move || {
            libc::signal(
                libc::SIGINT,
                if ignored {
                    libc::SIG_IGN
                } else {
                    libc::SIG_DFL
                },
            );
            Ok(())
        });
    }
    let sh = sh.spawn().expect("sh");
    drop(write);
    let _messages = read_all(read);
    let output = wait_output(sh, 60);
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("the child's pid")
}

/// A bridged child whose TUI was gone before it started (named, not its
/// parent, and no process) runs nothing of its task, its record written as
/// a stop would end it: ended, cancelled, exit 130. With SIGINT inherited
/// ignored too, as a non-interactive shell's `&` job has it.
#[test]
fn a_bridged_child_whose_parent_is_already_gone_runs_nothing() {
    for ignored in [false, true] {
        let dir = with_task(SLEEPER);
        let pid = orphaned_bridged_child(dir.path(), "", ignored);
        gone_within(pid, 30, "the child ran on unwatched");
        let out = std::fs::read_to_string(dir.path().join("out.txt")).unwrap_or_default();
        assert!(!dir.path().join("up.txt").exists(), "the task ran:\n{out}");
        let records = records(dir.path());
        let record = &records
            .iter()
            .find(|(_, r)| r["task"]["kind"] == "sleeper")
            .unwrap_or_else(|| panic!("no record: {records:?}\n{out}"))
            .1;
        assert_eq!(
            (
                &record["status"],
                &record["exit_code"],
                &record["cancelled"]
            ),
            (
                &serde_json::json!("ended"),
                &serde_json::json!(130),
                &serde_json::json!(true)
            ),
            "ignored={ignored}: {record}\n{out}"
        );
    }
}

/// A child started ahead for the TUI (its offer carrying `go`) whose parent
/// died before it started exits at once, silently: nothing of its task
/// runs, it says nothing, and it writes no record, as nobody asked for the
/// run. Its descriptors are not even looked at.
#[test]
fn a_child_started_ahead_whose_parent_is_gone_exits_unseen() {
    let dir = with_task(SLEEPER);
    let pid = orphaned_bridged_child(dir.path(), r#", \"go\": 4"#, false);
    gone_within(pid, 30, "the child ran on unwatched");
    let out = std::fs::read_to_string(dir.path().join("out.txt")).unwrap_or_default();
    assert!(!dir.path().join("up.txt").exists(), "the task ran:\n{out}");
    assert!(
        out.lines().all(|l| l.contains("not running it")),
        "it said more than why: {out}"
    );
    let kept = records(dir.path());
    assert!(kept.is_empty(), "it kept a record: {kept:?}");
}

/// A stray `ASPECT_BRIDGE` offering a run ahead (a CI env file carrying
/// one) never reads as a pass: the command runs nothing, says why and
/// exits 130.
#[test]
fn a_stray_offer_to_run_ahead_fails() {
    let dir = with_task(SLEEPER);
    let out = cli(dir.path())
        .env(
            "ASPECT_BRIDGE",
            r#"{"pid": 99999, "fd": 3, "cols": 80, "rows": 24, "go": 4}"#,
        )
        .arg("sleeper")
        .output()
        .expect("run");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(130), "{stderr}");
    assert!(stderr.contains("not running it"), "{stderr}");
    assert!(!dir.path().join("up.txt").exists(), "the task ran");
    assert!(records(dir.path()).is_empty());
}

/// `s` with each duration after ` in ` (`in 0ms`, `in 1.2s`) taken out:
/// two runs of one task differ there alone.
fn without_duration(s: &str) -> String {
    let is_duration = |w: &str| {
        let w = w.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
        let digits = w.trim_end_matches(|c: char| c.is_ascii_alphabetic());
        !digits.is_empty()
            && digits.chars().all(|c| c.is_ascii_digit() || c == '.')
            && matches!(&w[digits.len()..], "ms" | "s" | "m")
    };
    s.lines()
        .map(|l| {
            let words: Vec<&str> = l.split(' ').collect();
            words
                .iter()
                .enumerate()
                .map(|(i, w)| {
                    if i > 0 && words[i - 1] == "in" && is_duration(w) {
                        "<duration>"
                    } else {
                        w
                    }
                })
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Off a terminal `--tui` changes nothing: what a run prints, but the
/// closing line's duration, and its exit code are a run's without it, and
/// its record's command line leaves it out.
#[test]
fn tui_off_a_terminal_changes_nothing() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("err line")
    ctx.std.io.stdout.write("out line\n")
    return 3

t = task(keep_history = True, implementation = _impl, summary = "x")
"#,
    );
    let run = |args: &[&str]| {
        let out = cli(dir.path()).args(args).output().expect("aspect t");
        (
            out.status.code(),
            without_duration(&String::from_utf8_lossy(&out.stdout)),
            without_duration(&String::from_utf8_lossy(&out.stderr)),
        )
    };
    let plain = run(&["t"]);
    assert_eq!(plain.0, Some(3), "{plain:?}");
    for args in [
        &["t", "--tui"][..],
        &["--tui", "t"],
        &["t", "--tui=true"],
        &["t", "--tui=false"],
    ] {
        assert_eq!(run(args), plain, "{args:?}");
    }
    for (_, record) in records(dir.path()) {
        let argv = record["argv"].as_array().cloned().unwrap_or_default();
        assert!(
            argv.iter()
                .all(|a| !a.as_str().unwrap_or("").contains("tui")),
            "{record}"
        );
    }
}

/// A `--tui` that is neither true nor false is a usage error, before
/// anything runs.
#[test]
fn tui_takes_true_or_false() {
    let dir = scratch(true, |_| {});
    let out = cli(dir.path())
        .args(["version", "--tui=yes"])
        .output()
        .expect("aspect");
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "error: --tui takes true or false\n"
    );
    assert!(out.stdout.is_empty());
}

/// `aspect <args>` in `dir` on a pseudo-terminal of its own, its session's
/// controlling terminal, `size` (columns, rows), with `env` on top of the
/// base environment; what it wrote once it exited, and its exit code.
fn on_a_pty(
    dir: &std::path::Path,
    args: &[&str],
    size: (u16, u16),
    env: &[(&str, Option<&str>)],
) -> (String, Option<i32>) {
    use std::os::fd::{FromRawFd, OwnedFd};
    let (mut master, mut slave) = (0, 0);
    // SAFETY: openpty fills the two descriptors it returns.
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(rc, 0, "openpty");
    // SAFETY: both are ours from openpty.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    let tty = slave.as_raw_fd();
    let winsize = libc::winsize {
        ws_row: size.1,
        ws_col: size.0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCSWINSZ from a live winsize, on our pty.
    assert_eq!(
        unsafe { libc::ioctl(tty, libc::TIOCSWINSZ as _, &winsize) },
        0
    );
    let mut cmd = cli(dir);
    cmd.args(args)
        .stdin(Stdio::from(slave.try_clone().expect("dup")))
        .stdout(Stdio::from(slave.try_clone().expect("dup")))
        .stderr(Stdio::from(slave.try_clone().expect("dup")));
    for (name, value) in env {
        match value {
            Some(v) => cmd.env(name, v),
            None => cmd.env_remove(name),
        };
    }
    // SAFETY: setsid and ioctl are async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 || libc::ioctl(tty, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(slave);
    let mut screen = std::fs::File::from(master);
    let reader = std::thread::spawn(move || {
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = screen.read(&mut buf) {
            got.extend_from_slice(&buf[..n]);
        }
        got
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() >= deadline {
            for pid in common::descendants(child.id()) {
                // SAFETY: a signal to a process this test started.
                unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            }
            let _ = child.kill();
            let _ = child.wait();
            panic!("aspect {args:?} ran past 60s on a pty");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let got = reader.join().expect("pty reader");
    (String::from_utf8_lossy(&got).into_owned(), status.code())
}

/// On a terminal, `--tui` for a task that needs the terminal says so
/// and runs it plainly.
#[test]
fn tui_for_a_terminal_task_says_it_needs_the_terminal() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("ran plainly")
    return 0

needs = task(keep_history = True, implementation = _impl, summary = "x", terminal = True)
"#,
    );
    let (out, code) = on_a_pty(dir.path(), &["needs", "--tui"], (100, 30), &[]);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains("ignored --tui: aspect needs needs the terminal"),
        "{out}"
    );
    assert!(out.contains("ran plainly"), "{out}");
    let (out, _) = on_a_pty(
        dir.path(),
        &["run", "//:nothing", "--tui"],
        (100, 30),
        &[("BAZEL_REAL", Some("/usr/bin/false"))],
    );
    assert!(
        out.contains("ignored --tui: aspect run needs the terminal"),
        "{out}"
    );
}

/// On a terminal the TUI cannot take, `--tui` says why and the task
/// runs plainly; with the flag left out nothing is said.
#[test]
fn tui_where_it_cannot_take_the_terminal_says_why() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("ran plainly")
    return 0

t = task(keep_history = True, implementation = _impl, summary = "x")
"#,
    );
    for (size, env, why) in [
        (
            (100, 30),
            &[("TERM", Some("dumb"))][..],
            "ignored --tui: TERM is dumb",
        ),
        (
            (100, 30),
            &[("TERM", None)],
            "ignored --tui: TERM is not set",
        ),
        (
            (100, 30),
            &[("CLAUDECODE", Some("1"))],
            "ignored --tui: a coding agent is running this",
        ),
        (
            (39, 30),
            &[],
            "ignored --tui: the terminal is 39x30, under 40x12",
        ),
    ] {
        let (out, code) = on_a_pty(dir.path(), &["t", "--tui"], size, env);
        assert_eq!(code, Some(0), "{env:?}: {out}");
        assert!(out.contains(why), "{env:?}: {out}");
        assert!(out.contains("ran plainly"), "{env:?}: {out}");
        let (out, _) = on_a_pty(dir.path(), &["t"], size, env);
        assert!(!out.contains("--tui"), "{env:?}: {out}");
    }
}

/// The user's `"tui": "auto"` leaves a task that keeps no history,
/// and a run whose output is a program's (`--output=json`), to run
/// plainly, saying nothing, and once only: the child started ahead for
/// the TUI runs nothing. `--tui` typed with `--output=json` says why it
/// is ignored.
#[test]
fn tui_auto_leaves_runs_it_cannot_show() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("ran plainly")
    path = ctx.std.env.current_dir() + "/ran.txt"
    ctx.std.fs.write(path, (ctx.std.fs.read_to_string(path) if ctx.std.fs.exists(path) else "") + "ran\n")
    return 0

unkept = task(implementation = _impl, summary = "x", keep_history = False)
t = task(keep_history = True, implementation = _impl, summary = "x", args = {"output": args.string(default = "text")})
"#,
    );
    std::fs::write(
        dir.path().join("home/.aspect/config.json"),
        r#"{"tui": "auto"}"#,
    )
    .expect("config.json");
    let ran = dir.path().join("ran.txt");
    for args in [
        &["unkept"][..],
        &["t", "--output=json"],
        &["t", "--output", "json"],
    ] {
        let _ = std::fs::remove_file(&ran);
        let (out, code) = on_a_pty(dir.path(), args, (100, 30), &[]);
        assert_eq!(code, Some(0), "{args:?}: {out}");
        assert!(out.contains("ran plainly"), "{args:?}: {out}");
        assert!(!out.contains("--tui"), "{args:?}: {out}");
        // A child started ahead and let go would have run it again by now.
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(
            std::fs::read_to_string(&ran).unwrap_or_default(),
            "ran\n",
            "{args:?}: run once"
        );
    }
    let (out, code) = on_a_pty(dir.path(), &["t", "--output=json", "--tui"], (100, 30), &[]);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains("ignored --tui: --output=json writes for a program"),
        "{out}"
    );
    assert!(out.contains("ran plainly"), "{out}");
}

/// A task that keeps history and becomes another command (`exec()`) ends
/// its record first, as a run that handed over (`handed_over`, and no exit
/// code: the command's own is never known), its output written out whole;
/// an exec that fails leaves it running on, its record ending as the task
/// does.
#[test]
fn a_task_that_execs_ends_its_record_first() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.io.stdout.write("before exec, unended")
    if ctx.args.fail:
        err, _ = catch(lambda: ctx.std.process.command("/nonexistent/program").exec())
        print("went on: %s" % ("failed" if err else "?"))
        return 3
    ctx.std.process.command("sh").args(["-c", "echo replaced > replaced.txt"]).exec()
    return 9

hand = task(keep_history = True, implementation = _impl, summary = "x", args = {"fail": args.boolean()})
"#,
    );
    let out = cli(dir.path()).arg("hand").output().expect("aspect hand");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(dir.path().join("replaced.txt").exists(), "{out:?}");
    let kept = records(dir.path());
    assert_eq!(kept.len(), 1, "{kept:?}");
    let (entry, record) = &kept[0];
    assert_eq!(
        (
            &record["status"],
            record.get("exit_code"),
            &record["handed_over"],
            &record["conclusion"]
        ),
        (
            &serde_json::json!("ended"),
            None,
            &serde_json::json!(true),
            &serde_json::json!("replaced by sh (exec)")
        ),
        "{record}"
    );
    let log = std::fs::read_to_string(entry.join("output.log")).unwrap_or_default();
    assert!(log.contains("before exec, unended"), "{log:?}");

    std::fs::remove_dir_all(entry).expect("clear the history");
    let out = cli(dir.path())
        .args(["hand", "--fail"])
        .output()
        .expect("aspect hand --fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("went on: failed"), "{stderr}");
    let kept = records(dir.path());
    let record = &kept[0].1;
    assert_eq!(
        (
            &record["status"],
            &record["exit_code"],
            record.get("handed_over")
        ),
        (&serde_json::json!("ended"), &serde_json::json!(3), None),
        "{record}"
    );
    assert!(
        !record["conclusion"]
            .as_str()
            .unwrap_or_default()
            .contains("exec"),
        "{record}"
    );
}

/// A bare `aspect` prints the help with `--tui=false`, whatever the
/// user's `"tui"`, and where `--tui` meets a terminal the TUI cannot take,
/// after saying why.
#[test]
fn a_bare_aspect_prints_the_help_where_tui_does_not_open() {
    let dir = scratch(true, |_| {});
    let (out, _) = on_a_pty(dir.path(), &["--tui=false"], (100, 30), &[]);
    assert!(out.contains("programmable task runner"), "{out}");
    assert!(!out.contains("\x1b[?1049h"), "{out}");
    std::fs::write(
        dir.path().join("home/.aspect/config.json"),
        r#"{"tui": "auto"}"#,
    )
    .expect("config.json");
    let (out, _) = on_a_pty(dir.path(), &["--tui=false"], (100, 30), &[]);
    assert!(out.contains("programmable task runner"), "{out}");
    let (out, _) = on_a_pty(dir.path(), &["--tui"], (100, 30), &[("TERM", Some("dumb"))]);
    assert!(out.contains("ignored --tui: TERM is dumb"), "{out}");
    assert!(out.contains("programmable task runner"), "{out}");
}

/// The TUI's internal command cannot be typed, nor does any suggestion
/// name it; a repository's own task named `tui` is its own.
#[test]
fn tuis_internal_command_cannot_be_typed() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("their tui")
    return 0

tui = task(keep_history = True, implementation = _impl, summary = "The repository's own.")
"#,
    );
    let out = cli(dir.path()).arg("__tui").output().expect("aspect __tui");
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unrecognized subcommand '__tui'"),
        "{out:?}"
    );
    for typed in ["tu", "_tui"] {
        let out = cli(dir.path()).arg(typed).output().expect("aspect");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!err.contains("__tui"), "{typed}: {err}");
    }
    let out = cli(dir.path()).arg("tui").output().expect("aspect");
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(err.contains("their tui"), "{err}");
}

/// An entry whose record a newer aspect wrote, of a schema this one skips.
const NEWER: &str = "20261101T000000000Z-00000000-0000-0000-0000-000000000005";

fn seed_newer(history: &std::path::Path) {
    let entry = history.join(NEWER);
    std::fs::create_dir(&entry).expect("entry");
    std::fs::write(
        entry.join("task.json"),
        r#"{"schema": 999, "cli_version": "2099.1.0", "status": "ended"}"#,
    )
    .expect("task.json");
}

#[test]
fn show_names_a_run_a_newer_aspect_wrote() {
    let dir = scratch(true, seed_newer);
    let output = history_in(
        dir.path(),
        &["show", "00000000-0000-0000-0000-000000000005"],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    let want = format!(
        "run 00000000-0000-0000-0000-000000000005 was written by a newer aspect (2099.1.0); upgrade to read it · files: {}",
        dir.path().join("history").join(NEWER).display()
    );
    assert!(stderr.contains(&want), "{stderr}");
}

#[test]
fn list_counts_runs_a_newer_aspect_wrote_and_prints_only_its_list() {
    let dir = scratch(true, seed_newer);
    let output = history_in(dir.path(), &["list", "--builds", "--workspace=."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("1 run from a newer aspect not listed (upgrade to read it)"),
        "{stderr}"
    );
    assert!(
        stdout.starts_with("No runs match in the history at "),
        "{stdout}"
    );
    assert!(
        !stderr.contains("history list task"),
        "no verdict line after list:\n{stderr}"
    );
}

/// A run of `aspect build` in the scratch workspace (the history folder's
/// parent, its links resolved, as the CLI records its root).
fn seed_run(history: &std::path::Path) {
    let workspace = std::fs::canonicalize(history.parent().unwrap()).expect("workspace");
    let entry = history.join("20261102T000000000Z-00000000-0000-0000-0000-000000000006");
    std::fs::create_dir(&entry).expect("entry");
    let record = format!(
        r#"{{"schema": 1, "status": "ended", "cli_version": "", "task": {{"id": "00000000-0000-0000-0000-000000000006", "name": "build", "kind": "build"}}, "pid": 1, "argv": ["aspect", "build", "//..."], "argv_redacted": true, "cwd": {ws:?}, "workspace": {ws:?}, "started": "2026-11-02T00:00:00.000Z", "ended": "2026-11-02T00:00:01.000Z", "duration_ms": 1000, "exit_code": 0}}"#,
        ws = workspace.to_string_lossy()
    );
    std::fs::write(entry.join("task.json"), record).expect("task.json");
}

#[test]
fn list_takes_a_workspace_however_it_is_spelled() {
    let dir = scratch(true, seed_run);
    let links = tempfile::tempdir().expect("temp dir");
    let name = dir
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let link = links.path().join("ws");
    std::os::unix::fs::symlink(dir.path(), &link).expect("link");
    for workspace in [
        ".".to_owned(),
        format!("{}/", dir.path().display()),
        format!("../{name}/"),
        link.display().to_string(),
    ] {
        let output = history_in(dir.path(), &["list", &format!("--workspace={workspace}")]);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stdout.contains("00000000"),
            "--workspace={workspace}: {stdout}{stderr}"
        );
    }
    for filter in ["--workspace=/nowhere", "--kind=test"] {
        let output = history_in(dir.path(), &["list", filter]);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.starts_with("No runs match in the history at "),
            "{filter}: {stdout}"
        );
    }
}

/// `ctx.std.history.count()` counts what `list()` would give with the same
/// filters and no limit.
#[test]
fn count_agrees_with_list() {
    let dir = scratch(true, |h| {
        seed_newer(h);
        seed_run(h);
    });
    std::fs::create_dir_all(dir.path().join(".aspect")).expect(".aspect");
    std::fs::write(
        dir.path().join(".aspect/counter.axl"),
        r#"def _impl(ctx):
    h = ctx.std.history
    h.census()
    for kw in [{}, {"kind": "build"}, {"kind": "test"}, {"outcome": "ok"}, {"outcome": "failed"}, {"builds": True}, {"workspace": "."}]:
        listed = len(h.list(limit = 1000, **kw))
        counted = h.count(**kw)
        if listed != counted:
            fail("%r: list %d, count %d" % (kw, listed, counted))
    print("build runs: %d" % h.count(kind = "build"))
    return 0

counter = task(implementation = _impl, summary = "x", keep_history = False)
"#,
    )
    .expect("counter.axl");
    let out = cli(dir.path()).arg("counter").output().expect("counter");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("build runs: 1"), "{stderr}");
}

#[test]
fn list_counts_newer_runs_only_among_those_it_went_through() {
    let dir = scratch(true, |h| {
        seed_newer(h);
        seed_run(h);
    });
    let note = "1 run from a newer aspect not listed";
    let full = history_in(dir.path(), &["list", "--limit=1"]);
    let stderr = String::from_utf8_lossy(&full.stderr);
    assert!(
        !stderr.contains(note),
        "an older run past the limit: {stderr}"
    );
    let all = history_in(dir.path(), &["list"]);
    let stderr = String::from_utf8_lossy(&all.stderr);
    assert!(stderr.contains(note), "{stderr}");
}

#[test]
fn list_of_this_workspace_outside_one_is_an_error() {
    let dir = scratch(false, seed_run);
    let output = history_in(dir.path(), &["list", "--workspace=."]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("--workspace=. names the workspace you are in, and "),
        "{stderr}"
    );
    assert!(output.stdout.is_empty());
}

#[test]
fn show_says_a_record_does_not_read() {
    let entry = "20261103T000000000Z-00000000-0000-0000-0000-000000000007";
    let dir = scratch(true, |h| {
        std::fs::create_dir(h.join(entry)).expect("entry");
        std::fs::write(h.join(entry).join("task.json"), "not json").expect("task.json");
    });
    let output = history_in(
        dir.path(),
        &["show", "00000000-0000-0000-0000-000000000007"],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    let want = format!(
        "run 00000000-0000-0000-0000-000000000007's record does not read (task.json damaged, or not written yet) · files: {}",
        dir.path().join("history").join(entry).display()
    );
    assert!(stderr.contains(&want), "{stderr}");
}

#[test]
fn show_says_why_a_test_log_is_missing_from_the_index() {
    let entry = "20261104T000000000Z-00000000-0000-0000-0000-000000000008";
    for (not_kept, want) in [
        (
            r#"{"not_local": 0, "failed": 1}"#,
            "test log not kept in the history (it could not be kept)",
        ),
        (
            r#"{"not_local": 1, "failed": 0}"#,
            "test log not kept in the history (not on this machine: only in the remote cache)",
        ),
        (
            r#"{"not_local": 1, "failed": 1}"#,
            "test log not kept in the history\n",
        ),
    ] {
        let dir = scratch(true, |h| {
            let folder = h.join(entry).join("bazel/1");
            std::fs::create_dir_all(&folder).expect("entry");
            std::fs::write(
                folder.join("testlogs.json"),
                format!(r#"{{"tests": [], "not_kept": {not_kept}}}"#),
            )
            .expect("testlogs.json");
            let record = r#"{"schema": 1, "status": "ended", "cli_version": "", "task": {"id": "00000000-0000-0000-0000-000000000008", "name": "test", "kind": "test"}, "pid": 1, "argv": ["aspect", "test", "//t:t"], "argv_redacted": true, "cwd": "/w", "started": "2026-11-04T00:00:00.000Z", "ended": "2026-11-04T00:00:01.000Z", "duration_ms": 1000, "exit_code": 3, "bazel": [{"command": "test", "patterns": ["//t:t"], "flags": [], "folder": "bazel/1", "started": "2026-11-04T00:00:00.000Z", "exit_code": 3, "summary": {"invocation_id": "", "targets_configured": 1, "targets_built": 0, "targets_failed": 0, "targets_skipped": 0, "tests_passed": 0, "tests_flaky": 0, "tests_failed": 1, "failures": [{"kind": "test", "label": "//t:t", "detail": "attempt 1"}], "failures_not_listed": 0}}]}"#;
            std::fs::write(h.join(entry).join("task.json"), record).expect("task.json");
        });
        let output = history_in(
            dir.path(),
            &["show", "00000000-0000-0000-0000-000000000008"],
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stdout.contains(want), "{not_kept}: {stdout}{stderr}");
    }
}

#[test]
fn show_takes_a_cut_index_as_saying_nothing() {
    let entry = "20261105T000000000Z-00000000-0000-0000-0000-000000000009";
    let dir = scratch(true, |h| {
        let folder = h.join(entry).join("bazel/1");
        std::fs::create_dir_all(&folder).expect("entry");
        // Past what is read, its end a line that parses on its own: a cut
        // read would take that line for the whole index.
        let padding = "x".repeat(2 << 20);
        std::fs::write(
            folder.join("testlogs.json"),
            format!("{{\"tests\": [], \"pad\": \"{padding}\"}}\n{{\"not_kept\": {{\"not_local\": 0, \"failed\": 1}}}}"),
        )
        .expect("testlogs.json");
        let record = r#"{"schema": 1, "status": "ended", "cli_version": "", "task": {"id": "00000000-0000-0000-0000-000000000009", "name": "test", "kind": "test"}, "pid": 1, "argv": ["aspect", "test", "//t:t"], "argv_redacted": true, "cwd": "/w", "started": "2026-11-05T00:00:00.000Z", "ended": "2026-11-05T00:00:01.000Z", "duration_ms": 1000, "exit_code": 3, "bazel": [{"command": "test", "patterns": ["//t:t"], "flags": [], "folder": "bazel/1", "started": "2026-11-05T00:00:00.000Z", "exit_code": 3, "summary": {"invocation_id": "", "targets_configured": 1, "targets_built": 0, "targets_failed": 0, "targets_skipped": 0, "tests_passed": 0, "tests_flaky": 0, "tests_failed": 1, "failures": [{"kind": "test", "label": "//t:t", "detail": "attempt 1"}], "failures_not_listed": 0}}]}"#;
        std::fs::write(h.join(entry).join("task.json"), record).expect("task.json");
    });
    let output = history_in(
        dir.path(),
        &["show", "00000000-0000-0000-0000-000000000009"],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("test log not kept in the history\n"),
        "{stdout}"
    );
}

/// A run's kept console that is there but cannot be opened (mode 000) is an
/// error saying why, not a console never kept; one that is not there is
/// none.
#[test]
fn read_output_says_why_a_kept_console_does_not_open() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch(true, seed_run);
    std::fs::create_dir_all(dir.path().join(".aspect")).expect(".aspect");
    std::fs::write(
        dir.path().join(".aspect/reader.axl"),
        r#"def _impl(ctx):
    record = ctx.std.history.get("00000000-0000-0000-0000-000000000006")
    print("read %r" % (ctx.std.history.read_output(record) != None))
    return 0

reader = task(keep_history = True, implementation = _impl, summary = "x")
"#,
    )
    .expect("reader.axl");
    let entry = dir
        .path()
        .join("history/20261102T000000000Z-00000000-0000-0000-0000-000000000006");
    let run = || {
        let out = cli(dir.path())
            .arg("reader")
            .output()
            .expect("aspect reader");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let missing = run();
    assert!(missing.contains("read False"), "{missing}");

    let console = entry.join("output.ansi");
    std::fs::write(&console, "a line\n").expect("output.ansi");
    std::fs::set_permissions(&console, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    if std::fs::File::open(&console).is_ok() {
        // Run as root, which opens it anyway: nothing to tell apart here.
        return;
    }
    let denied = run();
    assert!(
        denied.contains("output.ansi: Permission denied")
            && !denied.contains("read True")
            && !denied.contains("read False"),
        "{denied}"
    );
}

/// A task's run is traced as `execute.task`, with its name, kind, ID and
/// exit code (`OTEL_TRACES_EXPORTER=console` prints each span as it ends).
#[test]
fn a_task_run_is_traced_as_execute_task() {
    let dir = with_task(
        "def _impl(ctx):\n    return 0\n\nt = task(implementation = _impl, summary = \"x\")\n",
    );
    let out = cli(dir.path())
        .arg("t")
        .env("OTEL_TRACES_EXPORTER", "console")
        .output()
        .expect("aspect t");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let span = stderr
        .lines()
        .find(|l| l.starts_with("span execute.task "))
        .unwrap_or_else(|| panic!("no execute.task span:\n{stderr}"));
    for field in ["task_name=", "task=t ", "task_id=", "exit_code=0"] {
        assert!(span.contains(field), "{field} missing from {span:?}");
    }
}

/// Tasks for driving the TUI itself, no Bazel among them: `lines` prints
/// three lines and exits with `--code`; `waits` waits until stopped (a
/// `sleep` child of its own it reports the pid of), then exits 1; `term`
/// needs the terminal and prints what it ran with.
const DRIVEN: &str = r#"
load("@std//time.axl", "sleep")

def _lines(ctx):
    for i in range(3):
        print("line %d of the run" % i)
    return int(ctx.args.code)

lines = task(keep_history = True, implementation = _lines, summary = "x", args = {"code": args.string(default = "0")})

def _waits(ctx):
    here = ctx.std.env.current_dir()
    script = 'trap "echo trapped > %s/int.mark; exit 0" INT; while :; do sleep 0.1; done' % here
    child = ctx.std.process.command("sh").args(["-c", script]).spawn()
    ctx.std.fs.write(here + "/sleep.pid", str(child.id()))
    print("waiting for a stop")
    child.wait()
    return 1

waits = task(keep_history = True, implementation = _waits, summary = "x")

def _slow_stop(ctx):
    # Asked to stop, it goes on until its body is ended (5s, with a child
    # alive that stops for no signal), then its defer takes 2s more: 7s.
    ctx.defer(sleep, 2000)
    ctx.std.process.command("sh").args(["-c", "trap '' INT TERM; exec sleep 8"]).spawn(cancellation = ctx.cancellation.new())
    print("waiting for a stop")
    for _ in range(600):
        sleep(100)
    return 1

slow_stop = task(keep_history = True, implementation = _slow_stop, summary = "x")

def _term(ctx):
    print("term ran with stdin a tty: %s" % ctx.std.io.stdin.is_tty)
    return 4

term = task(keep_history = True, implementation = _term, summary = "x", terminal = True)
"#;

/// How much longer than its own figure a session waits: a CI runner under
/// load starts each CLI far slower than a laptop.
const SLOW: u64 = 4;

/// The TUI on a pseudo-terminal of its own, driven key by key: what it drew
/// read through a terminal emulator (`vt100`), so a test asks for the
/// screen as a person sees it.
struct Session {
    /// One session at a time: each runs the TUI, a child CLI and their
    /// builtins at once, which a loaded machine does slowly.
    _alone: std::sync::MutexGuard<'static, ()>,
    child: std::process::Child,
    master: Option<std::fs::File>,
    closing: std::sync::Arc<std::sync::atomic::AtomicBool>,
    parser: std::sync::Arc<std::sync::Mutex<vt100::Parser>>,
    raw: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl Session {
    /// `aspect <args>` in `dir` on a 120x30 terminal, `env` on top of the
    /// base environment.
    fn start(dir: &std::path::Path, args: &[&str], env: &[(&str, &str)]) -> Session {
        use std::os::fd::{FromRawFd, OwnedFd};
        static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let alone = ALONE.lock().unwrap_or_else(|p| p.into_inner());
        let (mut master, mut slave) = (0, 0);
        // SAFETY: openpty fills the two descriptors it returns.
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        assert_eq!(rc, 0, "openpty");
        // SAFETY: both are ours from openpty.
        let (master, slave) =
            unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        // The terminal's master end stays this test's alone, so closing it
        // hangs the terminal up.
        // SAFETY: fcntl on a descriptor this test owns.
        unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
        let tty = slave.as_raw_fd();
        let winsize = libc::winsize {
            ws_row: 30,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCSWINSZ from a live winsize, on our pty.
        assert_eq!(
            unsafe { libc::ioctl(tty, libc::TIOCSWINSZ as _, &winsize) },
            0
        );
        let mut cmd = cli(dir);
        cmd.args(args)
            .env("TERM", "xterm-256color")
            .stdin(Stdio::from(slave.try_clone().expect("dup")))
            .stdout(Stdio::from(slave.try_clone().expect("dup")))
            .stderr(Stdio::from(slave.try_clone().expect("dup")));
        for (name, value) in env {
            cmd.env(name, value);
        }
        // SAFETY: setsid and ioctl are async-signal-safe.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setsid() < 0 || libc::ioctl(tty, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().expect("spawn");
        drop(cmd);
        drop(slave);
        let master = std::fs::File::from(master);
        let parser = std::sync::Arc::new(std::sync::Mutex::new(vt100::Parser::new(30, 120, 0)));
        let raw = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut screen = master.try_clone().expect("dup master");
        let (p, r) = (parser.clone(), raw.clone());
        let closing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = closing.clone();
        let reader = std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            // Polled, so a hang-up closes this copy of the terminal too.
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let mut fds = libc::pollfd {
                    fd: screen.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: poll of one descriptor this thread owns.
                if unsafe { libc::poll(&mut fds, 1, 100) } <= 0 {
                    continue;
                }
                match screen.read(&mut buf) {
                    Ok(n @ 1..) => {
                        p.lock().unwrap().process(&buf[..n]);
                        r.lock().unwrap().extend_from_slice(&buf[..n]);
                    }
                    _ => break,
                }
            }
        });
        Session {
            _alone: alone,
            child,
            master: Some(master),
            closing,
            parser,
            raw,
            reader: Some(reader),
        }
    }

    fn screen(&self) -> String {
        self.parser.lock().unwrap().screen().contents()
    }

    fn keys(&mut self, keys: &str) {
        use std::io::Write;
        self.master
            .as_ref()
            .expect("the terminal")
            .write_all(keys.as_bytes())
            .expect("keys");
        std::thread::sleep(Duration::from_millis(150));
    }

    /// Wait up to `secs` for the screen to show `want`.
    fn wait_for(&self, want: &str, secs: u64) {
        let deadline = Instant::now() + Duration::from_secs(secs * SLOW);
        while Instant::now() < deadline {
            if self.screen().contains(want) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "{want:?} never showed:\n{}\n{}",
            self.screen(),
            self.processes()
        );
    }

    /// What the TUI runs, as `ps` sees it (a stopped one shows `T`), for a
    /// failure to say.
    fn processes(&self) -> String {
        let mut pids = vec![self.child.id()];
        pids.extend(common::descendants(self.child.id()));
        let list = pids.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        Command::new("ps")
            .args(["-o", "pid,ppid,pgid,stat,etime,args", "-p", &list.join(",")])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }

    fn signal(&self, signal: i32) {
        // SAFETY: a signal to a process this test started.
        unsafe { libc::kill(self.child.id() as i32, signal) };
    }

    /// Its exit code once it exited, within `secs`, and what it wrote; its
    /// whole tree killed if it did not.
    fn exit(mut self, secs: u64) -> (Option<i32>, String) {
        let deadline = Instant::now() + Duration::from_secs(secs * SLOW);
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                break status;
            }
            if Instant::now() >= deadline {
                for pid in common::descendants(self.child.id()) {
                    // SAFETY: a signal to a process this test started.
                    unsafe { libc::kill(pid as i32, libc::SIGKILL) };
                }
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("The TUI ran past {secs}s:\n{}", self.screen());
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        drop(self.master.take());
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        let written = String::from_utf8_lossy(&self.raw.lock().unwrap()).into_owned();
        (status.code(), written)
    }
}

impl Session {
    /// Close the terminal, as closing its window does.
    fn hang_up(&mut self) {
        drop(self.master.take());
        self.closing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for Session {
    /// A test that failed leaves nothing of what it started running.
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            for pid in common::descendants(self.child.id()) {
                // SAFETY: a signal to a process this test started.
                unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// How each run the history keeps ended, newest first: `running`, else
/// `cancelled` (cancelled and a non-zero exit, as every surface reads it),
/// `ok` or `failed`.
fn outcomes(dir: &std::path::Path) -> Vec<String> {
    let mut all: Vec<(String, String)> = records(dir)
        .into_iter()
        .map(|(_, r)| {
            let code = r["exit_code"].as_i64();
            let ended = if r["status"] == "running" {
                "running"
            } else if r["cancelled"] == true && code != Some(0) {
                "cancelled"
            } else if code == Some(0) {
                "ok"
            } else {
                "failed"
            };
            (
                r["started"].as_str().unwrap_or("").to_owned(),
                ended.to_owned(),
            )
        })
        .collect();
    all.sort();
    all.into_iter().rev().map(|(_, o)| o).collect()
}

/// A bare `aspect` on a person's terminal opens the TUI on the runs list,
/// the prompt holding the keys, whatever the user's `"tui"`; Ctrl+D
/// leaves with 0, as does Ctrl+C twice at an empty prompt, and the
/// terminal is back on the main screen.
#[test]
fn a_bare_aspect_opens_tui() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for(" aspect · ", 30);
    s.wait_for("No runs yet", 5);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
    assert!(
        written.contains("\x1b[?1049h") && written.contains("\x1b[?1049l"),
        "the main screen back: {written:?}"
    );

    for mode in ["off", "auto"] {
        std::fs::write(
            dir.path().join("home/.aspect/config.json"),
            format!(r#"{{"tui": "{mode}"}}"#),
        )
        .expect("config.json");
        let mut s = Session::start(dir.path(), &[], &[]);
        s.wait_for(" aspect · ", 30);
        s.keys("\x03");
        s.keys("\x03");
        let (code, _) = s.exit(30);
        assert_eq!(code, Some(0), "{mode}");
    }
}

/// `--tui`, before the task or after it, runs the command at once and
/// shows it, as does a command alone under the user's `"tui": "auto"`;
/// once it ended and the TUI is left, it exits with that run's code and
/// writes the run's line to the scrollback. After `--` it is the task's
/// own argument. A command alone runs plainly by default (`"off"`), and
/// under `"auto"` with `--tui=false`.
#[test]
fn tui_runs_the_command_and_exits_with_its_code() {
    let dir = with_task(DRIVEN);
    let config = dir.path().join("home/.aspect/config.json");
    for (args, mode) in [
        (&["lines", "--code=3", "--tui"][..], "off"),
        (&["--tui", "lines", "--code=3"][..], "off"),
        (&["lines", "--code=3"][..], "auto"),
    ] {
        std::fs::write(&config, format!(r#"{{"tui": "{mode}"}}"#)).expect("config.json");
        let mut s = Session::start(dir.path(), args, &[]);
        s.wait_for("line 2 of the run", 30);
        s.wait_for("exit 3", 30);
        s.keys("\x1b");
        // The keys go to the screen before the next is sent, which in one
        // read with the Esc would be Alt+ that key.
        s.wait_for("keys: screen", 30);
        s.keys("q");
        let (code, written) = s.exit(30);
        assert_eq!(code, Some(3), "{args:?}: {written}");
        assert!(
            written.contains("✗ exit 3\x1b[0m · lines --code=3 ·"),
            "{written}"
        );
    }
    let (out, code) = on_a_pty(
        dir.path(),
        &["lines", "--code=0", "--", "--tui"],
        (100, 30),
        &[],
    );
    assert!(!out.contains("\x1b[?1049h"), "after --, no screen: {out}");
    assert_ne!(code, Some(0), "an argument the task does not take: {out}");
    for (args, mode) in [
        (&["lines", "--code=0"][..], "off"),
        (&["lines", "--code=0", "--tui=false"][..], "auto"),
    ] {
        std::fs::write(&config, format!(r#"{{"tui": "{mode}"}}"#)).expect("config.json");
        let (out, code) = on_a_pty(dir.path(), args, (100, 30), &[]);
        assert!(!out.contains("\x1b[?1049h"), "{args:?} {mode}: {out}");
        assert_eq!(code, Some(0), "{args:?} {mode}: {out}");
    }
    assert_eq!(outcomes(dir.path()).len(), 5, "one record a run");
}

/// Ctrl+C with a run going reaches the run's whole process group, as a
/// terminal's would: the shell the run started gets the SIGINT itself (its
/// trap marks it), rather than the run's own stop after a SIGINT to the
/// run alone; the run reads cancelled, and `q` leaves with its code.
#[test]
fn ctrl_c_stops_the_run_going() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &["waits", "--tui"], &[]);
    s.wait_for("waiting for a stop", 30);
    let pid: i32 = std::fs::read_to_string(dir.path().join("sleep.pid"))
        .expect("sleep.pid")
        .trim()
        .parse()
        .expect("pid");
    s.keys("\x03");
    s.wait_for("cancelled", 30);
    gone_within(pid, 10, "the run's shell");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("int.mark")).unwrap_or_default(),
        "trapped\n",
        "the run's shell got the SIGINT"
    );
    s.keys("\x1b");
    // The keys go to the screen before the next is sent, which in one
    // read with the Esc would be Alt+ that key.
    s.wait_for("keys: screen", 30);
    s.keys("q");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(1), "{written}");
    assert_eq!(outcomes(dir.path()), ["cancelled"]);
}

/// `q` with a run going asks first; a second stops the run, and the TUI
/// leaves with its code once it has.
#[test]
fn q_with_a_run_going_asks_then_stops_it() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &["waits", "--tui"], &[]);
    s.wait_for("waiting for a stop", 30);
    s.keys("\x1b");
    // The keys go to the screen before the next is sent, which in one
    // read with the Esc would be Alt+ that key.
    s.wait_for("keys: screen", 30);
    s.keys("q");
    s.wait_for("q again stops", 5);
    s.keys("q");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(1), "{written}");
    assert_eq!(outcomes(dir.path()), ["cancelled"]);
}

/// Told to stop (SIGTERM, a hangup), the TUI asks its run to stop once,
/// waits for it and exits with the signal's code, or opened for that run
/// (`--tui`), with the run's; killed outright, its run stops itself.
#[test]
fn tui_told_to_stop_stops_its_run() {
    for (signal, want) in [(libc::SIGTERM, 143), (libc::SIGHUP, 143)] {
        let dir = with_task(DRIVEN);
        let mut s = Session::start(dir.path(), &[], &[]);
        s.wait_for(" aspect · ", 30);
        s.keys("waits\r");
        s.wait_for("waiting for a stop", 30);
        s.signal(signal);
        let (code, written) = s.exit(30);
        assert_eq!(code, Some(want), "signal {signal}: {written}");
        assert_eq!(outcomes(dir.path()), ["cancelled"], "signal {signal}");
    }
    let dir = with_task(DRIVEN);
    let s = Session::start(dir.path(), &["waits", "--tui"], &[]);
    s.wait_for("waiting for a stop", 30);
    s.signal(libc::SIGTERM);
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(1), "the run's own: {written}");
    assert_eq!(outcomes(dir.path()), ["cancelled"]);
    let dir = with_task(DRIVEN);
    // A TUI killed outright cannot remove its run's folder (`aspect gc`
    // sweeps it): in the test's own temp dir.
    let tmp = dir.path().join("tmp");
    std::fs::create_dir_all(&tmp).expect("tmp");
    let s = Session::start(
        dir.path(),
        &["waits", "--tui"],
        &[("TMPDIR", tmp.to_str().expect("utf-8"))],
    );
    s.wait_for("waiting for a stop", 30);
    let pid: i32 = std::fs::read_to_string(dir.path().join("sleep.pid"))
        .expect("sleep.pid")
        .trim()
        .parse()
        .expect("pid");
    s.signal(libc::SIGKILL);
    let _ = s.exit(10);
    gone_within(pid, 20, "the run's shell once the TUI was killed");
    let deadline = Instant::now() + Duration::from_secs(20);
    while outcomes(dir.path()) != ["cancelled"] && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(outcomes(dir.path()), ["cancelled"]);
}

/// `text` without its colour (SGR) sequences.
fn without_sgr(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("\x1b[") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        match after.find(|c: char| !(c.is_ascii_digit() || c == ';')) {
            Some(end) if after[end..].starts_with('m') => rest = &after[end + 1..],
            _ => {
                out.push_str("\x1b[");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Told to stop (SIGTERM) with a run typed at its prompt that takes 7s to
/// stop once asked, the TUI waits for it, past its own grace, rather than
/// ending itself or killing the run: the run's record ends cancelled, and
/// the TUI exits 143 with no error of its own.
#[test]
fn tui_waits_for_a_run_slow_to_stop() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for(" aspect · ", 30);
    s.keys("slow-stop\r");
    s.wait_for("waiting for a stop", 30);
    let asked = Instant::now();
    s.signal(libc::SIGTERM);
    let (code, written) = s.exit(30);
    assert!(
        asked.elapsed() >= Duration::from_secs(6),
        "The TUI left before its run stopped: {written}"
    );
    assert_eq!(code, Some(143), "{written}");
    let shown = without_sgr(&written);
    assert!(!shown.contains("ERROR: terminated"), "{shown}");
    assert!(!shown.contains("killed"), "{shown}");
    assert_eq!(outcomes(dir.path()), ["cancelled"]);
}

/// A task that needs the terminal, typed at the prompt, gets it: the TUI
/// gives the terminal back and becomes it, its exit code the TUI's, with
/// one record of it.
#[test]
fn a_terminal_task_typed_becomes_it() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for(" aspect · ", 30);
    s.keys("term\r");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(4), "{written}");
    let after = written.rsplit("\x1b[?1049l").next().unwrap_or("");
    assert!(
        after.contains("term ran with stdin a tty: True"),
        "{written}"
    );
    assert_eq!(outcomes(dir.path()).len(), 1);
}

/// `screen` as a test compares it: each run's age (`just now`, `3m ago`),
/// which turns at a minute, masked, and runs of spaces as one, since a
/// shorter age moves what follows it.
fn without_age(screen: &str) -> String {
    screen
        .lines()
        .map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            let mut out = vec![];
            let mut i = 0;
            while i < words.len() {
                let unit_ago = words.get(i + 1) == Some(&"ago")
                    && words[i].ends_with('m')
                    && words[i][..words[i].len() - 1]
                        .chars()
                        .all(|c| c.is_ascii_digit());
                if (words[i] == "just" && words.get(i + 1) == Some(&"now")) || unit_ago {
                    out.push("<age>");
                    i += 2;
                } else {
                    out.push(words[i]);
                    i += 1;
                }
            }
            out.join(" ")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// A failed build's last screen live is the screen it opens to from the
/// runs list once another run went after it, read back from what it sent:
/// basil plays Bazel, an action failing with its stderr, a failed test and
/// Bazel's own lines.
#[test]
fn a_run_reopened_reads_as_it_ended() {
    let dir = with_task(DRIVEN);
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::write(
        dir.path().join(".aspect/config.axl"),
        format!(
            r#"load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    ctx.traits[BazelTrait].extra_flags.append("--scenario=action_and_test_logs_console")
    ctx.traits[BazelTrait].extra_flags.append("--basil-scratch={}")
"#,
            dir.path().join("basil").display()
        ),
    )
    .expect("config.axl");
    let credentials = dir.path().join("credentials.json");
    let env = [
        ("BAZEL_REAL", common::basil_bin()),
        (
            "ASPECT_CREDENTIALS_FILE",
            credentials.to_str().expect("utf-8"),
        ),
    ];
    let mut s = Session::start(dir.path(), &["build", "//pkg:all", "--tui"], &env);
    s.wait_for("exit 1", 30);
    std::thread::sleep(Duration::from_millis(300));
    let live = s.screen();
    s.keys("lines --code=0\r");
    s.wait_for("✔ aspect lines", 30);
    s.keys("\x1b");
    // The keys go to the screen before the next is sent, which in one
    // read with the Esc would be Alt+ that key.
    s.wait_for("keys: screen", 30);
    s.keys("\x1b");
    s.wait_for("Builds", 10);
    s.keys("\r");
    s.wait_for("exit 1", 10);
    std::thread::sleep(Duration::from_millis(300));
    let reopened = s.screen();
    let above = |screen: &str| -> String {
        let rows: Vec<&str> = screen.lines().collect();
        without_age(&rows[..rows.len().saturating_sub(3)].join("\n"))
    };
    assert!(above(&live).contains("//pkg:broken"), "{live}");
    assert_eq!(above(&reopened), above(&live));
    s.keys("q");
    let (code, _) = s.exit(30);
    assert_eq!(code, Some(1));
}

/// Its terminal closed (the window shut), the TUI stops its run, waits
/// for it and exits, rather than waiting on a terminal that is gone.
#[test]
fn tui_whose_terminal_closes_stops_its_run() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for(" aspect · ", 30);
    s.keys("waits\r");
    s.wait_for("waiting for a stop", 30);
    let pid: i32 = std::fs::read_to_string(dir.path().join("sleep.pid"))
        .expect("sleep.pid")
        .trim()
        .parse()
        .expect("pid");
    s.hang_up();
    let (code, _) = s.exit(30);
    assert_eq!(code, Some(143));
    gone_within(pid, 10, "the run's shell");
    assert_eq!(outcomes(dir.path()), ["cancelled"]);
}

/// The repository's task hooks (`ctx.hooks` from `config.axl`) run around
/// the run the TUI shows, in that run's own process, never around the TUI
/// itself.
#[test]
fn config_task_hooks_run_around_the_run_not_tui() {
    let dir = with_task(DRIVEN);
    std::fs::write(
        dir.path().join(".aspect/config.axl"),
        r#"def _note(ctx, what):
    ctx.std.fs.try_append(ctx.std.env.current_dir() + "/hooks.txt", what + " " + ctx.task.kind + "\n")

def config(ctx):
    ctx.hooks.pre_task(lambda c: _note(c, "pre"))
    ctx.hooks.post_task(lambda c, o: _note(c, "post"))
    ctx.hooks.idle(lambda c: _note(c, "idle"))
"#,
    )
    .expect("config.axl");
    let mut s = Session::start(dir.path(), &["lines", "--code=3", "--tui"], &[]);
    s.wait_for("exit 3", 30);
    s.keys("\x1b");
    // The keys go to the screen before the next is sent, which in one
    // read with the Esc would be Alt+ that key.
    s.wait_for("keys: screen", 30);
    s.keys("q");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(3), "{written}");
    let hooks = std::fs::read_to_string(dir.path().join("hooks.txt")).unwrap_or_default();
    let lines: Vec<&str> = hooks.lines().collect();
    assert!(
        lines.contains(&"pre lines") && lines.contains(&"post lines"),
        "{hooks}"
    );
    assert!(lines.iter().all(|l| l.ends_with(" lines")), "{hooks}");
}

/// `--output=json` writes for a program only to a task that takes
/// `--output` itself; to one that forwards it (as `build` forwards it to
/// Bazel) it is an argument like any other, and `--tui` opens the TUI
/// for the run, saying nothing about it.
#[test]
fn tui_opens_for_an_output_flag_the_task_forwards() {
    let dir = with_task(
        r#"def _fwd(ctx):
    print("forwarded " + " ".join(ctx.args.claim("rest")))
    return 3

fwd = task(keep_history = True, implementation = _fwd, summary = "x", args = {"rest": args.passthrough(position = "post_command")})
"#,
    );
    let mut s = Session::start(dir.path(), &["fwd", "--output=json", "--tui"], &[]);
    s.wait_for("forwarded --output=json", 30);
    s.wait_for("exit 3", 30);
    s.keys("\x1b");
    // The keys go to the screen before the next is sent, which in one
    // read with the Esc would be Alt+ that key.
    s.wait_for("keys: screen", 30);
    s.keys("q");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(3), "{written}");
    assert!(written.contains("\x1b[?1049h"), "no screen: {written:?}");
    assert!(
        written.contains("✗ exit 3\x1b[0m · fwd --output=json ·"),
        "{written}"
    );
    assert!(!written.contains("ignored --tui"), "{written}");
}

/// A bridged run that hands its process over to another command
/// (`exec()`) sends the CLI's lines it has left, then `replaced`, before
/// the program runs; the program's own output goes to the stdout it
/// inherits, never the bridge; its record reads `replaced`, no exit code,
/// and the process ends with the program's.
#[test]
fn a_bridged_run_that_execs_sends_its_last_lines_first() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.io.stdout.write("before exec\n")
    ctx.std.process.command("sh").args(["-c", "echo replaced-output; exit 5"]).exec()
    return 1

hands = task(keep_history = True, implementation = _impl, summary = "x")
"#,
    );
    let (output, messages) = bridged(dir.path(), &["hands"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(5), "{stdout}\n{messages:?}");
    assert!(stdout.contains("replaced-output"), "{stdout}");
    let texts = cli_texts(&messages);
    assert!(texts.iter().any(|l| l == "before exec"), "{texts:?}");
    let before = messages
        .iter()
        .position(|m| m["t"] == "cli" && m["lines"].to_string().contains("before exec"))
        .expect("the line before the exec");
    let replaced = messages
        .iter()
        .position(|m| m["t"] == "replaced")
        .unwrap_or_else(|| panic!("no replaced message: {messages:?}"));
    assert!(before < replaced, "{messages:?}");
    assert!(
        !messages
            .iter()
            .any(|m| m.to_string().contains("replaced-output")),
        "the program's output on the bridge: {messages:?}"
    );
    let kept = records(dir.path());
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(kept[0].1["exit_code"].is_null(), "{}", kept[0].1);
}

/// A bridged run whose `exec()` fails sends no `replaced`: it goes on, its
/// `exit` and its record saying how it ended.
#[test]
fn a_bridged_run_whose_exec_fails_goes_on() {
    let dir = with_task(
        r#"def _impl(ctx):
    err, _ = catch(lambda: ctx.std.process.command("/nonexistent/prog").exec())
    print("went on: %s" % (err != None))
    return 5

hands = task(keep_history = True, implementation = _impl, summary = "x")
"#,
    );
    let (output, messages) = bridged(dir.path(), &["hands"]);
    assert_eq!(output.status.code(), Some(5), "{messages:?}");
    assert!(
        !messages.iter().any(|m| m["t"] == "replaced"),
        "{messages:?}"
    );
    assert!(cli_texts(&messages).iter().any(|l| l == "went on: True"));
    assert_eq!(
        messages.last().map(|m| m["code"].clone()),
        Some(serde_json::json!(5)),
        "{messages:?}"
    );
    let kept = records(dir.path());
    assert_eq!(
        kept[0].1["exit_code"],
        serde_json::json!(5),
        "{}",
        kept[0].1
    );
}

/// The program a bridged run hands over to stays this run's child: once
/// the TUI is killed outright, the run's watch stops it too.
#[test]
fn a_program_a_bridged_run_hands_over_to_stops_with_tui() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "echo $$ > prog.txt; while :; do sleep 0.1; done"]).exec()
    return 1

hands = task(keep_history = True, implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut sh = Command::new("/bin/sh");
    sh.args([
        "-c",
        r#"ASPECT_BRIDGE="{\"pid\": $$, \"fd\": 3, \"cols\": 100, \"rows\": 30}" "$0" hands > out.txt 2>&1 & wait"#,
        &aspect_cli(),
    ])
    .current_dir(dir.path())
    .env_clear()
    .envs(base_env())
    .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
    .env("HOME", dir.path().join("home"))
    .stdin(Stdio::null());
    on_fd_3(&mut sh, &write);
    let mut sh = sh.spawn().expect("sh");
    drop(write);
    let _messages = read_all(read);
    let deadline = Instant::now() + Duration::from_secs(60);
    while !dir.path().join("prog.txt").exists() {
        assert!(Instant::now() < deadline, "the program never started");
        std::thread::sleep(Duration::from_millis(50));
    }
    let pid: i32 = std::fs::read_to_string(dir.path().join("prog.txt"))
        .expect("prog.txt")
        .trim()
        .parse()
        .expect("pid");
    sh.kill().expect("kill -9");
    let _ = sh.wait();
    gone_within(pid, 30, "the program ran on after the TUI was killed");
    let kept = records(dir.path());
    assert_eq!(
        kept[0].1["handed_over"],
        serde_json::json!(true),
        "{}",
        kept[0].1
    );
}

/// A bridged run that handed over to a program, started with `signal`
/// sent once the program is up (to the run's group for SIGINT, as the TUI's
/// Ctrl+C is, else to the run alone): the run's exit code, and what the
/// program wrote of the signal it got.
fn handed_over_signalled(signal: i32) -> (Option<i32>, String) {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "trap 'echo INT > got.txt; exit 7' INT; trap 'echo TERM > got.txt; exit 8' TERM; echo $$ > prog.txt; while :; do sleep 0.1; done"]).exec()
    return 1

hands = task(keep_history = True, implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .env("ASPECT_BRIDGE", bridge_var(std::process::id()));
    on_fd_3(&mut cmd, &write);
    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    drop(cmd);
    drop(write);
    let messages = read_all(read);
    let deadline = Instant::now() + Duration::from_secs(60);
    while !dir.path().join("prog.txt").exists() {
        assert!(Instant::now() < deadline, "the program never started");
        std::thread::sleep(Duration::from_millis(50));
    }
    let run = child.id() as i32;
    // SAFETY: signals to this test's own child, or its group.
    unsafe {
        if signal == libc::SIGINT {
            libc::kill(-run, signal);
        } else {
            libc::kill(run, signal);
        }
    }
    let output = wait_output(child, 30);
    let _ = messages.join();
    let got = std::fs::read_to_string(dir.path().join("got.txt")).unwrap_or_default();
    (output.status.code(), got.trim().to_string())
}

/// The TUI's Ctrl+C reaches the program a bridged run handed over to, and
/// the run ends with the program's code.
#[test]
fn ctrl_c_reaches_the_program_a_bridged_run_hands_over_to() {
    assert_eq!(handed_over_signalled(libc::SIGINT), (Some(7), "INT".into()));
}

/// A SIGTERM to a bridged run that handed over to a program is passed on
/// to it, and the run ends with the program's code.
#[test]
fn sigterm_is_passed_on_to_the_program_a_bridged_run_hands_over_to() {
    assert_eq!(
        handed_over_signalled(libc::SIGTERM),
        (Some(8), "TERM".into())
    );
}

/// A bridged run says first, before its console, where it runs and its
/// command line as the task history keeps it (`echo`): the program first,
/// a secret flag's value redacted, nothing of the bridge's.
#[test]
fn a_bridged_run_echoes_its_folder_and_command_redacted() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("ran")
    return 0

secretive = task(keep_history = True, implementation = _impl, summary = "x", args = {"token": args.string(secret = True), "level": args.int(default = 0)})
"#,
    );
    let (output, messages) = bridged(dir.path(), &["secretive", "--token=s3cr3t", "--level=2"]);
    assert_eq!(output.status.code(), Some(0), "{messages:?}");
    let echo = messages
        .iter()
        .find(|m| m["t"] == "echo")
        .unwrap_or_else(|| panic!("no echo: {messages:?}"));
    let cwd = std::fs::canonicalize(dir.path()).expect("canonical");
    let shown = std::path::PathBuf::from(echo["cwd"].as_str().unwrap_or_default());
    assert_eq!(
        std::fs::canonicalize(&shown).unwrap_or(shown),
        cwd,
        "{echo}"
    );
    let argv: Vec<&str> = echo["argv"]
        .as_array()
        .expect("argv")
        .iter()
        .filter_map(|a| a.as_str())
        .collect();
    assert_eq!(
        argv[1..],
        ["secretive", "--token=<REDACTED>", "--level=2"],
        "{echo}"
    );
    assert!(!echo.to_string().contains("s3cr3t"), "{echo}");
    let first_cli = messages
        .iter()
        .position(|m| m["t"] == "cli")
        .unwrap_or(usize::MAX);
    let echo_at = messages
        .iter()
        .position(|m| m["t"] == "echo")
        .unwrap_or(usize::MAX);
    assert!(
        echo_at < first_cli,
        "the echo before the console: {messages:?}"
    );
}

/// What a bridged run hands over to in the tests below: a program that
/// ignores Ctrl+C and starts a child of its own, which ignores it too,
/// each writing its pid.
const STUBBORN: &str = r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "trap '' INT; sleep 300 & echo $! > kid.txt; echo $$ > prog.txt; wait"]).exec()
    return 1

hands = task(keep_history = True, implementation = _impl, summary = "x")
"#;

/// The pid a file in `dir` names, once it does.
fn pid_in(dir: &std::path::Path, name: &str) -> i32 {
    let path = dir.join(name);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(pid) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|t| t.trim().parse().ok())
        {
            return pid;
        }
        assert!(Instant::now() < deadline, "{name} never written");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A bridged run asked to stop, whose program ignores it past the stop's
/// grace, ends the program and the program's own children, and exits with
/// the stop's code (130), saying so on the bridge, every time.
#[test]
fn a_stop_a_handed_over_program_ignores_ends_it_and_its_children() {
    let dir = with_task(STUBBORN);
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .env("ASPECT_BRIDGE", bridge_var(std::process::id()));
    on_fd_3(&mut cmd, &write);
    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    drop(cmd);
    drop(write);
    let messages = read_all(read);
    let prog = pid_in(dir.path(), "prog.txt");
    let kid = pid_in(dir.path(), "kid.txt");
    // SAFETY: a signal to this test's own child's group, as the TUI's Ctrl+C.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
    let output = wait_output(child, 60);
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    let messages: Vec<serde_json::Value> = messages
        .join()
        .expect("bridge reader")
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let last = messages.last().cloned().unwrap_or_default();
    assert_eq!(
        (
            last["t"].clone(),
            last["code"].clone(),
            last["cancelled"].clone()
        ),
        (
            serde_json::json!("exit"),
            serde_json::json!(130),
            serde_json::json!(true)
        ),
        "{messages:?}"
    );
    gone_within(prog, 10, "the program ran on");
    gone_within(kid, 10, "the program's child ran on");
}

/// Once the TUI is gone, a run whose program ignores the stop ends it,
/// and the program's own children, three seconds on. The run leads a
/// group of its own, as the TUI's do; the TUI's going is its end of the
/// bridge closing, as when it is killed outright (the run watches for that
/// and for its parent's going alike, `a_program_a_bridged_run_hands_over_to_stops_with_tui`).
#[test]
fn a_handed_over_program_and_its_children_stop_with_the_tui() {
    let dir = with_task(STUBBORN);
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .env("ASPECT_BRIDGE", bridge_var(std::process::id()));
    on_fd_3(&mut cmd, &write);
    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn");
    drop(cmd);
    drop(write);
    let prog = pid_in(dir.path(), "prog.txt");
    let kid = pid_in(dir.path(), "kid.txt");
    drop(read);
    let _ = wait_output(child, 60);
    gone_within(prog, 30, "the program ran on after the TUI was gone");
    gone_within(kid, 30, "the program's child ran on after the TUI was gone");
}

/// A run a signal ended makes the TUI opened for it exit as a shell would,
/// 128 + the signal, and say so in its header and the scrollback.
#[test]
fn a_run_a_signal_ended_gives_the_tui_its_code() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("signalling")
    ctx.std.process.command("sh").args(["-c", "kill -USR1 $PPID; sleep 5"]).spawn().wait()
    return 0

sig = task(keep_history = True, implementation = _impl, summary = "x")
"#,
    );
    let mut s = Session::start(dir.path(), &["sig", "--tui"], &[]);
    // Its own lines die with it unsent; its echo came first.
    s.wait_for("$ aspect sig", 30);
    // Its header says so too, as its record has no word for it.
    s.wait_for(&format!("ended by signal {}", libc::SIGUSR1), 30);
    s.keys("\x1b");
    // The keys go to the screen before the next is sent, which in one
    // read with the Esc would be Alt+ that key.
    s.wait_for("keys: screen", 30);
    s.keys("q");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(128 + libc::SIGUSR1), "{written}");
    assert!(
        written.contains(&format!("ended by signal {}", libc::SIGUSR1)),
        "{written}"
    );
}

/// `aspect --help` and a task's `--help` list `--tui`, marked experimental;
/// a task that needs the terminal does not.
#[test]
fn help_lists_tui_as_experimental() {
    let dir = with_task(
        r#"t = task(implementation = lambda ctx: 0, summary = "x")
"#,
    );
    for args in [&["--help"][..], &["t", "--help"]] {
        let out = cli(dir.path()).args(args).output().expect("aspect");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("--tui[=<true|false>]  Run in the Aspect terminal UI (experimental)"),
            "{args:?}: {text}"
        );
    }
    // Not for a task that needs the terminal, which refuses it.
    let out = cli(dir.path())
        .args(["run", "--help"])
        .output()
        .expect("aspect");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("--help") && !text.contains("--tui"), "{text}");
}

/// A task that keeps no history, as a bridged run: it reports on its
/// bridge as any run does, its command echoed, and leaves nothing in the
/// history, neither a record nor a `ui.jsonl`.
#[test]
fn a_bridged_run_of_a_task_that_keeps_no_history_leaves_nothing() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("ran without a history")
    return 3

nohist = task(implementation = _impl, summary = "x")
"#,
    );
    let (output, messages) = bridged(dir.path(), &["nohist"]);
    assert_eq!(output.status.code(), Some(3), "{messages:?}");
    assert!(messages.iter().any(|m| m["t"] == "echo"), "{messages:?}");
    assert!(
        cli_texts(&messages)
            .iter()
            .any(|l| l == "ran without a history"),
        "{messages:?}"
    );
    assert_eq!(
        messages.last().map(|m| (m["t"].clone(), m["code"].clone())),
        Some((serde_json::json!("exit"), serde_json::json!(3))),
        "{messages:?}"
    );
    assert!(records(dir.path()).is_empty(), "no record");
}

/// Under the TUI, a run of a task that keeps no history is shown live as
/// any other, then leaves no row in the runs list and no `aspect history
/// show` in the scrollback, and the TUI opened for it exits with its code.
#[test]
fn a_run_that_keeps_no_history_leaves_no_row_and_no_hint() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("ran without a history")
    return 3

nohist = task(implementation = _impl, summary = "x")
"#,
    );
    let mut s = Session::start(dir.path(), &["nohist", "--tui"], &[]);
    s.wait_for("ran without a history", 30);
    s.wait_for("✗ aspect nohist", 30);
    // Esc gives the keys to the screen, and Esc again goes to the list.
    s.keys("\x1b");
    s.wait_for("keys: screen", 30);
    s.keys("\x1b");
    s.wait_for("No runs yet", 30);
    s.keys("q");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(3), "{written}");
    assert!(written.contains("✗ exit 3\x1b[0m · nohist"), "{written}");
    assert!(!written.contains("history show"), "{written}");
    assert!(records(dir.path()).is_empty(), "no record");
}

/// A task that keeps no history but builds, under the TUI: its build's
/// events reach the TUI through the run folder the TUI gave it
/// (`aspect-tui-*`), so its failures, its Results and the scrollback's
/// failure summary are there as for a task that keeps one; the folder is
/// gone once the run is read, and the run keeps no record.
#[test]
fn a_build_that_keeps_no_history_shows_its_failures() {
    let scratch = tempfile::tempdir().expect("scratch");
    let dir = with_task(&format!(
        r#"def _impl(ctx):
    build = ctx.bazel.build("//pkg:all", flags = ["--scenario=action_and_test_logs_console", "--basil-scratch={}"])
    return 0 if build.wait().success else 1

nhbuild = task(implementation = _impl, summary = "x")
"#,
        scratch.path().display()
    ));
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    let tmp = dir.path().join("tmp");
    std::fs::create_dir_all(&tmp).expect("tmp");
    let credentials = dir.path().join("credentials.json");
    let env = [
        ("BAZEL_REAL", common::basil_bin()),
        (
            "ASPECT_CREDENTIALS_FILE",
            credentials.to_str().expect("utf-8"),
        ),
        ("TMPDIR", tmp.to_str().expect("utf-8")),
    ];
    let mut s = Session::start(dir.path(), &["nhbuild", "--tui"], &env);
    s.wait_for("exit 1", 30);
    s.wait_for("Failures ✗", 30);
    let screen = s.screen();
    assert!(
        !screen.contains("ended without a result"),
        "the build's end came: {screen}"
    );
    // Its failures listed from the build's events.
    s.keys("\x1b");
    s.wait_for("keys: screen", 30);
    s.keys("2");
    s.wait_for("//pkg:broken", 30);
    s.keys("q");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(1), "{written}");
    assert!(written.contains("── Failures ("), "{written}");
    assert!(written.contains("//pkg:broken"), "{written}");
    assert!(!written.contains("history show"), "{written}");
    let left: Vec<_> = std::fs::read_dir(&tmp)
        .expect("tmp")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("aspect-tui-"))
        .collect();
    assert!(left.is_empty(), "run folders left: {left:?}");
    assert!(records(dir.path()).is_empty(), "no record");
}
