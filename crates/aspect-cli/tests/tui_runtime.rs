//! The runtime under the TUI, end to end: what a bridged run and the
//! program it hands itself over to (`exec()`) get of a stop, and what
//! `--tui` leaves to Bazel.
//!
//! - A `--tui` after a Bazel flag that takes the next argument as its value
//!   (`--test_arg --tui`, `-c --tui`) is that value: Bazel gets it as typed.
//! - A bridged run started with SIGINT blocked, as the TUI starts its runs,
//!   and stopped at once, stops as any stop does rather than dying by the
//!   signal.
//! - The program a bridged run handed over to tells the TUI how it ended
//!   (`exit`, stopped or not), its lines kept though a stop ended it,
//!   gets the run's SIGINT passed on when its
//!   process group is not the run's or the stop came before it started,
//!   and gets no second SIGINT once its TUI goes after a stop it already
//!   had.
//! - A bridged run of a `task(display = "view")` task says `view` and
//!   its record keeps it (`display`), its `ui.jsonl` too though it was sent
//!   before its history entry was known; one started with `--tui` says
//!   neither; a bad `console.tui` setting is not warned about in it.
//! - A command run with the terminal (`Command.run_with_terminal()`) is
//!   the terminal's foreground group until it ends, and a screen taken
//!   again after it holds the terminal as the first did, the key modes a
//!   program may have left reset first; a Ctrl+C typed as the program ends
//!   is a key to a screen taken back with `interrupts = False`, before the
//!   terminal comes back too where the screen released before read it as
//!   a key; a child writing to stderr without pause across the lend never
//!   gets the CLI stopped, and what reached stdout and stderr meanwhile is
//!   written to the terminal after. These run the CLI as a shell's
//!   foreground job ([`foreground_job`]), as the TUI's lending of the
//!   terminal to a task that needs it does, on a terminal that stops
//!   background writers, where the terminal stopping the CLI (SIGTTOU)
//!   fails the test.
//! - Frames drawn as rows (`screen.draw()`), only the rows that changed
//!   written, show on a terminal (`vt100`) what each frame written whole
//!   shows, across a scrolling log, the mouse taken and given back, a
//!   resize and a terminal lent and taken back.
//! - What `ui.jsonl` keeps of a line cut at the console feed's 64 KiB
//!   holds no part of a secret the cut split.
//! - Secrets an rc file gives Bazel are kept nowhere in the history and
//!   never sent to the TUI.
//! - A bridged run refused for a bad `--tui` value still tells the TUI why
//!   and how it ended.
//! - A bridged run stopped twice, which exits at once, still ends its
//!   record as a stopped run.

#![cfg(unix)]

mod common;
mod foreground_job;

use common::{base_env, basil_bin};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// A scratch workspace whose `.aspect/t.axl` is `axl`, with a history
/// folder and a `$HOME` of its own.
fn with_task(axl: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::create_dir_all(dir.path().join("history")).expect("history");
    std::fs::create_dir_all(dir.path().join("home/.aspect")).expect("home");
    std::fs::create_dir_all(dir.path().join(".aspect")).expect(".aspect");
    std::fs::write(dir.path().join(".aspect/t.axl"), axl).expect("t.axl");
    dir
}

/// This CLI, to run in `dir` ([`with_task`]): its history and `$HOME` the
/// folder's, stdin from nowhere, SIGINT and SIGQUIT at their default
/// ([`common::aspect_command`]).
fn cli(dir: &Path) -> Command {
    let mut cmd = common::aspect_command();
    cmd.current_dir(dir)
        .env_clear()
        .envs(base_env())
        .env("ASPECT_HISTORY_DIR", dir.join("history"))
        .env("HOME", dir.join("home"))
        .stdin(Stdio::null());
    cmd
}

/// `cmd` as this test's bridged child: `ASPECT_BRIDGE` naming this test,
/// `write` on its fd 3, in a process group of its own (its stop's SIGINT
/// to its group must not reach this test), and with `sigint_blocked`
/// SIGINT blocked as it starts, as the TUI starts its runs.
fn bridged(cmd: &mut Command, write: &std::io::PipeWriter, sigint_blocked: bool) {
    let fd = write.as_raw_fd();
    let offer = serde_json::json!({"pid": std::process::id(), "fd": 3, "cols": 100, "rows": 30});
    cmd.env("ASPECT_BRIDGE", offer.to_string()).process_group(0);
    // SAFETY: only dup2, fcntl and the signal mask, async-signal-safe,
    // between fork and exec.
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
            if sigint_blocked {
                let mut int: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut int);
                libc::sigaddset(&mut int, libc::SIGINT);
                libc::pthread_sigmask(libc::SIG_BLOCK, &int, std::ptr::null_mut());
            }
            Ok(())
        });
    }
}

/// [`messages`], and a receiver told once a message of kind `t` came.
fn messages_noting(
    read: std::io::PipeReader,
    t: &'static str,
) -> (
    std::sync::mpsc::Receiver<()>,
    std::thread::JoinHandle<Vec<serde_json::Value>>,
) {
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        use std::io::BufRead;
        let mut got = vec![];
        for line in std::io::BufReader::new(read).lines() {
            let Ok(line) = line else { break };
            if let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) {
                if message["t"] == t {
                    let _ = tx.send(());
                }
                got.push(message);
            }
        }
        got
    });
    (rx, handle)
}

/// What a bridge's read end carries until every writer has closed it, as
/// JSON messages, read on a thread of its own.
fn messages(mut read: std::io::PipeReader) -> std::thread::JoinHandle<Vec<serde_json::Value>> {
    std::thread::spawn(move || {
        let mut got = String::new();
        let _ = read.read_to_string(&mut got);
        got.lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    })
}

/// `child`'s output, waited for at most `secs`, else it and its group are
/// killed, however it ended ([`wait_output`] fails on a signal).
fn wait_output_any(child: std::process::Child, secs: u64) -> Output {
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
    output
}

/// `child`'s output, waited for at most `secs`, else it and its group are
/// killed and the test fails, as it does where a signal ended it.
fn wait_output(child: std::process::Child, secs: u64) -> Output {
    let output = wait_output_any(child, secs);
    assert!(
        output.status.code().is_some(),
        "killed past {secs}s, or by a signal: {output:?}"
    );
    output
}

/// Wait at most 60s for `ready`, watching `child`, a group leader this test
/// started: one that exits first fails the test with how it ended and what
/// it wrote; past the deadline its group is killed and the test fails.
/// `what` names what was waited for.
fn wait_until(child: &mut std::process::Child, what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready() {
        if let Ok(Some(status)) = child.try_wait() {
            // What it did just before it exited counts.
            if ready() {
                return;
            }
            panic!("exited ({status}) before {what}: {}", written(child));
        }
        if Instant::now() >= deadline {
            // SAFETY: a signal to the group this test started.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            panic!("no {what} within 60s: {}", written(child));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// What `child`, ended or killed, wrote to its piped stdout and stderr, read
/// for at most 2s: a process it left behind may hold the pipes open.
fn written(child: &mut std::process::Child) -> String {
    let (tx, rx) = std::sync::mpsc::channel();
    for stream in [
        child
            .stdout
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|s| Box::new(s) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .flatten()
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut stream = stream;
            let mut text = String::new();
            let _ = stream.read_to_string(&mut text);
            let _ = tx.send(text);
        });
    }
    drop(tx);
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut out = String::new();
    while let Ok(text) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        out.push_str(&text);
    }
    out
}

/// Wait for `path` to hold `lines` lines ([`wait_until`], watching
/// `child`); its text.
fn wait_lines(child: &mut std::process::Child, path: &Path, lines: usize) -> String {
    wait_until(
        child,
        &format!("{lines} lines in {}", path.display()),
        || {
            std::fs::read_to_string(path)
                .unwrap_or_default()
                .lines()
                .count()
                >= lines
        },
    );
    std::fs::read_to_string(path).unwrap_or_default()
}

/// A bridged run of `aspect <args>` in `dir` ([`with_task`]), SIGINT not
/// blocked: its output and the messages it sent.
fn run_bridged(dir: &Path, args: &[&str]) -> (Output, Vec<serde_json::Value>) {
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let output = wait_output(child, 60);
    (output, got.join().expect("bridge reader"))
}

/// The history entries kept in `dir` ([`with_task`]) and their records.
fn records(dir: &Path) -> Vec<(std::path::PathBuf, serde_json::Value)> {
    common::history_entries(&dir.join("history"))
        .into_iter()
        .filter_map(|e| {
            let record = std::fs::read(e.join("task.json")).ok()?;
            Some((e, serde_json::from_slice(&record).ok()?))
        })
        .collect()
}

/// The `exit` message among `messages`.
fn exit_of(messages: &[serde_json::Value]) -> serde_json::Value {
    messages
        .iter()
        .find(|m| m["t"] == "exit")
        .cloned()
        .unwrap_or_else(|| panic!("no exit: {messages:?}"))
}

/// The argv lines basil logged for `aspect <args>` in a scratch workspace,
/// basil as Bazel.
fn bazel_argv(args: &[&str]) -> String {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    std::fs::write(root.join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::write(root.join("MODULE.aspect"), "").expect("MODULE.aspect");
    let argv_log = root.join("argv.log");
    let output = common::aspect_command()
        .args(args)
        .current_dir(root)
        .env_clear()
        .envs(base_env())
        .env("ASPECT_CLI_CACHE", root.join("cache"))
        .env("ASPECT_HISTORY_DIR", root.join("history"))
        .env("HOME", root.join("home"))
        .env("BAZEL_REAL", basil_bin())
        .env("BASIL_ARGV_LOG", &argv_log)
        .stdin(Stdio::null())
        .output()
        .expect("running aspect");
    std::fs::read_to_string(&argv_log)
        .unwrap_or_else(|e| panic!("no basil argv log ({e}): {output:?}"))
}

/// A `--tui` right after a Bazel flag that takes the next argument as its
/// value is that value: Bazel gets the pair as typed, and the run is no
/// TUI's.
#[test]
fn tui_after_a_value_flag_reaches_bazel_as_its_value() {
    let log = bazel_argv(&["test", "//x", "--test_arg", "--tui"]);
    assert!(
        log.lines()
            .any(|l| l.contains(" test ") && l.contains(" --test_arg --tui ")),
        "{log}"
    );
    let log = bazel_argv(&["build", "-c", "--tui", "//x"]);
    assert!(
        log.lines()
            .any(|l| l.contains(" build ") && l.contains(" -c --tui ")),
        "{log}"
    );
}

/// The `build` line basil logged for a task run bridged, as the TUI runs
/// it, that builds `//x` with `flags` (comma-separated), asking for its
/// build events itself with `asked`, `env` on top of the test's.
fn task_build_argv(flags: &str, asked: bool, env: &[(&str, &str)]) -> String {
    let dir = with_task(
        r#"def _impl(ctx):
    flags = [f for f in ctx.args.flags.split(",") if f]
    if ctx.args.asked:
        build = ctx.bazel.build("//x", flags = flags, build_events = True)
    else:
        build = ctx.bazel.build("//x", flags = flags)
    return 0 if build.wait().success else 1

builds = task(implementation = _impl, summary = "x", args = {"flags": args.string(default = ""), "asked": args.boolean(default = False)})
"#,
    );
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    let argv_log = dir.path().join("argv.log");
    let mut cmd = cli(dir.path());
    cmd.args([
        "builds",
        &format!("--flags={flags}"),
        &format!("--asked={asked}"),
    ])
    .env("BAZEL_REAL", basil_bin())
    .env("BASIL_ARGV_LOG", &argv_log)
    .env("BASIL_OUTPUT_BASE", dir.path().join("base"))
    .env("ASPECT_CLI_CACHE", dir.path().join("cache"))
    .envs(env.iter().copied())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let (read, write) = std::io::pipe().expect("pipe");
    bridged(&mut cmd, &write, false);
    let child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let output = wait_output(child, 60);
    let _ = got.join();
    let log = std::fs::read_to_string(&argv_log).unwrap_or_default();
    log.lines()
        .find(|l| l.contains(" build ") || l.starts_with("build "))
        .unwrap_or_else(|| panic!("no build: {log}\n{output:?}"))
        .to_owned()
}

/// A build event stream the runtime turns on for its own readers alone
/// (here, for the TUI to follow a run) has no paths turned into remote URIs
/// (`--nobuild_event_binary_file_path_conversion`), so a remote cache that
/// does not answer holds up no upload, nor the next command; a caller's
/// own setting of it, after, outranks it. Bazel's default stays for a
/// stream the task asked for, one a caller named a file for, and on a
/// bb_clientd runner, which reads the stream's `bytestream://` URIs
/// through its mount.
#[test]
fn the_runtimes_own_build_events_turn_no_paths_into_uris() {
    const OFF: &str = "--nobuild_event_binary_file_path_conversion";
    let no_runner = [("ASPECT_WORKFLOWS_RUNNER_NO_BB_CLIENTD", "1")];
    let plain = task_build_argv("--remote_cache=grpc://127.0.0.1:1", false, &no_runner);
    assert!(plain.contains(OFF), "{plain}");
    let theirs = task_build_argv(
        "--build_event_binary_file_path_conversion",
        false,
        &no_runner,
    );
    let (ours, after) = (
        theirs.find(OFF),
        theirs.rfind(" --build_event_binary_file_path_conversion"),
    );
    assert!(
        ours.is_some() && after > ours,
        "the caller's after the runtime's: {theirs}"
    );
    let asked = task_build_argv("", true, &no_runner);
    assert!(!asked.contains(OFF), "asked for by the task: {asked}");
    let asked_dir = tempfile::tempdir().expect("temp dir");
    let file = asked_dir.path().join("asked.bep");
    let named = task_build_argv(
        &format!("--build_event_binary_file={}", file.display()),
        false,
        &no_runner,
    );
    assert!(!named.contains(OFF), "a file the caller named: {named}");
    // A bb_clientd runner, simulated where there is no procfs to list its
    // mount: the mount it names is there.
    #[cfg(not(target_os = "linux"))]
    {
        let mount = tempfile::tempdir().expect("mount");
        let mount = mount.path().to_string_lossy().into_owned();
        let runner = task_build_argv(
            "",
            false,
            &[("ASPECT_WORKFLOWS_RUNNER_BB_CLIENTD_MOUNT", &mount)],
        );
        assert!(!runner.contains(OFF), "a bb_clientd runner: {runner}");
    }
}

/// A bridged run started with SIGINT blocked, as the TUI starts its runs,
/// and sent its SIGINT at once, before it could take one, stops as any
/// stop does once it can: it exits with a code, its `exit` saying it was
/// cancelled, rather than dying by the signal or never stopping.
#[test]
fn a_bridged_run_stopped_as_it_starts_stops_as_any_stop() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    for _ in range(600):
        if ctx.cancellation.root.cancelled:
            return 130
        sleep(100)
    return 0

sleeper = task(implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("sleeper")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, true);
    let child = cmd.spawn().expect("spawn");
    // SAFETY: a signal to the group this test just started.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
    drop(cmd);
    drop(write);
    let got = messages(read);
    let output = wait_output(child, 60);
    let got = got.join().expect("bridge reader");
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    assert_eq!(exit_of(&got)["cancelled"], true, "{got:?}");
}

/// A bridged run stopped during its start-up (a config still running), as
/// the TUI stops its runs, its group's SIGINT, ends with the stop's code,
/// its `exit` saying it was cancelled, and keeps its record as a run
/// stopped in its configs, which the TUI lists, its task never run.
#[test]
fn a_bridged_run_stopped_during_start_up_keeps_its_record() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("task body ran")
    return 0

sleeper = task(implementation = _impl, summary = "x")
"#,
    );
    std::fs::write(
        dir.path().join(".aspect/config.axl"),
        r#"load("@std//time.axl", "sleep")

def config(ctx):
    ctx.std.fs.write(ctx.std.env.current_dir() + "/up", "")
    for _ in range(600):
        sleep(100)
"#,
    )
    .expect("config.axl");
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("sleeper")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    wait_until(&mut child, "the config up", || {
        dir.path().join("up").exists()
    });
    // SAFETY: a signal to the group this test started.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
    let output = wait_output(child, 60);
    let got = got.join().expect("bridge reader");
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    assert_eq!(exit_of(&got)["cancelled"], true, "{got:?}");
    assert!(!format!("{got:?}").contains("task body ran"), "{got:?}");
    let records = records(dir.path());
    let [(_, record)] = records.as_slice() else {
        panic!("one record: {records:?}");
    };
    assert_eq!(
        (
            &record["status"],
            &record["cancelled"],
            &record["exit_code"],
            &record["stopped_in"]
        ),
        (
            &serde_json::json!("ended"),
            &serde_json::json!(true),
            &serde_json::json!(130),
            &serde_json::json!("configs")
        ),
        "{record}"
    );
}

/// A bridged run stopped twice (the second SIGINT is its cue to kill what
/// it runs and exit at once) still ends its record: a stopped run, with
/// the stop's exit code, when it ended and how long it ran, never left
/// `running` for every surface to read as abandoned.
#[test]
fn a_bridged_run_stopped_twice_ends_its_record() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    here = ctx.std.env.current_dir()
    # Up once git answers here, as it does for the run's own record.
    if ctx.std.history.git(here)["branch"] == "main":
        ctx.std.fs.write(here + "/up", "")
    for _ in range(600):
        sleep(100)
    return 0

sleeper = task(implementation = _impl, summary = "x")
"#,
    );
    // In a git repository, of git's own settings alone (not the host's,
    // nor a repository around it or one the environment names): the
    // forced end keeps its branch too.
    let gitconfig = dir.path().join("home/.gitconfig");
    std::fs::write(&gitconfig, "").expect(".gitconfig");
    let git_env = [
        ("GIT_CONFIG_NOSYSTEM", std::ffi::OsString::from("1")),
        ("GIT_CONFIG_GLOBAL", gitconfig.clone().into_os_string()),
        (
            "GIT_CEILING_DIRECTORIES",
            dir.path()
                .parent()
                .expect("a parent")
                .as_os_str()
                .to_owned(),
        ),
    ];
    for args in [
        &["init", "-q", "-b", "main"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x",
        ],
    ] {
        let mut git = Command::new("git");
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GIT_") {
                git.env_remove(name);
            }
        }
        let ok = git
            .args(args)
            .envs(git_env.iter().cloned())
            .current_dir(dir.path())
            .status()
            .expect("git");
        assert!(ok.success(), "git {args:?}");
    }
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.envs(git_env.iter().cloned());
    cmd.arg("sleeper")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    wait_until(&mut child, "the task up", || dir.path().join("up").exists());
    for _ in 0..2 {
        // SAFETY: a signal to the group this test started.
        unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
        std::thread::sleep(Duration::from_millis(200));
    }
    let output = wait_output(child, 60);
    let got = got.join().expect("bridge reader");
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    assert_eq!(exit_of(&got)["cancelled"], true, "{got:?}");
    let records = records(dir.path());
    let (_, record) = records.first().expect("a record");
    assert_eq!(record["status"], "ended", "{record}");
    assert_eq!(record["cancelled"], true, "{record}");
    assert_eq!(record["exit_code"], 130, "{record}");
    assert!(record["duration_ms"].is_u64(), "{record}");
    assert!(record["ended"].is_string(), "{record}");
    assert_eq!(record["git"]["branch"], "main", "{record}");
}

/// A bridged run stopped twice at any moment of its start-up, as the TUI
/// starts its runs (SIGINT blocked until the CLI can take it), never
/// leaves a record `running`: a record begun before the forced exit is
/// ended by it, and none is begun after it.
#[test]
fn a_bridged_run_stopped_twice_as_it_starts_leaves_no_record_running() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    for _ in range(600):
        sleep(100)
    return 0

sleeper = task(implementation = _impl, summary = "x")
"#,
    );
    for delay_ms in (0..=600).step_by(40) {
        let (read, write) = std::io::pipe().expect("pipe");
        let mut cmd = cli(dir.path());
        cmd.arg("sleeper")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        bridged(&mut cmd, &write, true);
        let child = cmd.spawn().expect("spawn");
        drop(cmd);
        drop(write);
        let got = messages(read);
        std::thread::sleep(Duration::from_millis(delay_ms));
        for _ in 0..2 {
            // SAFETY: a signal to the group this test started.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
            std::thread::sleep(Duration::from_millis(30));
        }
        let output = wait_output(child, 60);
        let _ = got.join().expect("bridge reader");
        assert_eq!(
            output.status.code(),
            Some(130),
            "at {delay_ms}ms: {output:?}"
        );
        for (entry, record) in records(dir.path()) {
            assert_eq!(
                record["status"],
                "ended",
                "at {delay_ms}ms, {}: {record}",
                entry.display()
            );
        }
    }
}

/// A bridged run whose task starts a build after its stop came (a Ctrl+C
/// just before `ctx.bazel.build`) starts no Bazel client: the build fails
/// as the task's stop, and no client is left running once the run exits,
/// uncancelled, for its server to build on.
#[test]
fn a_build_started_after_the_stop_starts_no_client() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    ctx.std.fs.write(ctx.std.env.current_dir() + "/up", "")
    for _ in range(600):
        if ctx.cancellation.root.cancelled:
            break
        sleep(10)
    build = ctx.bazel.build(flags = ["--scenario=stderr_after_interrupt", "--define=marker=" + ctx.std.env.current_dir()])
    build.wait()
    return 0

late = task(implementation = _impl, summary = "x")
"#,
    );
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    let argv_log = dir.path().join("argv.log");
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("late")
        .env("BAZEL_REAL", basil_bin())
        .env("BASIL_ARGV_LOG", &argv_log)
        .env("ASPECT_CLI_CACHE", dir.path().join("cache"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    wait_until(&mut child, "the task up", || dir.path().join("up").exists());
    // SAFETY: a signal to the group this test started, as the TUI's Ctrl+C.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
    let output = wait_output(child, 60);
    let _ = got.join();
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    let invoked = std::fs::read_to_string(&argv_log).unwrap_or_default();
    assert!(
        !invoked.lines().any(|l| l.contains(" build ")),
        "no build client started: {invoked}"
    );
    let marker = format!("marker={}", dir.path().display());
    let ps = Command::new("ps")
        .args(["-axww", "-o", "pid=,command="])
        .output()
        .expect("ps");
    let alive: Vec<String> = String::from_utf8_lossy(&ps.stdout)
        .lines()
        .filter(|l| l.contains(&marker))
        .map(str::to_owned)
        .collect();
    assert!(alive.is_empty(), "clients left running: {alive:?}");
}

/// A Ctrl+C while `aspect build` waits on its server's `info` probe (basil
/// holding it, as a client waiting on a server lock) ends the run as
/// stopped, 130, not as a probe that failed.
#[test]
fn a_build_stopped_at_its_server_probe_exits_as_stopped() {
    let dir = with_task("");
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    let hold = dir.path().join("hold");
    std::fs::write(&hold, "").expect("hold");
    let mut cmd = cli(dir.path());
    cmd.args(["build", "//..."])
        .env("BAZEL_REAL", basil_bin())
        .env("BASIL_HOLD_INFO", &hold)
        .env("ASPECT_CLI_CACHE", dir.path().join("cache"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd.spawn().expect("spawn");
    let held = dir.path().join("hold.held");
    wait_until(&mut child, "the probe held", || held.exists());
    // SAFETY: a signal to the group this test started.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
    let output = wait_output(child, 60);
    assert_eq!(output.status.code(), Some(130), "{output:?}");
}

/// A stop while a bridged build is set up whose server probe answers all
/// the same (the signal reached it as it finished) starts no client, nor
/// tells the TUI a build starts: the build re-checks its stop before both.
#[test]
fn a_stop_during_set_up_starts_no_client_nor_tells_of_one() {
    let dir = with_task("");
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    let hold = dir.path().join("hold");
    std::fs::write(&hold, "").expect("hold");
    let argv_log = dir.path().join("argv.log");
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.args(["build", "//..."])
        .env("BAZEL_REAL", basil_bin())
        .env("BASIL_HOLD_INFO", &hold)
        .env("BASIL_HOLD_INFO_ANSWERS", "1")
        .env("BASIL_ARGV_LOG", &argv_log)
        .env("ASPECT_CLI_CACHE", dir.path().join("cache"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let held = dir.path().join("hold.held");
    wait_until(&mut child, "the probe held", || held.exists());
    // SAFETY: a signal to the group this test started, as the TUI's Ctrl+C.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
    let output = wait_output(child, 60);
    let got = got.join().expect("messages");
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    assert!(
        !got.iter().any(|m| m["t"] == "build"),
        "no build told: {got:?}"
    );
    let invoked = std::fs::read_to_string(&argv_log).unwrap_or_default();
    assert!(
        !invoked.lines().any(|l| l.starts_with("build ")),
        "no build client started: {invoked}"
    );
}

/// A cleanup build a task defers past its stop (`ctx.defer`, which runs
/// within the stop's grace and the exit window after it, before the
/// processes still running are killed), on a token of its own
/// (`cancellation = ctx.cancellation.new()`), runs to its end: its server's
/// probe and its aspects' are bound to that token too, not to the stopped
/// root. A query there, with no token, runs on a token of its own.
#[test]
fn a_cleanup_build_after_the_stop_runs() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    here = ctx.std.env.current_dir()
    aspect = ctx.bazel.aspect(implementation = "def _a(t, c):\n    return []\na = aspect(implementation = _a)\n", symbol = "a")

    def _cleanup():
        ctx.std.fs.write(here + "/queried", str(len(ctx.bazel.query("//..."))))
        build = ctx.bazel.build(flags = ["--scenario=success"], aspects = [aspect], cancellation = ctx.cancellation.new())
        ctx.std.fs.write(here + "/cleaned", str(build.wait().success))

    ctx.defer(_cleanup)
    ctx.std.fs.write(here + "/up", "")
    for _ in range(600):
        if ctx.cancellation.root.cancelled:
            return 130
        sleep(10)
    return 0

cleanup = task(implementation = _impl, summary = "x", keep_history = False)
"#,
    );
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    let argv_log = dir.path().join("argv.log");
    let mut cmd = cli(dir.path());
    cmd.arg("cleanup")
        .env("BAZEL_REAL", basil_bin())
        .env("BASIL_ARGV_LOG", &argv_log)
        .env("BASIL_OUTPUT_BASE", dir.path().join("base"))
        .env("ASPECT_CLI_CACHE", dir.path().join("cache"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd.spawn().expect("spawn");
    wait_until(&mut child, "the task up", || dir.path().join("up").exists());
    // SAFETY: a signal to the group this test started.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
    let output = wait_output_any(child, 60);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("queried")).unwrap_or_default(),
        "0",
        "{output:?}"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("cleaned")).unwrap_or_default(),
        "True",
        "{output:?}"
    );
    let invoked = std::fs::read_to_string(&argv_log).unwrap_or_default();
    assert!(
        invoked
            .lines()
            .any(|l| l.starts_with("build ") && l.contains("--aspects=")),
        "the build carried its aspect: {invoked}"
    );
}

/// A bridged run stopped twice while a process it left behind still holds
/// its output pipe (whose passing on a forced exit waits out for up to
/// 2s) ends its record before that wait: killed 600 ms after the second
/// stop, as the TUI kills its runs, its record reads cancelled. The
/// process left behind writes its pid (`left.pid`) so the test can kill it
/// however it ends.
#[test]
fn a_bridged_run_stopped_twice_ends_its_record_before_its_leftovers() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    left = "trap \"\" INT TERM; echo $$ > left.tmp; mv left.tmp left.pid; exec sleep 30"
    ctx.std.process.command("sh").args(["-c", "sh -c '%s' & echo left" % left]).spawn().wait()
    ctx.std.fs.write(ctx.std.env.current_dir() + "/up", "")
    for _ in range(600):
        sleep(100)
    return 0

leaves = task(implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("leaves")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let _cleanup = common::KillIfRunning {
        pid: wait_lines(&mut child, &dir.path().join("left.pid"), 1)
            .trim()
            .parse()
            .expect("the left process's pid"),
        command: "sleep 30",
    };
    wait_until(&mut child, "the task up", || dir.path().join("up").exists());
    let group = child.id() as i32;
    for _ in 0..2 {
        // SAFETY: a signal to the group this test started.
        unsafe { libc::kill(-group, libc::SIGINT) };
        std::thread::sleep(Duration::from_millis(200));
    }
    std::thread::sleep(Duration::from_millis(400));
    let _ = child.kill();
    let _ = child.wait();
    // SAFETY: the process left behind, in the group this test started.
    unsafe { libc::kill(-group, libc::SIGKILL) };
    drop(got);
    let records = records(dir.path());
    let (_, record) = records.first().expect("a record");
    assert_eq!(record["status"], "ended", "{record}");
    assert_eq!(record["cancelled"], true, "{record}");
}

/// A run with the terminal stopped by a signal to the CLI (SIGTERM, as an
/// orchestrator sends, once or twice) ends as stopped: 143, its record
/// cancelled, the task's code after the program never reached.
#[test]
fn a_terminal_run_stopped_by_sigterm_ends_cancelled() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "echo LENT-UP; exec sleep 30"]).run_with_terminal()
    print("AFTER-THE-PROGRAM")
    return 0

t = task(implementation = _impl, summary = "x")
"#,
    );
    for times in [1, 2] {
        let mut cli = OnPty::start(dir.path(), &["t"]);
        cli.wait_for("LENT-UP");
        let aspect = cli.cli_pid();
        for _ in 0..times {
            // SAFETY: a signal to the CLI this test started.
            unsafe { libc::kill(aspect, libc::SIGTERM) };
            std::thread::sleep(Duration::from_millis(100));
        }
        let status = cli.wait();
        assert_eq!(status.code(), Some(143), "{times}: {:?}", cli.text());
        assert!(
            !cli.text().contains("AFTER-THE-PROGRAM"),
            "{times}: {:?}",
            cli.text()
        );
        let records = records(dir.path());
        let (_, record) = records
            .iter()
            .max_by_key(|(_, r)| r["started"].as_str().unwrap_or("").to_owned())
            .expect("a record");
        assert_eq!(record["cancelled"], true, "{times}: {record}");
        assert_eq!(record["exit_code"], 143, "{times}: {record}");
    }
}

/// A SIGTERM to a run's whole process group, as a terminal's Ctrl+C or a
/// session's hangup reaches it, ending the child its task waits on in the
/// same moment, with the signal watcher held back 150 ms before it records
/// the stop (`ASPECT_TEST_SIGNAL_WATCHER_DELAY_MS`), as a loaded machine
/// holds it: the run's verdict, and a status surface's final update the
/// task sends meanwhile (`phases`), and `ctx.cancellation.exit_code` read
/// after the wait, see the stop the signal handler noted: the record reads
/// cancelled, never the child's failure, and the exit code reads 143.
#[test]
fn a_stop_that_ends_the_waited_child_reads_cancelled() {
    let dir = with_task(
        r#"load("@aspect//private/lib/lifecycle.axl", "Phase", "phases")

def _waited(ctx):
    child = ctx.std.process.command("sh").args(["-c", "touch \"$1\"; sleep 30", "sh", ctx.args.up]).spawn()
    code = child.wait().code
    print("EXIT-CODE=%s" % ctx.cancellation.exit_code)
    return code or 1

waits = task(implementation = _waited, summary = "x", args = {"up": args.string(default = "")})

def _surfaced(ctx):
    ph = phases.new(ctx, {})
    ph.update("running", "waiting", phase = Phase(name = "wait"))
    code = _waited(ctx)
    return ph.update("failed", "the child failed", final = True, exit_code = code)

surfaced = task(implementation = _surfaced, summary = "x", args = {"up": args.string(default = "")})
"#,
    );
    for task in ["waits", "surfaced"] {
        let up = dir.path().join(format!("up-{task}"));
        let mut cmd = cli(dir.path());
        cmd.args([task, &format!("--up={}", up.display())])
            .env("ASPECT_TEST_SIGNAL_WATCHER_DELAY_MS", "150")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let child = cmd.spawn().expect("spawn");
        let deadline = Instant::now() + Duration::from_secs(60);
        while !up.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        let started = up.exists();
        // SAFETY: a signal to the group this test's own child leads.
        unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) };
        let output = wait_output_any(child, 60);
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(started, "{task}: its child never started: {said}");
        // The task's own code: its child failed as the stop ended it.
        assert_eq!(output.status.code(), Some(1), "{task}: {said}");
        let records = records(dir.path());
        let (_, record) = records
            .iter()
            .find(|(_, r)| r["argv"].to_string().contains(task))
            .expect("its record");
        assert_eq!(
            (&record["cancelled"], &record["exit_code"]),
            (&serde_json::json!(true), &serde_json::json!(1)),
            "{task}: {record}\n{said}"
        );
        assert!(!said.contains("Failed"), "{task}: {said}");
        assert!(said.contains("EXIT-CODE=143"), "{task}: {said}");
    }
}

/// A program lent the terminal that leaves a job running in its group
/// (`sleep 30 &`): a run that ends normally spares it, as nothing cancelled
/// its token; cancelling the token after the lend, or stopping the run,
/// stops it, as the group stays bound until it is empty.
#[test]
fn a_lent_programs_leftover_job_is_stopped_by_a_cancel_or_a_stop_only() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    token = ctx.cancellation.root.child()
    ctx.std.process.command("sh").args(["-c", "sleep 30 & echo $! > job.pid"]).run_with_terminal(cancellation = token)
    print("LENT-DONE")
    if ctx.args.mode == "cancel":
        token.cancel()
        sleep(6000)
    elif ctx.args.mode == "stop":
        for _ in range(600):
            if ctx.cancellation.root.cancelled:
                print("SAW-STOP")
                break
            sleep(50)
    return 0

t = task(implementation = _impl, summary = "x", args = {"mode": args.string(default = "normal")})
"#,
    );
    // SAFETY: a probe of a pid this test's run started.
    let signalable = |pid: i32| unsafe { libc::kill(pid, 0) } == 0;
    let alive = |pid: i32| signalable(pid) && !zombie(pid);
    // Polled by `kill(pid, 0)` alone; `ps` only at the deadline, for a
    // killed job its new parent has yet to reap.
    let gone_within = |pid: i32, secs: u64| {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while signalable(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        !alive(pid)
    };
    for mode in ["normal", "cancel", "stop"] {
        let _ = std::fs::remove_file(dir.path().join("job.pid"));
        let mut cli = OnPty::start(dir.path(), &["t", &format!("--mode={mode}")]);
        cli.wait_for("LENT-DONE");
        let mut job = KilledOnDrop(
            std::fs::read_to_string(dir.path().join("job.pid"))
                .expect("job.pid")
                .trim()
                .parse()
                .expect("pid"),
        );
        match mode {
            "normal" => {
                let status = cli.wait();
                let spared = alive(job.0);
                assert!(status.success(), "{:?}", cli.text());
                assert!(spared, "a normal end spares the lent program's job");
            }
            "cancel" => {
                let gone = gone_within(job.0, 5);
                assert!(gone, "its token's cancel stops the job: {:?}", cli.text());
                job.disarm();
                assert!(cli.wait().success(), "{:?}", cli.text());
            }
            _ => {
                let aspect = cli.cli_pid();
                // SAFETY: a signal to the CLI this test started.
                unsafe { libc::kill(aspect, libc::SIGTERM) };
                let gone = gone_within(job.0, 8);
                assert!(gone, "stopping the run stops the job: {:?}", cli.text());
                job.disarm();
                // The task saw the stop and returned 0 on its own.
                assert!(cli.wait().success(), "{:?}", cli.text());
                assert!(cli.text().contains("SAW-STOP"), "{:?}", cli.text());
            }
        }
    }
}

/// A process this test's run left running, killed (SIGKILL) when this is
/// dropped, as a failed assertion unwinds, unless [`KilledOnDrop::disarm`]
/// says it is gone.
struct KilledOnDrop(i32);

impl KilledOnDrop {
    /// It is gone: nothing to kill, its pid free for another process.
    fn disarm(&mut self) {
        self.0 = 0;
    }
}

impl Drop for KilledOnDrop {
    fn drop(&mut self) {
        if self.0 > 0 {
            // SAFETY: a signal to the process this test's run started.
            unsafe { libc::kill(self.0, libc::SIGKILL) };
        }
    }
}

/// Whether `pid` is a zombie, waiting to be reaped: no longer running.
fn zombie(pid: i32) -> bool {
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .stderr(Stdio::null())
        .output()
        .expect("ps");
    String::from_utf8_lossy(&out.stdout).trim().starts_with('Z')
}

/// A SIGTERM that reaches the CLI and the program it lent the terminal at
/// once, as a hangup or an orchestrator's signal to both does, in either
/// order, the signal watcher held back 150 ms
/// (`ASPECT_TEST_SIGNAL_WATCHER_DELAY_MS`): the program's end is never read
/// as how it ended alone, even where the CLI's handler runs 20 ms after
/// the program ended (`wait_for_stop_note`); the run ends as stopped, 143,
/// nothing after the program run.
#[test]
fn a_stop_that_ends_a_lent_program_too_ends_the_run() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "echo LENT-UP; exec sleep 30"]).run_with_terminal()
    print("AFTER-THE-PROGRAM")
    return 0

t = task(implementation = _impl, summary = "x")
"#,
    );
    for program_first in [false, true] {
        let mut cli = OnPty::start_with(
            dir.path(),
            &["t"],
            &[("ASPECT_TEST_SIGNAL_WATCHER_DELAY_MS", "150")],
        );
        cli.wait_for("LENT-UP");
        let aspect = cli.cli_pid();
        let program = foreground_of(&cli.master);
        assert!(
            program > 0 && program != aspect,
            "the program has the terminal"
        );
        // SAFETY: signals to the CLI this test started and the program it
        // lent the terminal to.
        unsafe {
            if program_first {
                libc::kill(-program, libc::SIGTERM);
                // Late, as a loaded machine runs the CLI's handler late:
                // after the program's end is read, within the wait for the
                // handler's note.
                std::thread::sleep(Duration::from_millis(20));
                libc::kill(aspect, libc::SIGTERM);
            } else {
                libc::kill(aspect, libc::SIGTERM);
                libc::kill(-program, libc::SIGTERM);
            }
        }
        let status = cli.wait();
        let order = if program_first {
            "program first"
        } else {
            "CLI first"
        };
        assert_eq!(status.code(), Some(143), "{order}: {:?}", cli.text());
        assert!(
            !cli.text().contains("AFTER-THE-PROGRAM"),
            "{order}: {:?}",
            cli.text()
        );
    }
}

/// A program lent the terminal after the run was stopped, from a
/// `ctx.defer` (cleanup, the case `run_with_terminal()`'s docs name), runs
/// and ends with its own status: the stop from before it started is not
/// read as its end.
#[test]
fn a_program_lent_the_terminal_after_a_stop_ends_with_its_own_status() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _lend(ctx):
    status = ctx.std.process.command("sh").args(["-c", "echo PROGRAM-RAN"]).run_with_terminal()
    print("AFTER code=%s" % status.code)

def _impl(ctx):
    ctx.defer(_lend, ctx)
    print("LOOPING")
    for _ in range(600):
        if ctx.cancellation.root.cancelled:
            break
        sleep(50)
    print("SAW-STOP")
    return 0

t = task(implementation = _impl, summary = "x")
"#,
    );
    let mut cli = OnPty::start(dir.path(), &["t"]);
    cli.wait_for("LOOPING");
    // SAFETY: a signal to the CLI this test started.
    unsafe { libc::kill(cli.cli_pid(), libc::SIGTERM) };
    cli.wait_for("AFTER code=");
    let status = cli.wait();
    let text = cli.text();
    let ran = text.find("PROGRAM-RAN").expect("the program ran");
    let after = text.find("AFTER code=0").expect("its own status");
    assert!(
        text.find("SAW-STOP").is_some_and(|saw| saw < ran),
        "{text:?}"
    );
    assert!(ran < after, "{text:?}");
    assert!(status.success(), "{text:?}");
}

/// A CLI started with SIGTERM blocked (as whatever started it left it, a
/// small wrapper that blocks it and execs here) unblocks it as it starts:
/// a `kill -TERM` stops the run, which sees it and ends, never held unseen.
#[test]
fn a_stop_blocked_by_what_started_the_cli_still_stops_the_run() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    ctx.std.fs.write(ctx.args.up, "")
    for _ in range(600):
        if ctx.cancellation.root.cancelled:
            print("SAW-STOP")
            return 0
        sleep(50)
    return 3

t = task(implementation = _impl, summary = "x", args = {"up": args.string(default = "")})
"#,
    );
    let up = dir.path().join("up");
    let mut cmd = cli(dir.path());
    cmd.args(["t", &format!("--up={}", up.display())])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    // SAFETY: only the signal mask, async-signal-safe, between fork and
    // exec.
    unsafe {
        cmd.pre_exec(|| {
            let mut term: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut term);
            libc::sigaddset(&mut term, libc::SIGTERM);
            libc::pthread_sigmask(libc::SIG_BLOCK, &term, std::ptr::null_mut());
            Ok(())
        });
    }
    let child = cmd.spawn().expect("spawn");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !up.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let started = up.exists();
    // SAFETY: a signal to the CLI this test started.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let output = wait_output_any(child, 20);
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(started, "the task never started: {said}");
    assert_eq!(output.status.code(), Some(0), "{said}");
    assert!(said.contains("SAW-STOP"), "{said}");
    let records = records(dir.path());
    let (_, record) = records.first().expect("a record");
    assert_eq!(record["cancelled"], true, "{record}");
}

/// A program lent the terminal on a token the task cancelled itself is
/// stopped by it alone: the task goes on, as with any child it stopped,
/// and exits as it returns.
#[test]
fn a_terminal_run_on_a_token_the_task_cancelled_goes_on() {
    let dir = with_task(
        r#"def _impl(ctx):
    token = ctx.cancellation.new()
    token.cancel()
    ctx.std.process.command("sh").args(["-c", "sleep 30"]).run_with_terminal(cancellation = token)
    print("AFTER-ITS-OWN-CANCEL")
    return 0

t = task(implementation = _impl, summary = "x")
"#,
    );
    let mut cli = OnPty::start(dir.path(), &["t"]);
    cli.wait_for("AFTER-ITS-OWN-CANCEL");
    let status = cli.wait();
    assert_eq!(status.code(), Some(0), "{:?}", cli.text());
}

/// Two programs lent the terminal in a row, the screen released before
/// them having read Ctrl+C as a key: the interrupts the first one's end
/// left off for a take that never came are on for the second, which a
/// Ctrl+C reaches.
#[test]
fn a_ctrl_c_reaches_the_second_of_two_lends() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.term.take(alternate = True, interrupts = False).release()
    ctx.std.process.command("sh").args(["-c", "echo FIRST-LEND"]).run_with_terminal()
    ctx.std.process.command("sh").args(["-c", "trap 'echo GOT-INT; exit 0' INT; echo SECOND-READY; while :; do sleep 0.05; done"]).run_with_terminal()
    print("ALL-DONE")
    return 0

t = task(implementation = _impl, summary = "x")
"#,
    );
    let mut cli = OnPty::start(dir.path(), &["t"]);
    cli.wait_for("SECOND-READY");
    cli.type_keys(b"\x03");
    cli.wait_for("GOT-INT");
    cli.wait_for("ALL-DONE");
    let status = cli.wait();
    assert_eq!(status.code(), Some(0), "{:?}", cli.text());
}

/// A program `exec()` or `run_with_terminal()` runs gets SIGHUP as the
/// CLI got it, ignored under `nohup`, at its default otherwise; SIGPIPE
/// always at its default (the Rust runtime ignores it in the CLI).
#[test]
fn exec_keeps_a_signal_the_cli_was_started_ignoring() {
    let dir = with_task(
        r#"def _impl(ctx):
    probe = ctx.std.process.command("perl").args(["-e", 'print(($SIG{HUP} // "default") . " " . ($SIG{PIPE} // "default") . "\n")'])
    if ctx.args.lend:
        probe.run_with_terminal()
        return 0
    probe.exec()
    return 1

hup = task(implementation = _impl, summary = "x", keep_history = False, args = {"lend": args.boolean(default = False)})
"#,
    );
    for (nohup, want) in [(true, "IGNORE default"), (false, "default default")] {
        let mut cmd = cli(dir.path());
        cmd.arg("hup").stdout(Stdio::piped()).stderr(Stdio::piped());
        if nohup {
            // SAFETY: only a disposition change between fork and exec.
            unsafe {
                cmd.pre_exec(|| {
                    libc::signal(libc::SIGHUP, libc::SIG_IGN);
                    Ok(())
                });
            }
        }
        let output = wait_output(cmd.spawn().expect("spawn"), 60);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            want,
            "exec, nohup {nohup}: {output:?}"
        );
    }
    // Lent the terminal: on a pty, as `run_with_terminal()` needs one.
    let mut cli = OnPty::start(dir.path(), &["hup", "--lend"]);
    cli.wait_for("default default");
    let status = cli.wait();
    assert_eq!(status.code(), Some(0), "{:?}", cli.text());
}

/// A program a bridged run handed over to that ends on its own tells the
/// TUI its code, not cancelled; one a stop ended, its code and cancelled.
#[test]
fn a_handed_over_program_says_how_it_ended() {
    let dir = with_task(
        r#"def _impl(ctx):
    if ctx.args.stop:
        script = "trap 'exit 7' INT; echo up > up.txt; while :; do sleep 0.1; done"
    else:
        script = "exit 3"
    ctx.std.process.command("sh").args(["-c", script]).exec()
    return 1

hands = task(implementation = _impl, summary = "x", args = {"stop": args.boolean(default = False)})
"#,
    );
    for stop in [false, true] {
        let _ = std::fs::remove_file(dir.path().join("up.txt"));
        let (read, write) = std::io::pipe().expect("pipe");
        let mut cmd = cli(dir.path());
        cmd.args(["hands", &format!("--stop={stop}")])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        bridged(&mut cmd, &write, false);
        let mut child = cmd.spawn().expect("spawn");
        drop(cmd);
        drop(write);
        let got = messages(read);
        if stop {
            wait_lines(&mut child, &dir.path().join("up.txt"), 1);
            // SAFETY: a signal to the group this test started, as the TUI's
            // Ctrl+C.
            unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
        }
        let output = wait_output(child, 60);
        let got = got.join().expect("bridge reader");
        let (code, cancelled) = if stop { (7, true) } else { (3, false) };
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        let exit = exit_of(&got);
        assert_eq!(
            (&exit["code"], &exit["cancelled"]),
            (&serde_json::json!(code), &serde_json::json!(cancelled)),
            "stop {stop}: {got:?}"
        );
        assert!(
            got.iter().any(|m| m["t"] == "replaced"),
            "stop {stop}: {got:?}"
        );
    }
}

/// A program a bridged run handed over to, stopped by the TUI's SIGINT to
/// the run's group: it gets the stop, and what it wrote before and after
/// it is the run's own lines, after `replaced`, sent to the TUI and kept in
/// `ui.jsonl` and `output.log`; the run and its record read stopped, with
/// the program's code.
#[test]
fn a_stopped_handed_over_programs_lines_are_kept() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "trap 'echo stopped by INT; exit 7' INT; echo tick one; echo up > up.txt; while :; do sleep 0.1; done"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    wait_lines(&mut child, &dir.path().join("up.txt"), 1);
    // SAFETY: a signal to the group this test started, as the TUI's Ctrl+C.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
    let output = wait_output(child, 60);
    let got = got.join().expect("bridge reader");
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    let exit = exit_of(&got);
    assert_eq!(
        (&exit["code"], &exit["cancelled"]),
        (&serde_json::json!(7), &serde_json::json!(true)),
        "{got:?}"
    );
    let replaced = got
        .iter()
        .position(|m| m["t"] == "replaced")
        .unwrap_or_else(|| panic!("no replaced: {got:?}"));
    let sent: Vec<(usize, &str)> = got
        .iter()
        .enumerate()
        .filter(|(_, m)| m["t"] == "cli")
        .flat_map(|(i, m)| {
            m["lines"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(move |l| Some((i, l[0].as_str()?)))
        })
        .collect();
    let at = |want: &str| {
        sent.iter()
            .position(|(_, l)| *l == want)
            .unwrap_or_else(|| panic!("no {want:?}: {got:?}"))
    };
    assert!(at("tick one") < at("stopped by INT"), "{sent:?}");
    assert!(sent[at("tick one")].0 > replaced, "{got:?}");
    let records = records(dir.path());
    let (entry, record) = records.first().expect("a record");
    assert_eq!(
        (&record["exit_code"], &record["cancelled"]),
        (&serde_json::json!(7), &serde_json::json!(true)),
        "{record}"
    );
    let ui = std::fs::read_to_string(entry.join("ui.jsonl")).expect("ui.jsonl");
    let log = std::fs::read_to_string(entry.join("output.log")).expect("output.log");
    for line in ["tick one", "stopped by INT"] {
        assert!(ui.contains(line), "{line:?} not in ui.jsonl: {ui}");
        assert!(log.contains(line), "{line:?} not in output.log: {log}");
    }
}

/// A program a bridged run handed over to, ended by a stop to the run's
/// group while this process's handler of it is held up
/// (`ASPECT_TEST_SIGNAL_HANDLER_DELAY_MS`, as a loaded machine holds up the
/// thread it is delivered to): a SIGINT the program traps, exiting with a
/// code of its own, a SIGINT that kills it, and a SIGTERM that kills it.
/// The run's record and its `exit` read stopped each time: the program's
/// end is judged once the stop was noted.
#[test]
fn a_handed_over_program_ended_by_a_stop_reads_stopped_however_late_the_handler_runs() {
    for (program, signal, code) in [
        (
            "trap 'exit 7' INT; echo up > up.txt; while :; do sleep 0.1; done",
            libc::SIGINT,
            7,
        ),
        (
            "echo up > up.txt; while :; do sleep 0.1; done",
            libc::SIGINT,
            130,
        ),
        (
            "echo up > up.txt; while :; do sleep 0.1; done",
            libc::SIGTERM,
            143,
        ),
    ] {
        let dir = with_task(&format!(
            r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "{program}"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#
        ));
        let (read, write) = std::io::pipe().expect("pipe");
        let mut cmd = cli(dir.path());
        cmd.arg("hands")
            .env("ASPECT_TEST_SIGNAL_HANDLER_DELAY_MS", "500")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        bridged(&mut cmd, &write, false);
        let mut child = cmd.spawn().expect("spawn");
        drop(cmd);
        drop(write);
        let got = messages(read);
        wait_lines(&mut child, &dir.path().join("up.txt"), 1);
        // SAFETY: a signal to the group this test started, as the TUI's
        // Ctrl+C or a stop to the whole run.
        unsafe { libc::kill(-(child.id() as i32), signal) };
        let output = wait_output_any(child, 60);
        let got = got.join().expect("bridge reader");
        let ended = output
            .status
            .code()
            .or(output.status.signal().map(|s| 128 + s));
        assert_eq!(ended, Some(code), "{program}: {output:?}");
        let exit = exit_of(&got);
        assert_eq!(
            (&exit["code"], &exit["cancelled"]),
            (&serde_json::json!(code), &serde_json::json!(true)),
            "{program}: {exit}"
        );
        let records = records(dir.path());
        let (_, record) = records.first().expect("a record");
        assert_eq!(
            (&record["exit_code"], &record["cancelled"]),
            (&serde_json::json!(code), &serde_json::json!(true)),
            "{program}: {record}"
        );
    }
}

/// A program a bridged run handed over to that exits 130 of its own, no
/// stop sent to the run: the run waits for a stop's note a while (an end
/// a stop would explain), then reads not cancelled, in its record and its
/// `exit`, with the program's code.
#[test]
fn a_handed_over_program_exiting_130_unstopped_reads_not_cancelled() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "exit 130"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let output = wait_output(child, 60);
    let got = got.join().expect("bridge reader");
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    let exit = exit_of(&got);
    assert_eq!(
        (&exit["code"], &exit["cancelled"]),
        (&serde_json::json!(130), &serde_json::json!(false)),
        "{exit}"
    );
    let records = records(dir.path());
    let (_, record) = records.first().expect("a record");
    assert_eq!(
        (&record["exit_code"], &record["cancelled"]),
        (&serde_json::json!(130), &serde_json::json!(false)),
        "{record}"
    );
}

/// A bridged run handed over to a program leaves SIGINT to its main
/// thread, which the program's end waits for (Linux's
/// `/proc/<pid>/task/*/status`, `SigBlk`): the main thread takes it, and
/// every other thread blocks it (the program's forwarders and the thread
/// that sends the CLI's lines among them), but for the runtime's own,
/// workers and blocking-pool threads alike, which tokio names
/// `tokio-runtime-worker` (cut to 15 characters), as the threads that
/// start programs. The program gets SIGINT neither blocked nor ignored
/// (`/proc/<program pid>/status`), and so does one the task spawned
/// before, after a spawn whose output the CLI passes on (its forwarders
/// started with SIGINT blocked, the task's thread's mask put back as it
/// was); the handed-over program alone would not show it, as its signals
/// are reset as an exec's are. Some threads start only after the program
/// does, so the threads are read again until it holds, 60 s at most.
#[cfg(target_os = "linux")]
#[test]
fn a_handed_over_runs_sigint_is_left_to_its_main_thread() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("true").spawn().wait()
    ctx.std.process.command("sh").args(["-c", "grep -E '^Sig(Blk|Ign):' /proc/$$/status > spawned.txt"]).spawn().wait()
    ctx.std.process.command("sh").args(["-c", "echo $$ > up.txt; sleep 90"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let pid = child.id();
    wait_lines(&mut child, &dir.path().join("up.txt"), 1);
    let program: u32 = std::fs::read_to_string(dir.path().join("up.txt"))
        .expect("up.txt")
        .trim()
        .parse()
        .expect("the program's pid");
    let sigint = 1u64 << (libc::SIGINT - 1);
    // A mask field (`SigBlk:`, `SigIgn:`) of a `/proc` status file.
    let mask = |status: &str, name: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(name))
            .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())
            .unwrap_or_default()
    };
    // What is wrong with the run's and the program's masks, if anything.
    // A program the task spawned after one whose output was passed on.
    let spawned = std::fs::read_to_string(dir.path().join("spawned.txt")).expect("spawned.txt");
    assert_eq!(
        (mask(&spawned, "SigBlk:") | mask(&spawned, "SigIgn:")) & sigint,
        0,
        "a program the task spawned blocks or ignores SIGINT: {spawned}"
    );
    let problem = || -> Option<String> {
        let Ok(status) = std::fs::read_to_string(format!("/proc/{program}/status")) else {
            return Some(format!("no status for the program, {program}"));
        };
        if (mask(&status, "SigBlk:") | mask(&status, "SigIgn:")) & sigint != 0 {
            return Some(format!("the program blocks or ignores SIGINT: {status}"));
        }
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            return Some(format!("no threads for the run, {pid}"));
        };
        let mut threads = vec![];
        for task in tasks.flatten() {
            let task = task.path();
            let Ok(status) = std::fs::read_to_string(task.join("status")) else {
                continue;
            };
            let Some(tid) = task
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            let name = status
                .lines()
                .find_map(|l| l.strip_prefix("Name:"))
                .map(|v| v.trim().to_owned())
                .unwrap_or_default();
            threads.push((tid, name, mask(&status, "SigBlk:") & sigint != 0));
        }
        if !threads.iter().any(|(tid, _, _)| *tid == pid) {
            return Some(format!("no main thread: {threads:?}"));
        }
        for name in ["program-bridge", "cli-lines"] {
            if !threads.iter().any(|(_, n, _)| n == name) {
                return Some(format!("no {name}: {threads:?}"));
            }
        }
        threads.iter().find_map(|(tid, name, sigint_blocked)| {
            if *tid == pid {
                sigint_blocked.then(|| format!("the main thread blocks SIGINT: {threads:?}"))
            } else {
                (name != "tokio-runtime-w" && !sigint_blocked)
                    .then(|| format!("thread {tid} ({name}) takes SIGINT: {threads:?}"))
            }
        })
    };
    let mut last = None;
    wait_until(&mut child, "SIGINT left to the main thread", || {
        let now = problem();
        if now.is_some() && now != last {
            eprintln!("{}", now.as_deref().unwrap_or_default());
        }
        last = now;
        last.is_none()
    });
    // SAFETY: a signal to the group this test started.
    unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
    let _ = wait_output_any(child, 30);
    let _ = got.join();
}

/// A program a bridged run handed over to floods its output while the
/// TUI has stopped reading the bridge (not gone: its pipe full): ended by
/// the run's SIGINT, the run still ends by the same signal soon after, not
/// at the stop's grace, its record written, though the end message cannot
/// be sent.
#[test]
fn a_handed_over_program_stopped_while_the_tui_reads_nothing_ends() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "echo up > up.txt; while :; do echo flood flood flood flood flood; done"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    wait_lines(&mut child, &dir.path().join("up.txt"), 1);
    // Long enough for the flood to fill the bridge's pipe.
    std::thread::sleep(Duration::from_millis(500));
    let started = Instant::now();
    // SAFETY: a signal to the group this test started, as the TUI's Ctrl+C.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
    let output = wait_output_any(child, 30);
    let took = started.elapsed();
    assert_eq!(output.status.signal(), Some(libc::SIGINT), "{output:?}");
    assert!(took < Duration::from_secs(7), "{took:?}");
    drop(read);
    let records = records(dir.path());
    let (_, record) = records.first().expect("a record");
    assert_eq!(
        (&record["exit_code"], &record["cancelled"]),
        (&serde_json::json!(130), &serde_json::json!(true)),
        "{record}"
    );
}

/// A program a bridged run handed over to writes on while the TUI reads
/// nothing of the bridge, so its pipe fills and a send waits on it,
/// holding the bridge: stopped by the run's SIGINT, the run still ends,
/// with the program's code, within the bound on sends after the reap, and
/// `output.log` and `ui.jsonl` keep every line it wrote and the end,
/// `exit` among it, though the bridge could take none of it.
#[test]
fn a_handed_over_programs_end_is_bounded_on_a_full_bridge() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "trap 'exit 9' INT; echo up > up.txt; n=0; while :; do seq 1 200; n=$((n + 200)); echo $n > n.txt; sleep 0.01; done"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    wait_lines(&mut child, &dir.path().join("up.txt"), 1);
    std::thread::sleep(Duration::from_millis(1500));
    let stopped = Instant::now();
    // SAFETY: a signal to the group this test started, as the TUI's Ctrl+C.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
    let output = wait_output(child, 30);
    let took = stopped.elapsed();
    drop(read);
    assert_eq!(output.status.code(), Some(9), "{output:?}");
    // The bound on sends after the reap (2 s) and the end's (0.5 s), with
    // room for a loaded machine.
    assert!(took < Duration::from_secs(6), "{took:?}");
    let written: usize = std::fs::read_to_string(dir.path().join("n.txt"))
        .expect("n.txt")
        .trim()
        .parse()
        .expect("a count");
    assert!(written > 0);
    let records = records(dir.path());
    let (entry, record) = records.first().expect("a record");
    assert_eq!(record["exit_code"], 9, "{record}");
    let log = std::fs::read_to_string(entry.join("output.log")).expect("output.log");
    let in_log = log
        .lines()
        .filter(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()))
        .count();
    assert!(in_log >= written, "output.log: {in_log} of {written}");
    let ui = std::fs::read_to_string(entry.join("ui.jsonl")).expect("ui.jsonl");
    let messages: Vec<serde_json::Value> = ui
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let in_ui = messages
        .iter()
        .filter(|m| m["t"] == "cli")
        .flat_map(|m| m["lines"].as_array().cloned().unwrap_or_default())
        .filter(|l| {
            l[0].as_str()
                .is_some_and(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
        })
        .count();
    assert!(in_ui >= written, "ui.jsonl: {in_ui} of {written}");
    let exit = messages
        .iter()
        .find(|m| m["t"] == "exit")
        .unwrap_or_else(|| panic!("no exit in ui.jsonl"));
    assert_eq!(exit["code"], 9, "{exit}");
}

/// A TUI that stops reading the bridge while a handed-over program writes,
/// and reads again once the sends after the program's reap gave up (the
/// run's `exit` in `ui.jsonl`, kept before the bridge's end is sent): the
/// bridge then holds the lines it took, in order, then one `cli` message
/// counting those it did not get (`dropped`), then the `exit`, nothing
/// else; the lines it got and those it did not are all the program wrote,
/// and `ui.jsonl` has every one.
#[test]
fn a_bridge_that_fell_behind_says_how_many_lines_it_missed() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "seq 1 30000; echo done > done.txt; exit 3"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    // Read until the program's line 25000, then stop.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        let mut lines = std::io::BufReader::new(read);
        let mut taken = vec![];
        let mut line = String::new();
        loop {
            line.clear();
            if lines.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            taken.push(line.clone());
            if line.contains(r#"["25000""#) {
                break;
            }
        }
        let _ = tx.send((lines, taken));
    });
    let Ok((mut lines, mut taken)) = rx.recv_timeout(Duration::from_secs(60)) else {
        panic!("no line 25000: {:?}", wait_output_any(child, 5));
    };
    // Once the end is under way: past the bound on sends after the reap,
    // which a send waiting on the full bridge gave up at, its `exit` kept
    // in `ui.jsonl` before the bridge is written to.
    wait_lines(&mut child, &dir.path().join("done.txt"), 1);
    wait_until(&mut child, "the exit in ui.jsonl", || {
        records(dir.path()).iter().any(|(entry, _)| {
            std::fs::read_to_string(entry.join("ui.jsonl"))
                .is_ok_and(|ui| ui.contains(r#""t":"exit""#))
        })
    });
    let mut rest = vec![];
    let _ = std::io::Read::read_to_end(&mut lines, &mut rest);
    taken.extend(String::from_utf8_lossy(&rest).lines().map(str::to_owned));
    let output = wait_output(child, 30);
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let got: Vec<serde_json::Value> = taken
        .iter()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let numbers: Vec<u64> = got
        .iter()
        .filter(|m| m["t"] == "cli")
        .flat_map(|m| m["lines"].as_array().cloned().unwrap_or_default())
        .filter_map(|l| l[0].as_str().and_then(|t| t.parse().ok()))
        .collect();
    let dropped: u64 = got.iter().filter_map(|m| m["dropped"].as_u64()).sum();
    assert!(numbers.windows(2).all(|w| w[0] < w[1]), "in order");
    assert!(
        dropped > 0,
        "the bridge never fell behind: {} lines, ending {:?}",
        numbers.len(),
        &taken[taken.len().saturating_sub(3)..]
    );
    // A line given up on part-written is dropped as no JSON, uncounted.
    let counted = numbers.len() as u64 + dropped;
    assert!((29000..=30000).contains(&counted), "{counted}");
    let last = got.len() - 1;
    assert_eq!(got[last]["t"], "exit", "{:?}", &got[last]);
    assert_eq!(
        got[last - 1]["dropped"],
        dropped,
        "the count just before the exit"
    );
    let records = records(dir.path());
    let (entry, _) = records.first().expect("a record");
    let ui = std::fs::read_to_string(entry.join("ui.jsonl")).expect("ui.jsonl");
    let in_ui = ui
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|m| m["t"] == "cli")
        .flat_map(|m| m["lines"].as_array().cloned().unwrap_or_default())
        .filter(|l| l[0].as_str().is_some_and(|t| t.parse::<u64>().is_ok()))
        .count();
    assert_eq!(in_ui, 30000);
}

/// A program a bridged run handed over to that ignores the stop, with an
/// unended line written in the same write as a whole one (so once the run
/// kept the whole line, `ui.jsonl` has it, it holds the unended one):
/// killed once a second stop comes, its unended line still reaches
/// `output.log`.
#[test]
fn a_killed_handed_over_programs_unended_line_is_kept() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "trap '' INT; printf 'whole\\npartial-progress'; sleep 100"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let group = child.id() as i32;
    let kept_whole = || {
        records(dir.path()).first().is_some_and(|(entry, _)| {
            std::fs::read_to_string(entry.join("ui.jsonl"))
                .is_ok_and(|ui| ui.contains(r#"["whole""#))
        })
    };
    wait_until(&mut child, "the whole line in ui.jsonl", kept_whole);
    // SAFETY: signals to the group this test started, as the TUI's Ctrl+C.
    unsafe { libc::kill(-group, libc::SIGINT) };
    std::thread::sleep(Duration::from_millis(300));
    unsafe { libc::kill(-group, libc::SIGINT) };
    let output = wait_output(child, 30);
    let _ = got.join();
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    let records = records(dir.path());
    let (entry, _) = records.first().expect("a record");
    let log = std::fs::read_to_string(entry.join("output.log")).expect("output.log");
    assert!(log.contains("whole"), "{log}");
    assert!(log.contains("partial-progress"), "{log}");
}

/// A program a bridged run handed over to, stopped by a SIGSTOP or SIGTSTP
/// sent to it, has not ended: a second stop kills it and ends the run at
/// once, exit 130 and cancelled, rather than waiting on a program it took
/// for ended. The program ignores SIGINT and SIGTERM, so only the kill ends
/// it.
#[test]
fn a_stopped_handed_over_program_is_killed_on_the_second_stop() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "trap '' INT TERM; echo $$ > pid.txt; exec sleep 60"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let group = child.id() as i32;
    let program: i32 = wait_lines(&mut child, &dir.path().join("pid.txt"), 1)
        .trim()
        .parse()
        .expect("the program's pid");
    let _cleanup = common::KillIfRunning {
        pid: program,
        command: "sleep 60",
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !common::runs_command(program, "sleep 60") {
        assert!(
            Instant::now() < deadline,
            "the program never ran `sleep 60`"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // SAFETY: a signal to the program this test's run started.
    assert_eq!(unsafe { libc::kill(program, libc::SIGSTOP) }, 0);
    common::wait_stopped(program);
    // SAFETY: signals to the group this test started, as the TUI's Ctrl+C.
    unsafe { libc::kill(-group, libc::SIGINT) };
    let stopped_at = Instant::now();
    std::thread::sleep(Duration::from_millis(300));
    unsafe { libc::kill(-group, libc::SIGINT) };
    let output = wait_output(child, 20);
    let took = stopped_at.elapsed();
    let got = got.join().expect("bridge reader");
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    let exit = exit_of(&got);
    assert_eq!(
        (&exit["code"], &exit["cancelled"]),
        (&serde_json::json!(130), &serde_json::json!(true)),
        "{got:?}"
    );
    assert!(
        took < BRIDGED_GRACE,
        "took {took:?}: the first stop's grace ran out, not the second stop"
    );
}

/// A program a bridged run handed over to, stopped by a SIGSTOP sent to it,
/// that then got the TUI's SIGINT as its group's is continued, so it acts
/// on the SIGINT and the run ends with its code, rather than being killed
/// once the stop's grace runs out.
#[test]
fn a_stopped_handed_over_program_acts_on_its_groups_sigint() {
    const PROGRAM: &str = "trap 'exit 5' INT; echo $$ > pid.txt; while :; do sleep 0.05; done";
    let dir = with_task(&format!(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "{PROGRAM}"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#
    ));
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let group = child.id() as i32;
    let program: i32 = wait_lines(&mut child, &dir.path().join("pid.txt"), 1)
        .trim()
        .parse()
        .expect("the program's pid");
    let _cleanup = common::KillIfRunning {
        pid: program,
        command: format!("sh -c {PROGRAM}").leak(),
    };
    // SAFETY: a signal to the program this test's run started.
    assert_eq!(unsafe { libc::kill(program, libc::SIGSTOP) }, 0);
    common::wait_stopped(program);
    let started = Instant::now();
    // SAFETY: a signal to the group this test started, as the TUI's Ctrl+C.
    unsafe { libc::kill(-group, libc::SIGINT) };
    let output = wait_output(child, 20);
    let took = started.elapsed();
    let _ = got.join();
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    assert!(
        took < BRIDGED_GRACE,
        "took {took:?}: the grace ran out, the SIGINT never acted on"
    );
}

/// How long the first stop waits for a program a run handed over to before
/// it is killed, off CI (`bridged_grace` in the CLI: the body's 5s grace,
/// the 4s exit window and 2s more).
const BRIDGED_GRACE: Duration = Duration::from_secs(11);

/// A second stop that lands while the run is starting the program it
/// hands itself over to (widened with `ASPECT_TEST_HAND_OVER_SPAWN_DELAY_MS`,
/// past the stop's wait on it too) leaks no program: one that started is
/// killed with the run (it outlasts the stop's grace), one still starting
/// never runs as the run's, and the run's record has an exit code either
/// way.
#[test]
fn a_second_stop_during_the_hand_overs_spawn_leaks_nothing() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    ctx.std.fs.write("up.txt", "up\n")
    for _ in range(600):
        if ctx.cancellation.root.cancelled:
            break
        sleep(20)
    ctx.std.fs.write("cancelled.txt", "cancelled\n")
    ctx.std.process.command("sh").args(["-c", "trap '' INT TERM; sleep 2.5; echo leaked > leaked.txt"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    let runs: Vec<Option<&str>> = std::iter::repeat_n(None, 6)
        .chain([Some("300"), Some("800"), Some("300"), Some("800")])
        .collect();
    for delay in runs {
        for file in ["up.txt", "cancelled.txt", "leaked.txt"] {
            let _ = std::fs::remove_file(dir.path().join(file));
        }
        let (read, write) = std::io::pipe().expect("pipe");
        let mut cmd = cli(dir.path());
        cmd.arg("hands")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(delay) = delay {
            cmd.env("ASPECT_TEST_HAND_OVER_SPAWN_DELAY_MS", delay);
        }
        bridged(&mut cmd, &write, false);
        let mut child = cmd.spawn().expect("spawn");
        drop(cmd);
        drop(write);
        let got = messages(read);
        let group = child.id() as i32;
        wait_lines(&mut child, &dir.path().join("up.txt"), 1);
        // SAFETY: signals to the group this test started, as the TUI's
        // Ctrl+C.
        unsafe { libc::kill(-group, libc::SIGINT) };
        let cancelled = dir.path().join("cancelled.txt");
        let until = Instant::now() + Duration::from_secs(30);
        while !cancelled.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        unsafe { libc::kill(-group, libc::SIGINT) };
        let output = wait_output_any(child, 30);
        let _ = got.join();
        // Past the program's own end, had it run on.
        std::thread::sleep(Duration::from_millis(3000));
        let leaked = dir.path().join("leaked.txt").exists();
        // SAFETY: anything left in the group this test started.
        unsafe { libc::kill(-group, libc::SIGKILL) };
        assert!(!leaked, "delay {delay:?}: the program ran on: {output:?}");
        let records = records(dir.path());
        let record = records
            .iter()
            .map(|(_, r)| r)
            .max_by_key(|r| r["started"].as_str().unwrap_or_default().to_owned())
            .expect("a record");
        assert!(
            record["exit_code"].is_u64(),
            "delay {delay:?}: no exit code: {output:?} {record}"
        );
    }
}

/// A stop that came before the run handed itself over (its task wound
/// down on it, then `exec()`ed), and a second one once the program ended
/// while a grandchild ignoring SIGINT still writes, or none: the run ends
/// with the program's code, as its record and its `exit` say, not the
/// stop's. The program's code is 7, or 130 where the stop passed on as it
/// started lands before its trap is set (no `gone.txt`); runs are repeated
/// until one ended on its own.
#[test]
fn a_stop_before_the_hand_over_and_one_after_the_program_ended_keep_its_code() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    ctx.std.fs.write("up.txt", "up\n")
    for _ in range(600):
        if ctx.cancellation.root.cancelled:
            break
        sleep(100)
    ctx.std.process.command("sh").args(["-c", "(trap '' INT; while :; do echo bg; sleep 0.01; done) & trap 'echo gone > gone.txt; exit 7' INT; sleep 0.2; echo gone > gone.txt; exit 7"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    // One run: whether the program ended on its own (`gone.txt`), and the
    // run's code, which its `exit` and its record must give too.
    let run = |second: bool| -> (bool, i32) {
        for file in ["up.txt", "gone.txt"] {
            let _ = std::fs::remove_file(dir.path().join(file));
        }
        let (read, write) = std::io::pipe().expect("pipe");
        let mut cmd = cli(dir.path());
        cmd.arg("hands")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        bridged(&mut cmd, &write, false);
        let mut child = cmd.spawn().expect("spawn");
        drop(cmd);
        drop(write);
        let got = messages(read);
        let group = child.id() as i32;
        wait_lines(&mut child, &dir.path().join("up.txt"), 1);
        // SAFETY: signals to the group this test started, as the TUI's
        // Ctrl+C.
        unsafe { libc::kill(-group, libc::SIGINT) };
        let gone = dir.path().join("gone.txt");
        if second {
            // The program's end, unless the stop ended it before its trap.
            let until = Instant::now() + Duration::from_secs(30);
            while !gone.exists() && matches!(child.try_wait(), Ok(None)) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            std::thread::sleep(Duration::from_millis(400));
            unsafe { libc::kill(-group, libc::SIGINT) };
        }
        let output = wait_output_any(child, 30);
        // SAFETY: the grandchild left in the group this test started.
        unsafe { libc::kill(-group, libc::SIGKILL) };
        let got = got.join().expect("bridge reader");
        // The program's code, or, where the stop passed on as it started
        // ended it before its trap was set, its signal's.
        let code = output
            .status
            .code()
            .or(output.status.signal().map(|s| 128 + s))
            .expect("a code or a signal");
        let ended_itself = gone.exists();
        if ended_itself {
            assert_eq!(code, 7, "second {second}: {output:?}");
        } else {
            assert_eq!(code, 130, "second {second}: {output:?}");
        }
        assert_eq!(exit_of(&got)["code"], code, "second {second}: {got:?}");
        let records = records(dir.path());
        let record = records
            .iter()
            .map(|(_, r)| r)
            .max_by_key(|r| r["started"].as_str().unwrap_or_default().to_owned())
            .expect("a record");
        assert_eq!(record["exit_code"], code, "second {second}: {record}");
        (ended_itself, code)
    };
    // Until a run whose program ended on its own, the path under test.
    for second in [true, false] {
        let reached = (0..12).any(|_| run(second) == (true, 7));
        assert!(
            reached,
            "second {second}: the program never ended on its own"
        );
    }
}

/// A run whose handed-over program ended (once the TUI saw `replaced`, its
/// `go.txt`, so the run was waiting on it) while a grandchild ignoring
/// SIGINT still writes to its pipe, the CLI's signal watch slow or not
/// (`ASPECT_TEST_SIGNAL_WATCHER_DELAY_MS`): a stop once the run judged
/// that end (its record has the program's code), and a second one, end
/// the run's wait at once, the run ending with the program's code and not
/// cancelled, as its record says and its `exit` tells the TUI.
#[test]
fn a_stop_after_a_handed_over_program_ended_keeps_its_code() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "(trap '' INT; while :; do echo bg; sleep 0.01; done) & while [ ! -f go.txt ]; do sleep 0.01; done; echo done > done.txt; exit 5"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    for (run, delay) in [None, Some("300")].into_iter().enumerate() {
        for file in ["done.txt", "go.txt"] {
            let _ = std::fs::remove_file(dir.path().join(file));
        }
        let (read, write) = std::io::pipe().expect("pipe");
        let mut cmd = cli(dir.path());
        cmd.arg("hands")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(delay) = delay {
            cmd.env("ASPECT_TEST_SIGNAL_WATCHER_DELAY_MS", delay);
        }
        bridged(&mut cmd, &write, false);
        let mut child = cmd.spawn().expect("spawn");
        drop(cmd);
        drop(write);
        let (replaced, got) = messages_noting(read, "replaced");
        let group = child.id() as i32;
        // The program ends once the run is waiting on it.
        if replaced.recv_timeout(Duration::from_secs(60)).is_err() {
            // SAFETY: the group this test started, ended before failing.
            unsafe { libc::kill(-group, libc::SIGKILL) };
            panic!("no replaced: {:?}", wait_output_any(child, 5));
        }
        std::fs::write(dir.path().join("go.txt"), "go").expect("go.txt");
        wait_lines(&mut child, &dir.path().join("done.txt"), 1);
        // The run judged the program's end, and wrote it to this run's
        // record, before the stop comes.
        let judged = || {
            records(dir.path())
                .iter()
                .filter(|(_, r)| r["exit_code"] == 5)
                .count()
                > run
        };
        wait_until(&mut child, "the program's code in the record", judged);
        // SAFETY: signals to the group this test started, as the TUI's
        // Ctrl+C.
        unsafe { libc::kill(-group, libc::SIGINT) };
        std::thread::sleep(Duration::from_millis(300));
        let second = Instant::now();
        unsafe { libc::kill(-group, libc::SIGINT) };
        let output = wait_output_any(child, 30);
        let took = second.elapsed();
        // SAFETY: the grandchild left in the group this test started.
        unsafe { libc::kill(-group, libc::SIGKILL) };
        let got = got.join().expect("bridge reader");
        assert_eq!(output.status.code(), Some(5), "delay {delay:?}: {output:?}");
        assert!(
            took < Duration::from_millis(1500),
            "delay {delay:?}: {took:?}"
        );
        let exit = exit_of(&got);
        assert_eq!(
            (&exit["code"], &exit["cancelled"]),
            (&serde_json::json!(5), &serde_json::json!(false)),
            "delay {delay:?}: {got:?}"
        );
    }
    for (_, record) in records(dir.path()) {
        assert_eq!(
            (&record["exit_code"], &record["cancelled"]),
            (&serde_json::json!(5), &serde_json::json!(false)),
            "{record}"
        );
    }
}

/// A second Ctrl+C while a run whose handed-over program already ended
/// waits for what a grandchild ignoring it still writes ends the run at
/// once, with the program's code, rather than after the wait, the CLI's
/// signal watch slow or not (`ASPECT_TEST_SIGNAL_WATCHER_DELAY_MS`).
#[test]
fn a_second_stop_ends_the_wait_for_a_handed_over_programs_grandchild() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "(trap '' INT; while :; do echo bg; sleep 0.01; done) & trap 'echo gone > gone.txt; exit 7' INT; echo up > up.txt; while :; do sleep 0.1; done"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    for delay in [None, Some("300")] {
        for file in ["up.txt", "gone.txt"] {
            let _ = std::fs::remove_file(dir.path().join(file));
        }
        let (read, write) = std::io::pipe().expect("pipe");
        let mut cmd = cli(dir.path());
        cmd.arg("hands")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(delay) = delay {
            cmd.env("ASPECT_TEST_SIGNAL_WATCHER_DELAY_MS", delay);
        }
        bridged(&mut cmd, &write, false);
        let mut child = cmd.spawn().expect("spawn");
        drop(cmd);
        drop(write);
        let got = messages(read);
        let group = child.id() as i32;
        wait_lines(&mut child, &dir.path().join("up.txt"), 1);
        // SAFETY: signals to the group this test started, as the TUI's
        // Ctrl+C.
        unsafe { libc::kill(-group, libc::SIGINT) };
        wait_lines(&mut child, &dir.path().join("gone.txt"), 1);
        std::thread::sleep(Duration::from_millis(200));
        let second = Instant::now();
        unsafe { libc::kill(-group, libc::SIGINT) };
        let output = wait_output_any(child, 30);
        let took = second.elapsed();
        // SAFETY: the grandchild left in the group this test started.
        unsafe { libc::kill(-group, libc::SIGKILL) };
        let _ = got.join();
        assert_eq!(output.status.code(), Some(7), "delay {delay:?}: {output:?}");
        assert!(
            took < Duration::from_millis(1500),
            "delay {delay:?}: {took:?}"
        );
    }
}

/// A program a bridged run handed over to that writes faster than a slow
/// TUI reads, and exits with output still in its pipe: `output.log` and
/// `ui.jsonl` keep every line, the feed letting none go (`dropped`).
#[test]
fn a_slow_tui_loses_none_of_a_handed_over_programs_last_lines() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "i=0; while [ $i -lt 5 ]; do seq 1 10000; i=$((i+1)); done; exit 3"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    let (mut read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    // 4 KiB every 20 ms, till the end.
    let slow = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while read.read(&mut buf).unwrap_or(0) > 0 {
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let output = wait_output(child, 120);
    let _ = slow.join();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let records = records(dir.path());
    let (entry, _) = records.first().expect("a record");
    let numbers = |text: &str| {
        text.lines()
            .filter(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()))
            .count()
    };
    let log = std::fs::read_to_string(entry.join("output.log")).expect("output.log");
    assert_eq!(numbers(&log), 50000, "output.log");
    let ui = std::fs::read_to_string(entry.join("ui.jsonl")).expect("ui.jsonl");
    let (mut kept, mut dropped) = (0, 0);
    for message in ui
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
    {
        if message["t"] == "cli" {
            dropped += message["dropped"].as_u64().unwrap_or(0);
            kept += message["lines"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|l| {
                    l[0].as_str()
                        .is_some_and(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
                })
                .count() as u64;
        }
    }
    assert_eq!((kept, dropped), (50000, 0));
    assert!(ui.lines().any(|l| l.contains(r#""t":"exit""#)), "no exit");
}

/// A program a bridged run handed over to that exits with a full pipe
/// (about 60 KiB), each read of it passed on slowly
/// (`ASPECT_TEST_FORWARD_PASS_DELAY_MS`), so that passing on what it left
/// outlasts the sends' bound and the grace after it: `output.log` and
/// `ui.jsonl` still keep every line.
#[test]
fn a_handed_over_programs_leftovers_are_passed_on_however_slowly() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "seq 1 12000; exit 3"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .env("ASPECT_TEST_FORWARD_PASS_DELAY_MS", "700")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let output = wait_output(child, 120);
    let _ = got.join();
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let records = records(dir.path());
    let (entry, _) = records.first().expect("a record");
    let wanted: Vec<String> = (1..=12000).map(|n| n.to_string()).collect();
    let numbers = |lines: Vec<&str>| -> Vec<String> {
        lines
            .into_iter()
            .filter(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()))
            .map(str::to_owned)
            .collect()
    };
    let log = std::fs::read_to_string(entry.join("output.log")).expect("output.log");
    let in_log = numbers(log.lines().collect());
    assert!(in_log == wanted, "output.log has {} of 12000", in_log.len());
    let ui = std::fs::read_to_string(entry.join("ui.jsonl")).expect("ui.jsonl");
    let messages: Vec<serde_json::Value> = ui
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let in_ui = numbers(
        messages
            .iter()
            .filter(|m| m["t"] == "cli")
            .flat_map(|m| m["lines"].as_array().into_iter().flatten())
            .filter_map(|l| l[0].as_str())
            .collect(),
    );
    assert!(in_ui == wanted, "ui.jsonl has {} of 12000", in_ui.len());
}

/// A grandchild of a program a bridged run handed over to that holds the
/// pipe with an unended line: the line is the run's last, in `ui.jsonl`
/// and in `output.log` alike.
#[test]
fn a_held_unended_line_reaches_the_output_files() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "(printf 'held part'; sleep 5) & sleep 0.2; exit 4"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let group = child.id() as i32;
    let output = wait_output(child, 30);
    // SAFETY: the grandchild left in the group this test started.
    unsafe { libc::kill(-group, libc::SIGKILL) };
    let got = got.join().expect("bridge reader");
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert!(
        serde_json::to_string(&got).unwrap().contains("held part"),
        "{got:?}"
    );
    let records = records(dir.path());
    let (entry, _) = records.first().expect("a record");
    for file in ["ui.jsonl", "output.log"] {
        let text = std::fs::read_to_string(entry.join(file)).expect(file);
        assert!(text.contains("held part"), "{file}: {text}");
    }
}

/// A run the TUI typed with a variable hands over to a program that prints
/// the value: its line is redacted of it, as the run's own are, on the
/// bridge, in `ui.jsonl` and in `output.log`.
#[test]
fn a_handed_over_program_is_redacted_of_typed_values() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", 'echo "prog got $1"', "sh", ctx.args.define]).exec()
    return 1

talk = task(implementation = _impl, summary = "x", args = {"define": args.string(default = "")})
"#,
    );
    let typed = serde_json::json!({
        "words": ["aspect", "talk", "--define=X=${PLAIN}_rc"],
        "values": ["pl4inDefVal"],
    });
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.args(["talk", "--define=X=pl4inDefVal_rc"])
        .env("ASPECT_TUI_TYPED", typed.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let output = wait_output(child, 60);
    let got = got.join().expect("bridge reader");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let said = serde_json::to_string(&got).unwrap();
    assert!(said.contains("prog got X=<REDACTED>_rc"), "{said}");
    let (entry, _) = records(dir.path()).into_iter().next().expect("a record");
    for (path, text) in [("bridge".to_owned(), said)]
        .into_iter()
        .chain(entry_texts(&entry))
    {
        assert!(!text.contains("pl4inDefVal"), "in {path}: {text}");
    }
    let log = std::fs::read_to_string(entry.join("output.log")).expect("output.log");
    assert!(log.contains("prog got X=<REDACTED>_rc"), "{log}");
}

/// The run's SIGINT is passed on to the program it handed over to when
/// that program is in a process group of its own, which the SIGINT to the
/// run's group does not reach: the program ends with its own code, rather
/// than being killed once the stop's grace runs out.
#[test]
fn a_handed_over_program_in_its_own_group_gets_the_runs_sigint() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("perl").args(["-e", 'setpgrp(0, 0); $SIG{INT} = sub { open(my $f, ">", "got.txt"); print $f "INT\n"; close($f); exit 7 }; open(my $p, ">", "prog.txt"); print $p "$$\n"; close($p); sleep 1 while 1']).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    wait_lines(&mut child, &dir.path().join("prog.txt"), 1);
    let started = Instant::now();
    // SAFETY: a signal to the group this test started, as the TUI's Ctrl+C.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
    let output = wait_output(child, 60);
    let _ = got.join();
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("got.txt")).unwrap_or_default(),
        "INT\n"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "ended by the grace, not the SIGINT"
    );
}

/// A program a bridged run handed over to, already stopped by the TUI's
/// SIGINT to the run's group, gets no second one when the TUI then goes
/// (stops reading the bridge): it is ended after the watch's three seconds,
/// the run with 130.
#[test]
fn a_handed_over_program_is_not_interrupted_twice() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "trap 'echo INT >> got.txt' INT; echo up > up.txt; while :; do sleep 0.1; done"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    wait_lines(&mut child, &dir.path().join("up.txt"), 1);
    // SAFETY: a signal to the group this test started, as the TUI's Ctrl+C.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
    wait_lines(&mut child, &dir.path().join("got.txt"), 1);
    drop(read);
    let output = wait_output(child, 60);
    assert_eq!(output.status.code(), Some(130), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("got.txt")).unwrap_or_default(),
        "INT\n",
        "{output:?}"
    );
}

/// A program a bridged run handed over to gets the TUI's SIGTERM to the
/// run's group once: the run passes on no second one, and ends with 143.
#[test]
fn a_handed_over_program_is_not_terminated_twice() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "trap 'echo TERM >> got.txt; sleep 1; exit 143' TERM; echo up > up.txt; while :; do sleep 0.1; done"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    wait_lines(&mut child, &dir.path().join("up.txt"), 1);
    // SAFETY: a signal to the group this test started, as the TUI's
    // `terminate()`.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) };
    let output = wait_output(child, 60);
    let _ = got.join().expect("bridge reader");
    assert_eq!(output.status.code(), Some(143), "{output:?}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("got.txt")).unwrap_or_default(),
        "TERM\n",
        "{output:?}"
    );
}

/// A bridged run of a `task(display = "view")` task says `view`
/// first, which its `ui.jsonl` keeps though it was sent before the run's
/// history entry was known, and its record says it had its run view
/// (`display: "view"`). A bridged run of a plain task says neither,
/// `--tui` or not (a bridged child ignores `--tui`): its record says it was
/// shown in the pane (`display: "pane"`). A run the TUI does not show
/// keeps no `display`.
#[test]
fn a_bridged_run_has_its_run_view_for_a_view_task_alone() {
    const TASK: &str = r#"def _impl(ctx):
    print("ran")
    return 0

plain = task(implementation = _impl, summary = "x")
shown = task(implementation = _impl, summary = "x", display = "view")
"#;
    for (args, view) in [
        (&["plain", "--tui"][..], false),
        (&["plain", "--tui=true"], false),
        (&["plain"], false),
        (&["shown"], true),
    ] {
        let dir = with_task(TASK);
        let (output, got) = run_bridged(dir.path(), args);
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        assert_eq!(
            got.iter().any(|m| m["t"] == "view"),
            view,
            "{args:?}: {got:?}"
        );
        let records = records(dir.path());
        let (entry, record) = records.first().expect("a record");
        assert_eq!(
            record["display"].as_str(),
            Some(if view { "view" } else { "pane" }),
            "{args:?}: {record}"
        );
        let ui = std::fs::read_to_string(entry.join("ui.jsonl")).expect("ui.jsonl");
        let first: serde_json::Value =
            serde_json::from_str(ui.lines().next().unwrap_or_default()).expect("a message");
        assert_eq!(
            first["t"],
            if view { "view" } else { "task" },
            "{args:?}: {ui}"
        );
    }
    let dir = with_task(TASK);
    let mut plain = cli(dir.path());
    plain
        .arg("plain")
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = wait_output(plain.spawn().expect("spawn"), 60);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let records = records(dir.path());
    let (_, record) = records.first().expect("a record");
    assert!(record.get("display").is_none(), "{record}");
}

/// A bad `console.tui` in the user's `config.json`, and a key under
/// `"settings"` that is no setting, are warned about by a run that reads
/// it, but not by a bridged child: the TUI that started it did.
#[test]
fn a_bridged_run_says_nothing_of_a_bad_tui_setting() {
    let dir = with_task(
        r#"def _impl(ctx):
    return 0

plain = task(implementation = _impl, summary = "x")
"#,
    );
    std::fs::write(
        dir.path().join("home/.aspect/config.json"),
        r#"{"settings": {"console": {"tui": "always"}, "editr": 1}}"#,
    )
    .expect("config.json");
    const WARNING: &str = r#""tui" is "always", not off or auto"#;
    const UNKNOWN: &str = r#""settings"."editr" is not a setting"#;
    let output = cli(dir.path()).arg("plain").output().expect("aspect plain");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(WARNING), "{stderr}");
    assert_eq!(stderr.matches(UNKNOWN).count(), 1, "{stderr}");

    let (output, got) = run_bridged(dir.path(), &["plain"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let said = format!(
        "{}{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
        serde_json::Value::Array(got)
    );
    assert!(
        !said.contains(r#"not off or auto"#)
            && !said.contains(WARNING)
            && !said.contains("is not a setting"),
        "{said}"
    );
}

/// A stop that came before the run handed itself over (`exec()` once its
/// root was cancelled) is passed on to the program as a SIGINT: it ends
/// by it (its trap's code, or the signal), not by the kill once the
/// stop's grace runs out.
#[test]
fn a_stop_before_the_hand_over_reaches_the_program() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    ctx.std.fs.write("up.txt", "up\n")
    for _ in range(600):
        if ctx.cancellation.root.cancelled:
            break
        sleep(100)
    ctx.std.process.command("sh").args(["-c", "trap 'exit 7' INT; while :; do sleep 0.1; done"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
"#,
    );
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.arg("hands")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let mut child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    wait_lines(&mut child, &dir.path().join("up.txt"), 1);
    // SAFETY: a signal to the group this test started, as the TUI's Ctrl+C.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGINT) };
    let output = wait_output_any(child, 60);
    let got = got.join().expect("bridge reader");
    assert!(
        output.status.code() == Some(7) || output.status.signal() == Some(libc::SIGINT),
        "{output:?}\n{got:?}"
    );
    assert!(got.iter().any(|m| m["t"] == "replaced"), "{got:?}");
}

/// A line the console feed cuts at 64 KiB through a secret leaves no part
/// of it in `ui.jsonl`, wherever the cut lands in it.
#[test]
fn a_secret_the_feeds_cut_splits_is_not_kept_in_part() {
    let dir = with_task(
        r#"def _impl(ctx):
    for k in range(1, 9):
        print("x" * (65536 - k) + ctx.args.token + " after")
    return 0

talk = task(implementation = _impl, summary = "x", args = {"token": args.string(secret = True)})
"#,
    );
    let (output, got) = run_bridged(dir.path(), &["talk", "--token=zq9Kp3mW7"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let cut: Vec<String> = got
        .iter()
        .filter(|m| m["t"] == "cli")
        .flat_map(|m| m["lines"].as_array().cloned().unwrap_or_default())
        .filter_map(|l| l[0].as_str().map(str::to_owned))
        .filter(|l| l.len() > 60000)
        .collect();
    assert_eq!(cut.len(), 8, "the long lines reach the TUI");
    let records = records(dir.path());
    let (entry, _) = records.first().expect("a record");
    let ui = std::fs::read_to_string(entry.join("ui.jsonl")).expect("ui.jsonl");
    assert!(ui.lines().count() > 2, "{}", ui.len());
    assert!(!ui.contains("zq9"), "part of the secret kept");
}

/// Every text file under `entry`, however deep (its builds' `bazel/N/`
/// too), as `(path, text)`.
fn entry_texts(entry: &Path) -> Vec<(String, String)> {
    let mut out = vec![];
    let mut dirs = vec![entry.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for f in std::fs::read_dir(&dir).expect("entry") {
            let path = f.expect("entry file").path();
            if path.is_dir() {
                dirs.push(path);
            } else if let Ok(text) = std::fs::read_to_string(&path) {
                out.push((path.display().to_string(), text));
            }
        }
    }
    out
}

/// The task a typed run's tests run: it prints its secret flag's and
/// another flag's values, says whether the variable that told it how it
/// was typed reached a process it starts, and with `--again=<id>` runs that
/// run again through `ctx.std.history.command`, as the TUI does, with
/// `--new-id` its task ID.
const TALKS: &str = r#"def _impl(ctx):
    if ctx.args.again:
        child = ctx.std.history.command(ctx.args.again, drop = ["--task:id"], task_id = ctx.args.new_id or None).stdout("null").stderr("null").spawn()
        return child.wait().code
    if ctx.args.probe:
        # The bridge's redaction, `ctx.std.io.redact()` and a line `cli_lines`
        # cuts at every width (drained here, before the lines below), then
        # a line past the feed's 64 KiB cap ending in the secret, the cap
        # inside it.
        bridge = ctx.std.bridge
        values = [ctx.args.token, ctx.args.define.removeprefix("X=")]
        said = []
        for v in values:
            said.append("redact " + ("kept" if v in ctx.std.io.redact("tok " + v) else "gone"))
            for width in range(30, 90):
                print("xx" + v + "y" * 40)
                cut = str(bridge.cli_lines(max_chars = width))
                if v[:6] in cut:
                    said.append("cut leaks at %d" % width)
        for line in said:
            print(line)
        print("z" * (65536 - 6) + values[0])
    print("token " + ctx.args.token + " define " + ctx.args.define)
    env = ctx.std.process.command("/usr/bin/env").stdout("piped").spawn().wait_with_output().stdout
    print("inherited" if "ASPECT_TUI_TYPED" in env else "not inherited")
    return 0

talk = task(implementation = _impl, summary = "x", args = {"token": args.string(secret = True, default = ""), "define": args.string(default = ""), "again": args.string(default = ""), "new_id": args.string(default = ""), "probe": args.boolean(default = False), "n": args.int(default = 0)})
"#;

/// A run the TUI typed with variables (`--token=$TOKEN`, a secret flag's,
/// and `--define=X=$PLAIN`, another's) keeps neither value: not in its
/// record, its output files, `ui.jsonl` or any file of its entry, though
/// the task printed both, nor in what it sends the TUI live (its echo, its
/// lines). Its record keeps the words as typed, and a process the task
/// starts does not inherit the variable that said them.
#[test]
fn a_typed_runs_variables_values_are_kept_nowhere() {
    let dir = with_task(TALKS);
    let typed = serde_json::json!({
        "words": ["aspect", "talk", "--token=$TOKEN", "--define=X=${PLAIN}_rc"],
        "values": ["s3cr3tTokVal", "pl4inDefVal"],
    });
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.args(["talk", "--token=s3cr3tTokVal", "--define=X=pl4inDefVal_rc"])
        .env("ASPECT_TUI_TYPED", typed.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let output = wait_output(child, 60);
    let got = got.join().expect("bridge reader");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let said = serde_json::to_string(&got).unwrap();
    assert!(said.contains("not inherited"), "{said}");
    assert!(
        said.contains("token <REDACTED>"),
        "the live line redacted: {said}"
    );
    let echo = got.iter().find(|m| m["t"] == "echo").expect("an echo");
    assert_eq!(
        echo["typed_argv"].as_array().unwrap()[1..],
        typed["words"].as_array().unwrap()[1..],
        "{echo}"
    );
    let (entry, record) = records(dir.path()).into_iter().next().expect("a record");
    assert_eq!(record["typed_argv"][2], "--token=$TOKEN", "{record}");
    assert_eq!(
        record["typed_argv"][3], "--define=X=${PLAIN}_rc",
        "{record}"
    );
    let mut kept = vec![("bridge".to_owned(), said)];
    kept.extend(entry_texts(&entry));
    assert!(
        kept.iter().any(|(p, _)| p.ends_with("ui.jsonl")),
        "{kept:?}"
    );
    assert!(kept.iter().any(|(p, _)| p.contains("output")), "{kept:?}");
    for (path, text) in &kept {
        for value in ["s3cr3tTokVal", "pl4inDefVal"] {
            assert!(!text.contains(value), "{value} in {path}: {text}");
        }
    }
}

/// A run the TUI typed with variables, of a task that keeps no history,
/// sends the TUI nothing of its secret flag's value nor of its variable's,
/// though it printed both: what it sends is redacted with no `ui.jsonl` to
/// open, and so are what `ctx.std.io.redact()` gives, a line `cli_lines(max_chars=)`
/// cuts, whatever the width, and one past the feed's 64 KiB cap, the cap
/// inside a secret: no part of either is left.
#[test]
fn a_run_without_a_history_sends_no_secret() {
    let dir =
        with_task(&TALKS.replace("summary = \"x\",", "summary = \"x\", keep_history = False,"));
    let typed = serde_json::json!({
        "words": ["aspect", "talk", "--token=s3cr3tLitVal", "--define=X=$PLAIN"],
        "values": ["vAriablePlainVal"],
    });
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.args([
        "talk",
        "--token=s3cr3tLitVal",
        "--define=X=vAriablePlainVal",
        "--probe",
    ])
    .env("ASPECT_TUI_TYPED", typed.to_string())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let output = wait_output(child, 60);
    let said = serde_json::to_string(&got.join().expect("bridge reader")).unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(said.contains("token <REDACTED>"), "{said}");
    assert!(records(dir.path()).is_empty(), "it keeps no history");
    // One line for each value (a line's text is said twice: plain and
    // coloured).
    assert_eq!(said.matches("[\"redact gone\"").count(), 2, "{said}");
    assert!(
        !said.contains("redact kept") && !said.contains("cut leaks"),
        "{said}"
    );
    assert!(said.contains("zzzz"), "the long line sent: {said:.200}");
    for value in ["s3cr3t", "vAriab"] {
        assert!(!said.contains(value), "{value} sent: {said}");
    }
}

/// A typed variable's value that reaches Bazel's own command line
/// (`--define=foo=$V`) is kept nowhere in the history's copy of the build's
/// events, which the TUI shows live and reopened: every event holding it
/// is scrubbed of it.
#[test]
fn a_typed_value_on_bazels_command_line_is_scrubbed_from_the_kept_events() {
    let dir = with_task(
        r#"def _impl(ctx):
    build = ctx.bazel.build("//x", flags = ["--define=foo=" + ctx.args.define])
    return 0 if build.wait().success else 1

builds = task(implementation = _impl, summary = "x", args = {"define": args.string(default = "")})

def _readback(ctx):
    shown = [str(event) for event in bazel.build_events.read(ctx.args.path)]
    text = "\n".join(shown)
    print("events %d redacted %s value %s" % (len(shown), "<REDACTED>" in text, "bAzelSideVal" in text))
    follower = bazel.build_events.follow(ctx.args.path)
    polled = follower.poll()
    print("followed %d complete %s error %s" % (len(polled), follower.complete, follower.error))
    return 0

readback = task(implementation = _readback, summary = "x", keep_history = False, args = {"path": args.string(default = "")})
"#,
    );
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    let typed = serde_json::json!({
        "words": ["aspect", "builds", "--define=$V"],
        "values": ["bAzelSideVal"],
    });
    let mut cmd = cli(dir.path());
    cmd.args(["builds", "--define=bAzelSideVal"])
        .env("ASPECT_TUI_TYPED", typed.to_string())
        .env("BAZEL_REAL", basil_bin())
        .env("BASIL_COMMAND_LINE", "1")
        .env("BASIL_ARGV_LOG", dir.path().join("argv.log"))
        .env("BASIL_OUTPUT_BASE", dir.path().join("base"))
        .env("ASPECT_CLI_CACHE", dir.path().join("cache"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (read, write) = std::io::pipe().expect("pipe");
    bridged(&mut cmd, &write, false);
    let child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let output = wait_output(child, 60);
    let _ = got.join();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let log = std::fs::read_to_string(dir.path().join("argv.log")).unwrap_or_default();
    assert!(
        log.contains("--define=foo=bAzelSideVal"),
        "Bazel got the value: {log}"
    );
    let (entry, _) = records(dir.path()).into_iter().next().expect("a record");
    let mut kept = vec![];
    let mut dirs = vec![entry.clone()];
    while let Some(dir) = dirs.pop() {
        for f in std::fs::read_dir(&dir).expect("entry") {
            let path = f.expect("entry file").path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.file_name().is_some_and(|n| n == "build_events.binpb") {
                kept.push((
                    path.clone(),
                    std::fs::read(&path).expect("build_events.binpb"),
                ));
            }
        }
    }
    assert!(!kept.is_empty(), "a kept stream under {}", entry.display());
    for (path, bytes) in &kept {
        let text = String::from_utf8_lossy(bytes);
        assert!(
            text.contains("--define=foo=<REDACTED>"),
            "scrubbed in place: {text}"
        );
        assert!(!text.contains("bAzelSideVal"), "the value kept: {text}");
        // Read back as the TUI reads it, every event whole.
        let read = cli(dir.path())
            .args(["readback", &format!("--path={}", path.display())])
            .output()
            .expect("readback");
        let said = String::from_utf8_lossy(&read.stderr);
        assert!(
            said.contains("events 3 redacted True value False"),
            "{said}"
        );
        assert!(
            said.contains("followed 3 complete True error None"),
            "{said}"
        );
    }
}

/// Secrets an rc file gives Bazel, which reach its command line as
/// `--default_override=0:build=<flag>`, are kept nowhere in the history
/// and never reach the TUI: not in the record's flags, `output.*` (the
/// `--announce-bazel-*` lines), `ui.jsonl`, the copy of the build's events,
/// nor what the run tells the TUI. Each is hidden as the same flag typed
/// would be, the override's prefix kept, the `--test_arg=` after
/// `--test_arg=--password` too, and one too short to scrub by value
/// (`rcSh7`) hidden where the events copy holds a command line; and
/// nothing else is: an env var's
/// value hidden only for being off the allowlist is not scrubbed from the
/// rest of the kept events (the target `//pkgalpha:x` keeps its name).
#[test]
fn rc_secrets_are_kept_nowhere_in_the_history_nor_sent_to_the_tui() {
    const SECRETS: [&str; 8] = [
        "rcDefineTok11",
        "rcMetaSec22",
        "rcCoptPw33",
        "rcCredHelper44",
        "rcGoogCreds55",
        "rcUrlTok66",
        "rcPairPw77",
        "rcSh7",
    ];
    let dir = with_task("");
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::write(
        dir.path().join(".bazelrc"),
        "build --define=API_TOKEN=rcDefineTok11\n\
         build --build_metadata=SECRET=rcMetaSec22\n\
         build --copt=-DPASSWORD=rcCoptPw33\n\
         build --credential_helper=rcCredHelper44\n\
         build --google_credentials=/tmp/rcGoogCreds55.json\n\
         build --bes_results_url=https://results.example.com/inv?token=rcUrlTok66&x=1\n\
         build --define=MODE=opt\n\
         build --define=SHORT_TOKEN=rcSh7\n\
         build --action_env=CC_NAME=pkgalpha\n\
         build --test_arg=--password --test_arg=rcPairPw77\n\
         build --scenario=success\n",
    )
    .expect(".bazelrc");
    std::fs::create_dir_all(dir.path().join("tmp")).expect("tmp");
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.args([
        "build",
        "//pkgalpha:x",
        "--announce-bazel-rc=true",
        "--announce-bazel-command=true",
    ])
    .env("BAZEL_REAL", basil_bin())
    .env("BASIL_COMMAND_LINE", "1")
    .env("BASIL_OUTPUT_BASE", dir.path().join("base"))
    .env("ASPECT_CLI_CACHE", dir.path().join("cache"))
    .env(
        "ASPECT_CREDENTIALS_FILE",
        dir.path().join("credentials.json"),
    )
    .env("TMPDIR", dir.path().join("tmp"))
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let output = wait_output(child, 120);
    let sent = serde_json::to_string(&got.join().expect("bridge reader")).unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");

    let (entry, record) = records(dir.path()).into_iter().next().expect("a record");
    let flags: Vec<&str> = record["bazel"][0]["flags"]
        .as_array()
        .expect("flags")
        .iter()
        .filter_map(|f| f.as_str())
        .collect();
    for want in [
        "--default_override=0:build=--define=API_TOKEN=<REDACTED>",
        "--default_override=0:build=--build_metadata=SECRET=<REDACTED>",
        "--default_override=0:build=--copt=-DPASSWORD=<REDACTED>",
        "--default_override=0:build=--credential_helper=<REDACTED>",
        "--default_override=0:build=--google_credentials=<REDACTED>",
        "--default_override=0:build=--bes_results_url=https://results.example.com/inv?token=<REDACTED>&x=1",
        "--default_override=0:build=--define=MODE=opt",
    ] {
        assert!(flags.contains(&want), "{want} in {flags:?}");
    }

    let mut kept = vec![];
    let mut dirs = vec![entry.clone()];
    while let Some(dir) = dirs.pop() {
        for f in std::fs::read_dir(&dir).expect("entry") {
            let path = f.expect("entry file").path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                kept.push(path);
            }
        }
    }
    let names: Vec<String> = kept
        .iter()
        .filter_map(|p| p.file_name()?.to_str().map(str::to_owned))
        .collect();
    for name in ["task.json", "output.log", "ui.jsonl", "build_events.binpb"] {
        assert!(names.iter().any(|n| n == name), "{name} in {names:?}");
    }
    let events = kept
        .iter()
        .find(|p| p.file_name().is_some_and(|n| n == "build_events.binpb"))
        .map(|p| std::fs::read(p).expect("build_events.binpb"))
        .unwrap_or_default();
    assert!(
        events.windows(12).any(|w| w == b"//pkgalpha:x"),
        "the target kept whole: {}",
        String::from_utf8_lossy(&events)
    );
    let streams = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        sent.contains("--define=API_TOKEN=<REDACTED>"),
        "the rc announced: {sent}"
    );
    for secret in SECRETS {
        for path in &kept {
            let bytes = std::fs::read(path).expect("history file");
            assert!(
                !bytes.windows(secret.len()).any(|w| w == secret.as_bytes()),
                "{secret} kept in {}",
                path.display()
            );
        }
        assert!(!sent.contains(secret), "{secret} sent to the TUI: {sent}");
        assert!(!streams.contains(secret), "{secret} shown: {streams}");
    }
}

/// Secrets that are words of the bridge's protocol (`exit`, `lines`)
/// change no message: the run's `exit` still ends what it sends and
/// `ui.jsonl`, and its CLI lines still come, only their text redacted.
#[test]
fn a_secret_that_is_a_protocol_word_breaks_no_message() {
    let dir = with_task(TALKS);
    let typed = serde_json::json!({
        "words": ["aspect", "talk", "--token=$A", "--define=X=$B"],
        "values": ["exit", "lines"],
    });
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.args(["talk", "--token=exit", "--define=X=lines"])
        .env("ASPECT_TUI_TYPED", typed.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let output = wait_output(child, 60);
    let got = got.join().expect("bridge reader");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let (entry, _) = records(dir.path()).into_iter().next().expect("a record");
    let kept: Vec<serde_json::Value> = std::fs::read_to_string(entry.join("ui.jsonl"))
        .expect("ui.jsonl")
        .lines()
        .map(|l| serde_json::from_str(l).expect("a JSON line"))
        .collect();
    for (what, messages) in [("the bridge", &got), ("ui.jsonl", &kept)] {
        let said = serde_json::to_string(messages).unwrap();
        let last = messages.last().expect("messages");
        assert_eq!(
            (&last["t"], &last["code"]),
            (&serde_json::json!("exit"), &serde_json::json!(0)),
            "{what}: {said}"
        );
        assert!(
            messages
                .iter()
                .all(|m| m["t"].as_str().is_some_and(|t| t != "<REDACTED>")),
            "{what}: {said}"
        );
        assert!(
            said.contains("not inherited"),
            "{what}: the CLI's lines: {said}"
        );
        assert!(
            said.contains("token <REDACTED> define X=<REDACTED>"),
            "{what}: {said}"
        );
    }
}

/// The CLI's help, a bare `aspect help` and a feature's (`aspect feature
/// <name>`), in a bridged child goes through the CLI's own output, the
/// feed the TUI reads, never straight to its stdout, coloured as the TUI's
/// screen shows it.
#[test]
fn help_in_a_bridged_child_goes_through_the_feed() {
    let dir = with_task(TALKS);
    for (args, said) in [
        (&["help"][..], "Usage"),
        (
            &["feature", "artifact-upload"][..],
            "ArtifactUpload feature",
        ),
    ] {
        let (read, write) = std::io::pipe().expect("pipe");
        let mut cmd = cli(dir.path());
        cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
        bridged(&mut cmd, &write, false);
        let child = cmd.spawn().expect("spawn");
        drop(cmd);
        drop(write);
        let got = messages(read);
        let output = wait_output(child, 60);
        let sent = serde_json::to_string(&got.join().expect("bridge reader")).unwrap();
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        assert!(sent.contains(said), "{args:?}: {sent}");
        assert!(sent.contains("\\u001b["), "{args:?}: coloured: {sent}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
    }
}

/// A typed variable's value Clap rejects (`--n=$N`, an int flag given a
/// word) reaches the TUI redacted in Clap's error: the run's secrets are
/// known before its flags are read, and the error goes through the CLI's
/// own output, not straight to its descriptors.
#[test]
fn a_typed_value_in_a_parse_error_is_redacted() {
    let dir = with_task(TALKS);
    let typed = serde_json::json!({
        "words": ["aspect", "talk", "--n=$N"],
        "values": ["vAriableSecretVal"],
    });
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.args(["talk", "--n=vAriableSecretVal"])
        .env("ASPECT_TUI_TYPED", typed.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let output = wait_output(child, 60);
    let said = serde_json::to_string(&got.join().expect("bridge reader")).unwrap();
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(said.contains("invalid value '<REDACTED>'"), "{said}");
    let streams = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    for text in [&said, &streams] {
        assert!(!text.contains("vAriableSecretVal"), "{text}");
    }
}

/// A typed run run again through `ctx.std.history.command`, as the TUI
/// runs a past run again, has its variables expanded anew from the
/// environment and keeps their new values nowhere either: the command it
/// gives tells the run how it was typed and the values, and gives it the
/// task ID asked for (`task_id`). Its record is one to run again in turn,
/// and a third run keeps its value nowhere either.
#[test]
fn a_typed_run_run_again_keeps_its_new_values_nowhere() {
    let dir = with_task(TALKS);
    let typed = serde_json::json!({
        "words": ["aspect", "talk", "--define=X=$PLAIN"],
        "values": ["fIrstPlainVal"],
    });
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.args(["talk", "--define=X=fIrstPlainVal"])
        .env("ASPECT_TUI_TYPED", typed.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, false);
    let child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    assert_eq!(wait_output(child, 60).status.code(), Some(0));
    let _ = got.join();
    let first = records(dir.path())
        .into_iter()
        .next()
        .expect("the first run");
    let id = first.1["task"]["id"].as_str().expect("its ID").to_owned();

    // Run again twice through `ctx.std.history.command`: the first run,
    // then the run again, each time with a new value.
    let again = |of: &str, new_id: &str, value: &str| {
        let mut cmd = cli(dir.path());
        cmd.args([
            "talk",
            &format!("--again={of}"),
            &format!("--new-id={new_id}"),
        ])
        .env("PLAIN", value)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let output = wait_output(cmd.spawn().expect("spawn"), 60);
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let entries = records(dir.path());
        let run = entries
            .iter()
            .find(|(_, r)| r["task"]["id"] == new_id)
            .expect("the run again, by the ID it was given")
            .clone();
        (entries, run)
    };
    let second = "0b0e0c0d-1e1f-4a0b-8c0d-0e0f10111213";
    let (entries, rerun) = again(&id, second, "sEcondPlainVal");
    // The first run, the outer `--again` run and the run again.
    assert_eq!(entries.len(), 3, "{entries:?}");
    let plain: Vec<_> = entries
        .iter()
        .filter(|(_, r)| !r["argv"].to_string().contains("--again"))
        .collect();
    assert_eq!(plain.len(), 2, "{entries:?}");
    assert!(plain.iter().any(|(_, r)| r["task"]["id"] == second));
    // Runnable again itself: its command line kept, its words as typed.
    assert_eq!(rerun.1["argv_redacted"], false, "{}", rerun.1);
    assert!(
        rerun.1["typed_argv"]
            .to_string()
            .contains("--define=X=$PLAIN"),
        "{}",
        rerun.1
    );
    // Its ID where argv has it, in its typed words too.
    let given = format!("--task:id={second}");
    let words = |key: &str| -> Vec<String> {
        rerun.1[key]
            .as_array()
            .unwrap_or_else(|| panic!("{key}: {}", rerun.1))
            .iter()
            .map(|w| w.as_str().unwrap_or_default().to_owned())
            .collect()
    };
    let (argv, typed) = (words("argv"), words("typed_argv"));
    let at = argv.iter().position(|w| *w == given);
    assert!(
        at.is_some() && typed.get(at.unwrap()) == Some(&given),
        "{argv:?} {typed:?}"
    );
    let third = "0c0e0c0d-1e1f-4a0b-8c0d-0e0f10111214";
    let (entries, _) = again(second, third, "tHirdPlainVal");
    assert_eq!(entries.len(), 5, "{entries:?}");
    for (entry, _) in &entries {
        let texts = entry_texts(entry);
        for (path, text) in texts {
            for value in ["fIrstPlainVal", "sEcondPlainVal", "tHirdPlainVal"] {
                assert!(!text.contains(value), "{value} in {path}: {text}");
            }
        }
    }
}

/// A bridged run whose `--tui` takes a value it cannot still tells the TUI
/// why, as a CLI line, and how it ended (`exit`, code 2): stopped where a
/// Ctrl+C reached it first, which no handler has taken yet (SIGINT raised
/// while blocked, as the TUI starts its runs), not stopped otherwise.
#[test]
fn a_bridged_run_with_a_bad_tui_value_says_why_and_ends() {
    let dir = with_task(
        r#"def _impl(ctx):
    return 0

plain = task(implementation = _impl, summary = "x")
"#,
    );
    let (output, got) = run_bridged(dir.path(), &["plain", "--tui=maybe"]);
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(exit_of(&got)["code"], 2, "{got:?}");
    assert!(
        got.iter()
            .filter(|m| m["t"] == "cli")
            .flat_map(|m| m["lines"].as_array().cloned().unwrap_or_default())
            .any(|l| l[0] == "error: --tui takes true or false"),
        "{got:?}"
    );
    assert_eq!(exit_of(&got)["cancelled"], false, "{got:?}");

    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir.path());
    cmd.args(["plain", "--tui=maybe"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    bridged(&mut cmd, &write, true);
    // SAFETY: only raise, async-signal-safe, between fork and exec; SIGINT
    // is blocked by then (`bridged`), so it stays pending across the exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::raise(libc::SIGINT);
            Ok(())
        });
    }
    let child = cmd.spawn().expect("spawn");
    drop(cmd);
    drop(write);
    let got = messages(read);
    let output = wait_output_any(child, 60);
    let got = got.join().expect("bridge reader");
    assert_eq!(exit_of(&got)["cancelled"], true, "{output:?} {got:?}");
}

/// A CLI run on a pseudo-terminal of its own as a shell's foreground job
/// ([`foreground_job`]), what it writes there collected as it comes: one
/// stopped by the terminal (SIGTTOU) fails its test.
struct OnPty {
    child: std::process::Child,
    master: std::fs::File,
    seen: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    /// The CLI's pid, as its stub reports it.
    job: foreground_job::JobPid,
}

impl OnPty {
    /// `aspect <args>` in `dir` ([`with_task`]) on an 80x24 pty.
    fn start(dir: &Path, args: &[&str]) -> OnPty {
        Self::start_with(dir, args, &[])
    }

    /// [`OnPty::start`], `env` on top of the base environment.
    fn start_with(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> OnPty {
        let (master, slave) = foreground_job::open_pty();
        let tty = slave.as_raw_fd();
        let size = libc::winsize {
            ws_row: 24,
            ws_col: 80,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: TIOCSWINSZ from a live winsize, on our pty.
        assert_eq!(unsafe { libc::ioctl(tty, libc::TIOCSWINSZ as _, &size) }, 0);
        let mut cmd = cli(dir);
        cmd.args(args)
            .envs(env.iter().copied())
            .stdin(Stdio::from(slave.try_clone().expect("dup")))
            .stdout(Stdio::from(slave.try_clone().expect("dup")))
            .stderr(Stdio::from(slave.try_clone().expect("dup")));
        let job = foreground_job::run_as_foreground_job_with_pid(&mut cmd, tty);
        let child = cmd.spawn().expect("spawn");
        drop(cmd);
        drop(slave);
        let master = std::fs::File::from(master);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut reader = master.try_clone().expect("dup master");
        let into = seen.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                into.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        OnPty {
            child,
            master,
            seen,
            job,
        }
    }

    /// The CLI's pid, its stub's child, as the stub reported it
    /// ([`foreground_job::JobPid`]).
    fn cli_pid(&mut self) -> i32 {
        match self.job.pid() {
            Some(pid) => pid,
            None => {
                let ended = self.child.try_wait();
                panic!(
                    "no CLI under its shell (the shell: {ended:?}): {:?}",
                    self.text()
                );
            }
        }
    }

    /// What it wrote so far, lossily as text.
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.seen.lock().unwrap()).into_owned()
    }

    /// Wait at most 60s for `what` in what it wrote; else it and its
    /// session are killed and the test fails, soon where the CLI ended
    /// first (or was stopped): its last lines, written just before it
    /// ended, get 2s to be read.
    fn wait_for(&mut self, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !self.text().contains(what) {
            if let Some(status) = self.ended() {
                let read_by = Instant::now() + Duration::from_secs(2);
                while !self.text().contains(what) && Instant::now() < read_by {
                    std::thread::sleep(Duration::from_millis(20));
                }
                if self.text().contains(what) {
                    return;
                }
                panic!("ended ({status}) with no {what:?} in {:?}", self.text());
            }
            if Instant::now() >= deadline {
                self.kill();
                panic!("no {what:?} in {:?}", self.text());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Its exit status once it has ended; the test fails where the
    /// terminal stopped the CLI ([`foreground_job::STOPPED_EXIT`]).
    fn ended(&mut self) -> Option<std::process::ExitStatus> {
        let status = self.child.try_wait().expect("try_wait")?;
        let stopped = foreground_job::STOPPED_EXIT..foreground_job::STOPPED_EXIT + 32;
        if let Some(code) = status.code().filter(|c| stopped.contains(c)) {
            // What the stub said of the stop, read off the terminal first.
            std::thread::sleep(Duration::from_millis(300));
            panic!(
                "stopped by signal {}: {:?}",
                code - foreground_job::STOPPED_EXIT,
                self.text()
            );
        }
        Some(status)
    }

    /// Type `keys` on the terminal.
    fn type_keys(&mut self, keys: &[u8]) {
        std::io::Write::write_all(&mut self.master, keys).expect("type");
    }

    /// [`OnPty::type_keys`], false where the terminal is gone (EIO: its
    /// session ended) rather than failing.
    fn try_type_keys(&mut self, keys: &[u8]) -> bool {
        match std::io::Write::write_all(&mut self.master, keys) {
            Ok(()) => true,
            Err(e) if e.raw_os_error() == Some(libc::EIO) => false,
            Err(e) => panic!("type: {e}"),
        }
    }

    /// SIGKILL to every process of its session.
    fn kill(&mut self) {
        let pid = self.child.id();
        for p in common::descendants(pid) {
            // SAFETY: a signal to a process this test started.
            unsafe { libc::kill(p as i32, libc::SIGKILL) };
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Its exit status, waited for at most 60s; else it is killed and the
    /// test fails, as it does when the terminal stopped the CLI.
    fn wait(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(status) = self.ended() {
                return status;
            }
            if Instant::now() >= deadline {
                self.kill();
                panic!("ran past 60s: {:?}", self.text());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Says whether its process group is the terminal's foreground group:
/// `<name>-FG` or `<name>-BG`.
const FG_PL: &str = r#"use POSIX;
open(my $t, "+<", "/dev/tty") or die "no tty: $!";
print $ARGV[0], (tcgetpgrp(fileno($t)) == getpgrp() ? "-FG" : "-BG"), "\n";
"#;

/// The key modes a take after a terminal lent puts back (kitty keyboard
/// protocol popped, cursor keys and keypad reset), ahead of the screen.
const KEYS_RESET: &str = "\x1b[<u\x1b[?1l\x1b>";

/// A command run with the terminal (`run_with_terminal()`) between two
/// screens is the terminal's foreground group while it runs, so a Ctrl+C
/// reaches it alone and the task goes on; a Ctrl+Z it gets meanwhile is
/// resumed at once; its exit status, its code or the signal that ended it,
/// comes back. Afterwards the CLI's group is the foreground group again,
/// never stopped on the way, and a screen taken again holds the terminal as
/// the first did, the key modes a program may have left reset first: the
/// alternate screen entered, the mouse reported, keys read, and the first
/// screen's value still released.
#[test]
fn a_command_run_with_the_terminal_gets_it_and_gives_it_back() {
    let dir = with_task(
        r#"def _impl(ctx):
    term = ctx.std.term
    first = term.take()
    first.mouse(True)
    first.write("FIRST-FRAME")
    first.release()
    ran = ctx.std.process.command("sh").args(["child.sh"]).run_with_terminal()
    print("ran", ran.code, ran.signal, ran.success)
    killed = ctx.std.process.command("sh").args(["-c", "kill -TERM $$"]).run_with_terminal()
    print("killed", killed.code, killed.signal)
    ctx.std.process.command("perl").args(["fg.pl", "PARENT"]).status()
    print("size", term.size() != None)
    second = term.take(alternate = True)
    second.mouse(True)
    second.write("SECOND-FRAME")
    key = second.key(timeout_ms = 30000)
    second.release()
    print("key", key, first.held, second.held)
    return 0

t = task(implementation = _impl, summary = "x")
"#,
    );
    std::fs::write(dir.path().join("fg.pl"), FG_PL).expect("fg.pl");
    std::fs::write(
        dir.path().join("child.sh"),
        "perl fg.pl CHILD\ntrap 'echo CHILD-INT; exit 3' INT\necho CHILD-READY\nwhile :; do sleep 0.1; done\n",
    )
    .expect("child.sh");
    let mut cli = OnPty::start(dir.path(), &["t"]);
    cli.wait_for("CHILD-READY");
    cli.type_keys(b"\x1a");
    std::thread::sleep(Duration::from_millis(300));
    cli.type_keys(b"\x03");
    cli.wait_for("SECOND-FRAME");
    cli.type_keys(b"q");
    let status = cli.wait();
    let text = cli.text();
    assert_eq!(status.code(), Some(0), "{text:?}");
    for said in [
        "CHILD-FG",
        "CHILD-INT",
        "ran 3 None False",
        "killed None 15",
        "PARENT-FG",
        "size True",
        "key q False False",
    ] {
        assert!(text.contains(said), "no {said:?} in {text:?}");
    }
    let count = |what: &str| text.matches(what).count();
    assert_eq!(count("\x1b[?1049h"), 2, "{text:?}");
    assert_eq!(count("\x1b[?1049l"), 2, "{text:?}");
    let second = text.rfind("\x1b[?1049h").expect("a second take");
    // In order, not adjacent: a line the task printed while the program had
    // the terminal is let out as the terminal comes back, which may land
    // between the reset and the take.
    let first_end = text.find("\x1b[?1049l").expect("the first release");
    let reset = text.find(KEYS_RESET);
    assert!(
        count(KEYS_RESET) == 1 && reset.is_some_and(|at| first_end < at && at < second),
        "the key modes reset once, after the first screen and before the second take; around it: {:?}; all: {text:?}",
        text.get(first_end..(second + 16).min(text.len()))
            .unwrap_or(&text[first_end..])
    );
    let after = &text[second..];
    let mouse = after.find("\x1b[?1000h").expect("the mouse taken again");
    let frame = after.find("SECOND-FRAME").expect("the second frame");
    assert!(mouse < frame, "{after:?}");
}

/// A task drawing frames of rows (`screen.draw()`), each kept in
/// `drawn.json` as `[cols, rows, frame, fresh]`, `fresh` for the first
/// frame on a screen taken anew. `_frame` is the header, a log from line
/// `top` (a wide character on every fourth line), a row with a link (OSC
/// 8) unless `link` is false, and the keys row; its header alone when
/// `short`. `_FIXED` is a frame the same at any size, drawn on both sides
/// of a resize the test makes once it sees `RESIZE-ME`.
const DRAWN_FRAMES_AXL: &str = r#"load("@std//time.axl", "sleep")

_FIXED = ["RESIZE-ME", "\x1b[1mfixed\x1b[0m", "the same", "at any size"]

def _frame(cols, height, top, spin, link = True, short = False):
    rows = ["\x1b[44m\x1b[97m header %dx%d \x1b[0m %s" % (cols, height, ["-", "\\", "|", "/"][spin % 4])]
    for n in range(top, top + height - 3):
        rows.append("\x1b[2mline %d\x1b[0m %s" % (n, "漢字 ✅" if n % 4 == 0 else "plain"))
    rows.append("see \x1b]8;;https://x.test/doc\x1b\\docs\x1b]8;;\x1b\\ here" if link else "no link")
    rows.append("\x1b[7m keys \x1b[0m")
    return rows[:1] if short else rows

def _show(drawn, screen, rows, fresh = False):
    cols, height = screen.size()
    screen.draw(rows)
    drawn.append([cols, height, rows, fresh])

def _draw(drawn, screen, top, spin, fresh = False, **kw):
    cols, height = screen.size()
    _show(drawn, screen, _frame(cols, height, top, spin, **kw), fresh)

def _impl(ctx):
    drawn = []
    screen = ctx.std.term.take(alternate = True, interrupts = False)
    for top in range(4):
        _draw(drawn, screen, top, top, fresh = top == 0)
    _draw(drawn, screen, 3, 4)
    _draw(drawn, screen, 3, 4, link = False)
    _draw(drawn, screen, 3, 4, short = True)
    _draw(drawn, screen, 3, 5)
    screen.mouse(True)
    _draw(drawn, screen, 3, 5)
    screen.mouse(False)
    _draw(drawn, screen, 3, 6)
    size = screen.size()
    _show(drawn, screen, _FIXED)
    for _ in range(3000):
        if screen.size() != size:
            break
        sleep(10)
    _show(drawn, screen, _FIXED)
    _draw(drawn, screen, 4, 7)
    _draw(drawn, screen, 5, 7)
    screen.release()
    ctx.std.process.command("sh").args(["-c", "echo LENT-RAN"]).run_with_terminal()
    screen = ctx.std.term.take(alternate = True, interrupts = False)
    _draw(drawn, screen, 5, 8, fresh = True)
    _draw(drawn, screen, 6, 8)
    ctx.std.fs.write("drawn.json", json.encode(drawn))
    screen.release()
    return 0

t = task(implementation = _impl, summary = "x")
"#;

/// Each line of what `parser` shows: its text and every cell's colours.
fn shown_lines(parser: &vt100::Parser) -> Vec<Vec<u8>> {
    let (_, cols) = parser.screen().size();
    parser.screen().rows_formatted(0, cols).collect()
}

/// Frames drawn as rows (`screen.draw()`), each written as only the rows
/// that changed, leave a terminal (`vt100`) showing after each exactly
/// what it shows when that frame is written whole, as `write()` would
/// send it: through a log scrolling, the spinner alone changing, a link
/// row changing, a frame of fewer rows and one of more again, the mouse
/// taken and given back, a resize, and the screen released for a program
/// lent the terminal and taken again. Every row is written on the first
/// frame, the first after a take, and the first after a resize though its
/// rows are the ones drawn before it; only the row that changed when one
/// did, so a link on a row left alone is not sent again; and nothing at
/// all for a frame unchanged on a screen the same size, the mouse taken
/// in between or not.
#[test]
fn drawn_rows_show_what_the_whole_frame_shows() {
    let dir = with_task(DRAWN_FRAMES_AXL);
    let mut cli = OnPty::start(dir.path(), &["t"]);
    let deadline = Instant::now() + Duration::from_secs(60);
    let resized_at = loop {
        let seen = cli.seen.lock().unwrap().clone();
        let end = find(&seen, b"RESIZE-ME").and_then(|at| {
            find(&seen[at..], b"\x1b[?2026l").map(|end| at + end + b"\x1b[?2026l".len())
        });
        if let Some(end) = end {
            break end;
        }
        if Instant::now() >= deadline {
            cli.kill();
            panic!("no RESIZE-ME frame: {:?}", cli.text());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let size = libc::winsize {
        ws_row: 30,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCSWINSZ from a live winsize, on this test's pty.
    assert_eq!(
        unsafe { libc::ioctl(cli.master.as_raw_fd(), libc::TIOCSWINSZ as _, &size) },
        0
    );
    let status = cli.wait();
    let text = cli.text();
    assert_eq!(status.code(), Some(0), "{text:?}");
    assert!(text.contains("LENT-RAN"), "{text:?}");
    let drawn: Vec<(u16, u16, Vec<String>, bool)> = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("drawn.json")).expect("drawn.json"),
    )
    .expect("drawn frames");
    let seen = cli.seen.lock().unwrap().clone();

    // The frames that write anything: all but one the same as the frame
    // before it, at the same size, on the same screen.
    let unchanged = |i: usize| {
        let (cols, height, rows, fresh) = &drawn[i];
        i > 0 && !fresh && {
            let (c, h, r, _) = &drawn[i - 1];
            (c, h, r) == (cols, height, rows)
        }
    };
    let writing: Vec<usize> = (0..drawn.len()).filter(|&i| !unchanged(i)).collect();

    // Each synchronized update is a frame; the release's own `?2026l`
    // closes none.
    let mut terminal = vt100::Parser::new(24, 80, 0);
    let mut frames: Vec<(usize, &[u8])> = vec![];
    let (mut at, mut begun, mut resized) = (0, None, false);
    while let Some(next) = find(&seen[at..], b"\x1b[?2026").map(|p| at + p) {
        let end = next + b"\x1b[?2026h".len();
        terminal.process(&seen[at..end]);
        match (seen[end - 1], begun) {
            (b'h', None) => begun = Some(end),
            (b'l', Some(from)) => {
                let i = *writing
                    .get(frames.len())
                    .unwrap_or_else(|| panic!("update {} for no frame", frames.len()));
                frames.push((i, &seen[from..next]));
                let (cols, height, rows, _) = &drawn[i];
                let mut whole = vt100::Parser::new(*height, *cols, 0);
                let mut bytes = b"\x1b[H".to_vec();
                let joined: Vec<String> = rows.iter().map(|r| format!("\x1b[K{r}")).collect();
                bytes.extend_from_slice(joined.join("\r\n").as_bytes());
                if rows.len() < *height as usize {
                    bytes.extend_from_slice(b"\r\n\x1b[J");
                }
                whole.process(&bytes);
                assert_eq!(
                    shown_lines(&terminal),
                    shown_lines(&whole),
                    "frame {i} shows otherwise: {rows:?}"
                );
                begun = None;
            }
            _ => {}
        }
        // The resize came once the frame asking for it was whole.
        if end == resized_at {
            terminal.set_size(30, 100);
            resized = true;
        }
        at = end;
    }
    assert!(resized, "no frame ended where the resize came");
    assert_eq!(
        frames.iter().map(|(i, _)| *i).collect::<Vec<_>>(),
        writing,
        "the frames that wrote: {text:?}"
    );
    assert_eq!(writing.len(), drawn.len() - 1, "one frame unchanged");
    assert!(unchanged(8), "the frame after mouse(True) is unchanged");
    let written = |i: usize| {
        let (_, bytes) = frames.iter().find(|(f, _)| *f == i).expect("written");
        bytes.windows(3).filter(|w| w == b"\x1b[K").count()
    };
    let all = |i: usize| drawn[i].2.len();
    for (i, why) in [
        (0, "the first"),
        (11, "after a resize, unchanged"),
        (14, "after a take"),
    ] {
        assert_eq!(written(i), all(i), "every row of frame {i}, {why}");
    }
    assert_eq!(written(4), 1, "the spinner's row alone");
    let link = b"\x1b]8;;https://x.test/doc";
    let (_, spun) = frames.iter().find(|(f, _)| *f == 4).expect("frame 4");
    assert!(
        find(spun, link).is_none(),
        "a link not changed is sent again"
    );
    assert_eq!(written(5), 1, "the link's row alone");
    assert_eq!(written(6), 0, "a frame of the header alone, unchanged");
    assert_eq!(written(9), 1, "the spinner alone, after the mouse");
    assert_eq!(written(13), 27, "a log scrolled: each of its lines");
    assert_eq!(written(15), 27, "a log scrolled after a take");
}

/// Where `what` first is in `bytes`.
fn find(bytes: &[u8], what: &[u8]) -> Option<usize> {
    bytes.windows(what.len()).position(|w| w == what)
}

/// The process group of the terminal whose master end is `master`.
fn foreground_of(master: &std::fs::File) -> i32 {
    // SAFETY: tcgetpgrp on a descriptor this test owns.
    unsafe { libc::tcgetpgrp(master.as_raw_fd()) }
}

/// A Ctrl+C typed just after a program given the terminal ended, once the
/// CLI's group is the foreground group again, reaches a screen taken back
/// with `take(interrupts = False)` as a key, never as a signal: 5, 30 and
/// 100 ms after, all inside the take's wait for the terminal's answers.
/// As in the TUI, a screen that reads Ctrl+C as a key was released before
/// the first program, so the terminal comes back with its interrupts off.
#[test]
fn a_ctrl_c_as_a_program_ends_is_a_key_to_the_screen_taken_back() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.term.take(alternate = True, interrupts = False).release()
    for delay in ["5", "30", "100"]:
        ctx.std.process.command("sh").args(["-c", "echo PROGRAM-END-" + delay]).run_with_terminal()
        screen = ctx.std.term.take(alternate = True, interrupts = False)
        key = screen.key(timeout_ms = 30000)
        screen.release()
        print("KEY-" + delay, key)
    return 0

t = task(implementation = _impl, summary = "x")
"#,
    );
    let mut cli = OnPty::start(dir.path(), &["t"]);
    for (delay, ms) in [("5", 5), ("30", 30), ("100", 100)] {
        cli.wait_for(&format!("PROGRAM-END-{delay}"));
        let aspect = cli.cli_pid();
        let deadline = Instant::now() + Duration::from_secs(30);
        while foreground_of(&cli.master) != aspect {
            if Instant::now() >= deadline {
                cli.kill();
                panic!("the terminal never came back: {:?}", cli.text());
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(ms));
        cli.type_keys(b"\x03");
        cli.wait_for(&format!("KEY-{delay} ctrl-c"));
    }
    let status = cli.wait();
    assert_eq!(status.code(), Some(0), "{:?}", cli.text());
}

/// A CLI stopped twice (a forced exit) while a program has the terminal
/// lent still writes its exit lines to the terminal, rather than into the
/// output it holds while lent.
#[test]
fn a_forced_exit_while_the_terminal_is_lent_says_so() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "trap '' INT TERM; echo LENT; while :; do sleep 0.05; done"]).run_with_terminal()
    return 0

t = task(implementation = _impl, summary = "x")
"#,
    );
    let mut cli = OnPty::start(dir.path(), &["t"]);
    cli.wait_for("LENT");
    let aspect = cli.cli_pid();
    for _ in 0..2 {
        // SAFETY: a signal to the CLI alone, not the program it lent the
        // terminal to.
        unsafe { libc::kill(aspect, libc::SIGINT) };
        std::thread::sleep(Duration::from_millis(300));
    }
    cli.wait_for("exiting with code 130");
    cli.kill();
}

/// A Ctrl+C typed right after a screen that reads Ctrl+C as a key is
/// released, while this process still has the terminal (the task lends it
/// only once the test has typed it, `go`, as the TUI may wait), is no
/// signal to the CLI:
/// the terminal keeps its interrupts off until the program it lends it to
/// is its foreground group, which then gets a Ctrl+C typed to it.
#[test]
fn a_ctrl_c_right_after_a_release_does_not_stop_the_cli() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    screen = ctx.std.term.take(alternate = True, interrupts = False)
    screen.write("FRAME")
    screen.release()
    go = ctx.std.env.current_dir() + "/go"
    for _ in range(6000):
        if ctx.std.fs.exists(go):
            break
        sleep(10)
    ran = ctx.std.process.command("sh").args(["-c", "trap 'echo GOT-INT; exit 5' INT; echo READY; while :; do sleep 0.05; done"]).run_with_terminal()
    print("ran", ran.code)
    return 0

t = task(implementation = _impl, summary = "x")
"#,
    );
    let mut cli = OnPty::start(dir.path(), &["t"]);
    cli.wait_for("\x1b[?1049l");
    cli.type_keys(b"\x03");
    std::fs::write(dir.path().join("go"), "").expect("go");
    cli.wait_for("READY");
    // Ctrl+C for the program until it says it got one (or the run ended):
    // its trap may not be set the moment it says it is ready.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !cli.text().contains("GOT-INT") && !cli.text().contains("ran ") {
        assert!(Instant::now() < deadline, "{:?}", cli.text());
        if !cli.try_type_keys(b"\x03") {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let status = cli.wait();
    assert_eq!(status.code(), Some(0), "{:?}", cli.text());
    assert!(cli.text().contains("ran 5"), "{:?}", cli.text());
}

/// A child the task started writing to stderr without pause, through
/// this process, across a terminal lent to a program and given back, five
/// times over, on a terminal that stops background writers (`stty
/// tostop`): the CLI is never stopped, whatever thread writes as the
/// terminal comes back.
#[test]
fn a_child_writing_across_a_lent_terminal_never_stops_the_cli() {
    let dir = with_task(
        r#"def _impl(ctx):
    noise = ctx.std.process.command("sh").args(["-c", "while :; do echo noise >&2; sleep 0.002; done"]).spawn()
    for i in range(5):
        ctx.std.process.command("sh").args(["-c", "sleep 0.2; echo LENT-END-%d" % i]).run_with_terminal()
    noise.kill()
    print("ALL-DONE")
    return 0

t = task(implementation = _impl, summary = "x")
"#,
    );
    let mut cli = OnPty::start(dir.path(), &["t"]);
    cli.wait_for("ALL-DONE");
    let status = cli.wait();
    assert_eq!(status.code(), Some(0), "{:?}", cli.text());
}

/// What reached stdout and stderr while a program had the terminal (a
/// child's output passed on, here) is written to the terminal once it is
/// given back, after the program's own, for a task that keeps history and
/// one that keeps none alike. The child writes once the program has the
/// terminal (`lent`), and the program ends once it has (`written`).
#[test]
fn what_was_written_while_the_terminal_was_lent_reaches_it_after() {
    let dir = with_task(
        r#"def _impl(ctx):
    writer = ctx.std.process.command("sh").args(["-c", "while [ ! -e lent ]; do sleep 0.02; done; echo DURING-LEND >&2; touch written"]).spawn()
    ctx.std.process.command("sh").args(["-c", "touch lent; while [ ! -e written ]; do sleep 0.02; done; echo LENT-END"]).run_with_terminal()
    writer.wait()
    print("ALL-DONE")
    return 0

kept = task(implementation = _impl, summary = "x")
unkept = task(implementation = _impl, summary = "x", keep_history = False)
"#,
    );
    for task in ["kept", "unkept"] {
        for file in ["lent", "written"] {
            let _ = std::fs::remove_file(dir.path().join(file));
        }
        let mut cli = OnPty::start(dir.path(), &[task]);
        cli.wait_for("ALL-DONE");
        let status = cli.wait();
        assert_eq!(status.code(), Some(0), "{task}: {:?}", cli.text());
        let text = cli.text();
        let ended = text.find("LENT-END").expect("the program's line");
        let during = text
            .rfind("DURING-LEND")
            .unwrap_or_else(|| panic!("{task}: {text:?}"));
        assert!(during > ended, "{task}: after the program's: {text:?}");
    }
}

/// A Ctrl+C typed as a program lent the terminal ends, before the CLI is
/// the terminal's foreground group again or just after, while no screen
/// is held yet, is a key to the screen taken next when the screen
/// released before it read Ctrl+C as a key: neither lost to the program's
/// emptied group nor a signal to the CLI.
#[test]
fn a_ctrl_c_before_the_terminal_comes_back_is_a_key() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    ctx.std.term.take(alternate = True, interrupts = False).release()
    for at in ["before", "after"]:
        ctx.std.process.command("sh").args(["-c", "echo PROGRAM-END-" + at]).run_with_terminal()
        if at == "after":
            sleep(1000)
        screen = ctx.std.term.take(alternate = True, interrupts = False)
        key = screen.key(timeout_ms = 30000)
        screen.release()
        print("KEY-" + at, key)
    return 0

t = task(implementation = _impl, summary = "x")
"#,
    );
    let mut cli = OnPty::start(dir.path(), &["t"]);
    // Before: typed as soon as the program has gone, the terminal most
    // likely still its group's.
    cli.wait_for("PROGRAM-END-before");
    let cli_group = cli.cli_pid();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !common::descendants(cli_group as u32).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_micros(200));
    }
    cli.type_keys(b"\x03");
    cli.wait_for("KEY-before ctrl-c");
    // After: typed once the CLI has the terminal back, before it takes a
    // screen.
    cli.wait_for("PROGRAM-END-after");
    let deadline = Instant::now() + Duration::from_secs(30);
    while foreground_of(&cli.master) != cli_group {
        assert!(Instant::now() < deadline, "the terminal never came back");
        std::thread::sleep(Duration::from_millis(1));
    }
    cli.type_keys(b"\x03");
    cli.wait_for("KEY-after ctrl-c");
    let status = cli.wait();
    assert_eq!(status.code(), Some(0), "{:?}", cli.text());
}

/// The TUI, started from a shell as its foreground job, gives the terminal
/// to a task that needs it (`display = "terminal"`) typed at its prompt and
/// takes it back without being stopped (SIGTTOU), and Ctrl+D then leaves
/// it with 0.
#[test]
fn the_tui_gives_the_terminal_to_a_task_and_takes_it_back_as_a_job() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("TERM-TASK ran with stdin a tty: %s" % ctx.std.io.stdin.is_tty)
    return 4

term = task(implementation = _impl, summary = "x", display = "terminal")
"#,
    );
    let mut cli = OnPty::start_with(
        dir.path(),
        &[],
        &[("TERM", "xterm-256color"), ("LANG", "C.UTF-8")],
    );
    cli.wait_for("╰");
    cli.type_keys(b"term\r");
    cli.wait_for("TERM-TASK ran with stdin a tty: True");
    let deadline = Instant::now() + Duration::from_secs(60);
    let (mut last, mut since) = (cli.text(), Instant::now());
    loop {
        let now = cli.text();
        let back = now.matches("\x1b[?1049h").count() >= 2;
        if now != last {
            (last, since) = (now, Instant::now());
        } else if back && since.elapsed() >= Duration::from_millis(500) {
            break;
        }
        if Instant::now() >= deadline {
            cli.kill();
            panic!("the screen was never taken back: {last:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    cli.type_keys(b"\x04");
    let status = cli.wait();
    assert_eq!(status.code(), Some(0), "{:?}", cli.text());
}

/// A run's record keeps how much of its `output.ansi` was counted as it
/// ended (`output_count`), its closing line written after; read with a head,
/// its output then reads from the file's ends and gives what the whole read
/// of a record without the count gives, `dropped` exact.
#[test]
fn a_runs_output_read_from_its_kept_count_reads_as_the_whole() {
    let dir = with_task(
        r#"def _many(ctx):
    for i in range(300):
        print("line %d of many" % i)
    return 0

many = task(implementation = _many, summary = "x")

def _reader(ctx):
    h = ctx.std.history
    r = h.list(kind = "many")[0]
    kept = r.get("output_count")
    fast = h.read_output(r, head = 40, limit = 3)
    slow = h.read_output({"dir": r["dir"]}, head = 40, limit = 3)
    size = len(ctx.std.fs.read_to_string(r["dir"] + "/output.ansi"))
    print("KEPT", kept != None and kept["bytes"] < size)
    print("SAME", fast == slow, fast["dropped"] > 250, len(fast["head"]), len(fast["lines"]))
    return 0

reader = task(implementation = _reader, summary = "x")
"#,
    );
    for task in ["many", "reader"] {
        let mut cmd = cli(dir.path());
        cmd.arg(task)
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = wait_output(cmd.spawn().expect("spawn"), 60);
        assert_eq!(output.status.code(), Some(0), "{task}: {output:?}");
        if task == "reader" {
            let err = String::from_utf8_lossy(&output.stderr);
            assert!(err.contains("KEPT True"), "{err}");
            assert!(err.contains("SAME True True 40 3"), "{err}");
        }
    }
}
