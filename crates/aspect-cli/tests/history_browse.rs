//! `aspect history browse` off a terminal: refused with the error that names
//! `aspect history list --output=json`, no verdict line after it, no run of
//! its own kept in the history, and no `--mouse` flag. On a terminal, a
//! signal ends it with the shell's code for that signal. `aspect history list`
//! and `show` print only what they show, and say when a newer aspect wrote a
//! run they cannot read, or its record does not read; `list --workspace`
//! takes a root however it is spelled. A run it starts again as its bridged
//! child keeps its output in order, stops once the browser is gone or no
//! longer reads it (or was before it started), is never asked twice, and
//! passes none of that on to what it starts. A child run in the terminal's
//! foreground, as `R` runs one, is continued when Ctrl+Z stops it, or a
//! program it runs, but not when stopped on purpose (SIGSTOP); killed, it
//! gives the terminal back in the modes it had. With no screen held, a key
//! is read unechoed, Ctrl+C one of them.

mod common;

use common::{aspect_cli, base_env};
use std::process::{Command, Output, Stdio};

/// Run `aspect history <args>` in a scratch workspace with piped stdio and
/// a history folder of its own, returned for a look at what it kept.
fn run(args: &[&str]) -> (Output, tempfile::TempDir) {
    run_with(args, |_| {})
}

/// [`run`], `seed` first given the history folder to put entries in.
fn run_with(args: &[&str], seed: impl FnOnce(&std::path::Path)) -> (Output, tempfile::TempDir) {
    run_in(true, args, seed)
}

/// [`run_with`], in a workspace (a `MODULE.aspect`) or, without
/// `workspace`, in a folder that is in none.
fn run_in(
    workspace: bool,
    args: &[&str],
    seed: impl FnOnce(&std::path::Path),
) -> (Output, tempfile::TempDir) {
    let dir = scratch(workspace, seed);
    (history_in(dir.path(), args), dir)
}

/// A scratch folder, a workspace (a `MODULE.aspect`) or not, with a history
/// folder of its own, `seed` given it to put entries in.
fn scratch(workspace: bool, seed: impl FnOnce(&std::path::Path)) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    if workspace {
        std::fs::write(dir.path().join("MODULE.aspect"), "").expect("MODULE.aspect");
    }
    std::fs::create_dir(dir.path().join("history")).expect("history");
    seed(&dir.path().join("history"));
    dir
}

/// `aspect history <args>` run in `dir` ([`scratch`]), with piped stdio.
fn history_in(dir: &std::path::Path, args: &[&str]) -> Output {
    Command::new(aspect_cli())
        .arg("history")
        .args(args)
        .current_dir(dir)
        .env_clear()
        .envs(base_env())
        .env("ASPECT_HISTORY_DIR", dir.join("history"))
        .env("HOME", dir.join("home"))
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("running `aspect history {}`: {e}", args.join(" ")))
}

#[test]
fn browse_off_a_terminal_is_refused_quietly_and_keeps_no_run() {
    let (output, dir) = run(&["browse"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "aspect history browse needs a terminal on stdin and stdout; for a script: aspect history list --output=json"
        ),
        "{stderr}"
    );
    assert!(
        !stderr.contains("history browse task"),
        "no verdict line after browse:\n{stderr}"
    );
    let kept: Vec<_> = std::fs::read_dir(dir.path().join("history"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().join("task.json").exists())
        .collect();
    assert!(
        kept.is_empty(),
        "aspect history keeps no run of its own: {kept:?}"
    );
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
    let (output, dir) = run_with(
        &["show", "00000000-0000-0000-0000-000000000005"],
        seed_newer,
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
    let (output, _dir) = run_with(&["list", "--builds", "--workspace=."], seed_newer);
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
    let mut spelled = vec![
        ".".to_owned(),
        format!("{}/", dir.path().display()),
        format!("../{name}/"),
    ];
    #[cfg(unix)]
    {
        let link = links.path().join("ws");
        std::os::unix::fs::symlink(dir.path(), &link).expect("link");
        spelled.push(link.display().to_string());
    }
    for workspace in spelled {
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
    let (output, _dir) = run_in(false, &["list", "--workspace=."], seed_run);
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
    let (output, dir) = run_with(&["show", "00000000-0000-0000-0000-000000000007"], |h| {
        std::fs::create_dir(h.join(entry)).expect("entry");
        std::fs::write(h.join(entry).join("task.json"), "not json").expect("task.json");
    });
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
        let (output, _dir) = run_with(&["show", "00000000-0000-0000-0000-000000000008"], |h| {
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
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stdout.contains(want), "{not_kept}: {stdout}{stderr}");
    }
}

#[test]
fn show_takes_a_cut_index_as_saying_nothing() {
    let entry = "20261105T000000000Z-00000000-0000-0000-0000-000000000009";
    let (output, _dir) = run_with(&["show", "00000000-0000-0000-0000-000000000009"], |h| {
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
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("test log not kept in the history\n"),
        "{stdout}"
    );
}

#[test]
fn browse_has_no_mouse_flag() {
    let (output, _dir) = run(&["browse", "--mouse=false"]);
    assert_ne!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--mouse"), "{stderr}");
}

/// `aspect history browse` on a pseudo-terminal of its own, its session's
/// controlling terminal, in a scratch workspace with an empty history; the
/// child, a channel of what it writes, and the folder.
#[cfg(unix)]
fn on_a_pty() -> (
    std::process::Child,
    std::sync::mpsc::Receiver<Vec<u8>>,
    tempfile::TempDir,
) {
    let dir = scratch(true, |_| {});
    let (child, got, _keys) = pty_in(dir.path(), &["history", "browse"]);
    (child, got, dir)
}

/// `aspect <args>` in `dir` ([`scratch`]) on a pseudo-terminal of its own,
/// 100x30, its session's controlling terminal: the child, a channel of
/// what it writes, and the terminal's side to type into.
#[cfg(unix)]
fn pty_in(
    dir: &std::path::Path,
    args: &[&str],
) -> (
    std::process::Child,
    std::sync::mpsc::Receiver<Vec<u8>>,
    std::fs::File,
) {
    pty_in_env(dir, args, &[])
}

/// [`pty_in`], with `env` set on top of the base environment.
#[cfg(unix)]
fn pty_in_env(
    dir: &std::path::Path,
    args: &[&str],
    env: &[(&str, &std::ffi::OsStr)],
) -> (
    std::process::Child,
    std::sync::mpsc::Receiver<Vec<u8>>,
    std::fs::File,
) {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;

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
    let size = libc::winsize {
        ws_row: 30,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCSWINSZ from a live winsize, on our pty.
    assert_eq!(unsafe { libc::ioctl(tty, libc::TIOCSWINSZ as _, &size) }, 0);
    let mut cmd = Command::new(aspect_cli());
    cmd.args(args)
        .current_dir(dir)
        .env_clear()
        .envs(base_env())
        .env("ASPECT_HISTORY_DIR", dir.join("history"))
        .env("HOME", dir.join("home"))
        .env("TERM", "xterm-256color")
        .envs(env.iter().copied())
        .stdin(Stdio::from(slave.try_clone().expect("dup")))
        .stdout(Stdio::from(slave.try_clone().expect("dup")))
        .stderr(Stdio::from(slave.try_clone().expect("dup")));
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
    let (send, got) = std::sync::mpsc::channel();
    let mut screen = std::fs::File::from(master);
    let keys = screen.try_clone().expect("dup");
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = screen.read(&mut buf) {
            let _ = send.send(buf[..n].to_vec());
        }
    });
    (child, got, keys)
}

/// Read `got` into `seen` until it holds `text`; past `secs`, `child` and
/// all it started are killed and the test fails with what came.
#[cfg(unix)]
fn see(
    child: &mut std::process::Child,
    got: &std::sync::mpsc::Receiver<Vec<u8>>,
    seen: &mut Vec<u8>,
    text: &str,
    secs: u64,
) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while !String::from_utf8_lossy(seen).contains(text) {
        if std::time::Instant::now() >= deadline {
            for pid in common::descendants(child.id()) {
                // SAFETY: a signal to a process this test started.
                unsafe { libc::kill(pid as i32, libc::SIGKILL) };
            }
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "no {text:?} within {secs}s:\n{}",
                String::from_utf8_lossy(seen)
            );
        }
        if let Ok(chunk) = got.recv_timeout(std::time::Duration::from_millis(100)) {
            seen.extend(chunk);
        }
    }
}

/// Type `bytes` on the terminal.
#[cfg(unix)]
fn type_keys(keys: &mut std::fs::File, bytes: &[u8]) {
    use std::io::Write;
    keys.write_all(bytes).expect("type");
    keys.flush().expect("flush");
}

/// A scratch workspace whose `.aspect/t.axl` is `axl`, a task file.
fn with_task(axl: &str) -> tempfile::TempDir {
    let dir = scratch(true, |_| {});
    std::fs::create_dir_all(dir.path().join(".aspect")).expect(".aspect");
    std::fs::write(dir.path().join(".aspect/t.axl"), axl).expect("t.axl");
    dir
}

/// Wait at most `secs` for `child` to exit, killing it past them.
#[cfg(unix)]
fn exit_within(child: &mut std::process::Child, secs: u64) -> std::process::ExitStatus {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("aspect history browse ran past {secs}s");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Signalled, the screen leaves with 128 plus the signal's number by the
/// shell's convention: 130 for SIGINT, 143 for SIGTERM and for a hangup.
#[cfg(unix)]
#[test]
fn a_signal_ends_browse_with_its_exit_code() {
    for (signal, want) in [
        (libc::SIGINT, 130),
        (libc::SIGTERM, 143),
        (libc::SIGHUP, 143),
    ] {
        let (mut child, got, _dir) = on_a_pty();
        let mut seen = Vec::new();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !String::from_utf8_lossy(&seen).contains("aspect history") {
            assert!(
                std::time::Instant::now() < deadline,
                "no History screen:\n{}",
                String::from_utf8_lossy(&seen)
            );
            if let Ok(chunk) = got.recv_timeout(std::time::Duration::from_millis(200)) {
                seen.extend(chunk);
            }
        }
        // SAFETY: a signal to the child this test started.
        unsafe { libc::kill(child.id() as i32, signal) };
        let status = exit_within(&mut child, 30);
        assert_eq!(status.code(), Some(want), "signal {signal}");
    }
}

/// A run's kept console that is there but cannot be opened (mode 000) is an
/// error saying why, not a console never kept; one that is not there is
/// none.
#[cfg(unix)]
#[test]
fn read_output_says_why_a_kept_console_does_not_open() {
    use std::os::unix::fs::PermissionsExt;
    let task = r#"def _impl(ctx):
    record = ctx.std.history.get("00000000-0000-0000-0000-000000000006")
    print("read %r" % (ctx.std.history.read_output(record) != None))
    return 0

reader = task(implementation = _impl, summary = "x")
"#;
    let dir = scratch(true, seed_run);
    std::fs::create_dir_all(dir.path().join(".aspect")).expect(".aspect");
    std::fs::write(dir.path().join(".aspect/reader.axl"), task).expect("reader.axl");
    let entry = dir
        .path()
        .join("history/20261102T000000000Z-00000000-0000-0000-0000-000000000006");
    let run = |dir: &std::path::Path| {
        let out = Command::new(aspect_cli())
            .arg("reader")
            .current_dir(dir)
            .env_clear()
            .envs(base_env())
            .env("ASPECT_HISTORY_DIR", dir.join("history"))
            .env("HOME", dir.join("home"))
            .stdin(Stdio::null())
            .output()
            .expect("aspect reader");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let missing = run(dir.path());
    assert!(missing.contains("read False"), "{missing}");

    let console = entry.join("output.ansi");
    std::fs::write(&console, "a line\n").expect("output.ansi");
    std::fs::set_permissions(&console, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    if std::fs::File::open(&console).is_ok() {
        // Run as root, which opens it anyway: nothing to tell apart here.
        return;
    }
    let denied = run(dir.path());
    assert!(
        denied.contains("output.ansi: Permission denied")
            && !denied.contains("read True")
            && !denied.contains("read False"),
        "{denied}"
    );
}

/// A task run again by the History screen (`ASPECT_GROUP_SIGNALLER` naming
/// its parent, the browser) writes its stderr to its stdout, in order, and
/// stops on its own once the browser is gone, rather than run on unwatched.
#[cfg(unix)]
#[test]
fn a_bridged_child_keeps_its_order_and_stops_without_its_browser() {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::create_dir_all(dir.path().join(".aspect")).expect(".aspect");
    std::fs::create_dir(dir.path().join("history")).expect("history");
    std::fs::write(
        dir.path().join(".aspect/sleeper.axl"),
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    for i in range(3):
        print("err %d" % i)
        ctx.std.io.stdout.write("out %d\n" % i)
    for _ in range(600):
        if ctx.cancellation.root.cancelled:
            return 130
        sleep(100)
    return 0

sleeper = task(implementation = _impl, summary = "x")
"#,
    )
    .expect("sleeper.axl");
    // The browser stands in as a shell that starts the child, names itself
    // and exits once the child has written its lines; with job control on (`set -m`), so the child is in a group
    // of its own with SIGINT not ignored, as the browser's child is.
    let script = r#"set -m; export ASPECT_GROUP_SIGNALLER=$$; "$0" sleeper > out.txt 2> err.txt & echo $!; for _ in $(seq 300); do grep -q 'out 2' out.txt 2>/dev/null && break; sleep 0.1; done"#;
    let output = Command::new("/bin/sh")
        .args(["-c", script, &aspect_cli()])
        .current_dir(dir.path())
        .env_clear()
        .envs(base_env())
        .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
        .env("HOME", dir.path().join("home"))
        .stdin(Stdio::null())
        .process_group(0)
        .output()
        .expect("sh");
    let pid: i32 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("the child's pid");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    // SAFETY: probing a pid this test started.
    while unsafe { libc::kill(pid, 0) } == 0 {
        if std::time::Instant::now() >= deadline {
            // SAFETY: a signal to the child this test started.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            panic!("the child ran on after its browser was gone");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let out = std::fs::read_to_string(dir.path().join("out.txt")).unwrap();
    let err = std::fs::read_to_string(dir.path().join("err.txt")).unwrap();
    let at = |s: &str| {
        out.find(s)
            .unwrap_or_else(|| panic!("{s:?} not in:\n{out}"))
    };
    assert!(
        at("err 0") < at("out 0") && at("out 0") < at("err 1") && at("err 1") < at("out 1"),
        "{out}"
    );
    assert!(!err.contains("err 0"), "stderr went to stdout: {err}");
    assert!(
        out.contains("interrupted"),
        "stopped as by an interrupt:\n{out}"
    );
}

/// What a bridged child starts (a nested CLI, or the credential helper Bazel
/// runs with the client's environment) is no bridged child of its own: the
/// browser's variables (its pid, its screen's size) are gone from its
/// environment, and a CLI that has it
/// with some other process as its parent ignores it, so neither stops itself
/// nor writes its stderr to its stdout.
#[cfg(unix)]
#[test]
fn what_a_bridged_child_starts_is_not_bridged() {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::create_dir_all(dir.path().join(".aspect")).expect(".aspect");
    std::fs::create_dir(dir.path().join("history")).expect("history");
    std::fs::write(
        dir.path().join(".aspect/nested.axl"),
        r#"load("@std//time.axl", "sleep")

def _outer(ctx):
    script = 'echo "sig=$ASPECT_GROUP_SIGNALLER cols=$COLUMNS rows=$LINES" > inner.txt; "$1" inner 2> inner_err.txt; echo "inner=$?" >> inner.txt'
    return ctx.std.process.command("sh").args(["-c", script, "sh", ctx.std.env.current_exe()]).spawn().wait().code

def _inner(ctx):
    sleep(1000)
    print("inner err")
    return 0

outer = task(implementation = _outer, summary = "x")
inner = task(implementation = _inner, summary = "x")
"#,
    )
    .expect("nested.axl");
    let cli = || {
        let mut cmd = Command::new(aspect_cli());
        cmd.current_dir(dir.path())
            .env_clear()
            .envs(base_env())
            .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
            .env("HOME", dir.path().join("home"))
            .stdin(Stdio::null());
        cmd
    };

    let output = Command::new("/bin/sh")
        .args([
            "-c",
            r#"set -m; export ASPECT_GROUP_SIGNALLER=$$ COLUMNS=91 LINES=17; "$0" outer > out.txt 2>&1 & wait $!"#,
            &aspect_cli(),
        ])
        .current_dir(dir.path())
        .env_clear()
        .envs(base_env())
        .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
        .env("HOME", dir.path().join("home"))
        .stdin(Stdio::null())
        .process_group(0)
        .output()
        .expect("sh");
    let out = std::fs::read_to_string(dir.path().join("out.txt")).unwrap_or_default();
    let inner = std::fs::read_to_string(dir.path().join("inner.txt")).unwrap_or_default();
    assert_eq!(output.status.code(), Some(0), "{out}\n{inner}");
    assert!(
        inner.contains("sig= cols= rows=\n"),
        "the browser's variables reached it: {inner}"
    );
    assert!(inner.contains("inner=0"), "{inner}\n{out}");

    // The Bazel server keeps the environment of the client that started it,
    // so its credential helper can have the variable with another parent.
    let output = cli()
        .arg("inner")
        .env("ASPECT_GROUP_SIGNALLER", "1")
        .output()
        .expect("inner");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("inner err"), "{stderr}");
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("inner err"),
        "its stderr stays its own"
    );
}

/// A bridged child whose browser no longer reads it (its end of the pipe
/// closed, the browser itself still its parent) stops on its own too.
#[cfg(unix)]
#[test]
fn a_bridged_child_stops_once_nothing_reads_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::create_dir_all(dir.path().join(".aspect")).expect(".aspect");
    std::fs::create_dir(dir.path().join("history")).expect("history");
    std::fs::write(
        dir.path().join(".aspect/sleeper.axl"),
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    for _ in range(600):
        if ctx.cancellation.root.cancelled:
            return 130
        sleep(100)
    return 0

sleeper = task(implementation = _impl, summary = "x")
"#,
    )
    .expect("sleeper.axl");
    let started = std::time::Instant::now();
    let output = bridge_sh(
        dir.path(),
        r#"set -m; export ASPECT_GROUP_SIGNALLER=$$; "$0" sleeper | true; wait"#,
        false,
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "the child ran on unread: {output:?}"
    );
}

/// A bridged child already asked to stop (the browser's `q`, one SIGINT to
/// its group) whose browser then goes is not asked again: a second would be
/// the hard stop, ending the run before it is done stopping.
#[cfg(unix)]
#[test]
fn a_bridged_child_asked_to_stop_is_not_asked_again() {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::create_dir_all(dir.path().join(".aspect")).expect(".aspect");
    std::fs::create_dir(dir.path().join("history")).expect("history");
    std::fs::write(
        dir.path().join(".aspect/slow_stop.axl"),
        r#"def _impl(ctx):
    script = 'trap "sleep 1; exit 0" INT; echo up > up.txt; while :; do sleep 0.1; done'
    ctx.std.process.command("sh").args(["-c", script]).spawn().wait()
    ctx.std.fs.write("done.txt", "done")
    return 130

slow_stop = task(implementation = _impl, summary = "x")
"#,
    )
    .expect("slow_stop.axl");
    let script = r#"set -m; export ASPECT_GROUP_SIGNALLER=$$; "$0" slow-stop > out.txt 2>&1 & p=$!; echo $p; for _ in $(seq 300); do [ -f up.txt ] && break; sleep 0.1; done; kill -INT -$p; sleep 0.3"#;
    let output = Command::new("/bin/sh")
        .args(["-c", script, &aspect_cli()])
        .current_dir(dir.path())
        .env_clear()
        .envs(base_env())
        .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
        .env("HOME", dir.path().join("home"))
        .stdin(Stdio::null())
        .process_group(0)
        .output()
        .expect("sh");
    let pid: i32 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("the child's pid");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    // SAFETY: probing a pid this test started.
    while unsafe { libc::kill(pid, 0) } == 0 {
        if std::time::Instant::now() >= deadline {
            // SAFETY: a signal to the group this test started.
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            panic!("the child did not stop");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let out = std::fs::read_to_string(dir.path().join("out.txt")).unwrap_or_default();
    assert!(
        dir.path().join("done.txt").exists(),
        "it was stopped hard:\n{out}"
    );
}

/// A bridged child whose browser was gone before it started (its parent
/// already init) runs nothing of its task (no body, no Bazel), its record
/// written as a stop would end it: ended, cancelled, exit 130.
#[cfg(unix)]
#[test]
fn a_bridged_child_whose_browser_is_already_gone_stops() {
    unstarted(&browser_already_gone(false));
}

/// The same with SIGINT inherited ignored, as a non-interactive shell's `&`
/// job has it.
#[cfg(unix)]
#[test]
fn a_bridged_child_stops_with_sigint_inherited_ignored() {
    unstarted(&browser_already_gone(true));
}

/// The run the History screen ran again, in [`browser_already_gone`].
#[cfg(unix)]
const RERUN_OF: &str = "0ffc7b02-7c95-44e4-8681-a556f7e5adc6";

/// That the sleeper task in `dir` never started, nor Bazel, and its record
/// reads as stopped, the run again it was (`rerun_of`), the flags the
/// browser added kept out of its command line.
#[cfg(unix)]
fn unstarted(dir: &tempfile::TempDir) {
    let out = std::fs::read_to_string(dir.path().join("out.txt")).unwrap_or_default();
    assert!(
        !dir.path().join("started.txt").exists(),
        "the task ran:\n{out}"
    );
    assert!(
        !dir.path().join("bazel-ran").exists(),
        "Bazel started:\n{out}"
    );
    let records: Vec<serde_json::Value> = std::fs::read_dir(dir.path().join("history"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| std::fs::read(e.path().join("task.json")).ok())
        .filter_map(|r| serde_json::from_slice(&r).ok())
        .collect();
    let stopped = records.iter().find(|r| r["task"]["kind"] == "sleeper");
    let Some(r) = stopped else {
        panic!("no record of the stopped run: {records:?}\n{out}");
    };
    assert_eq!(
        (
            &r["status"],
            &r["exit_code"],
            &r["cancelled"],
            &r["rerun_of"],
            &r["argv"].as_array().map(|a| a[1..].to_vec()),
        ),
        (
            &serde_json::json!("ended"),
            &serde_json::json!(130),
            &serde_json::json!(true),
            &serde_json::json!(RERUN_OF),
            &Some(vec![serde_json::json!("sleeper")]),
        ),
        "{r}\n{out}"
    );
}

/// Run a bridged child whose browser exits before it execs the CLI, with
/// SIGINT `ignored` or at its default, and wait for it to stop; its folder.
#[cfg(unix)]
fn browser_already_gone(ignored: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::create_dir_all(dir.path().join(".aspect")).expect(".aspect");
    std::fs::create_dir(dir.path().join("history")).expect("history");
    std::fs::write(
        dir.path().join(".aspect/sleeper.axl"),
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    ctx.std.fs.write("started.txt", "")
    for _ in range(600):
        if ctx.cancellation.root.cancelled:
            return 130
        sleep(100)
    return 0

sleeper = task(implementation = _impl, summary = "x")
"#,
    )
    .expect("sleeper.axl");
    // The child execs the CLI only after the browser, its parent, exited:
    // a job of its own with SIGINT at its default, or (no job control) one
    // that inherits it ignored.
    let script = format!(
        r#"{}export ASPECT_GROUP_SIGNALLER=$$ ASPECT_RERUN="{{\"by\": $$, \"of\": \"{RERUN_OF}\", \"added\": [\"--bridge:enabled=true\", \"--dashboard:enabled=false\"]}}"; sh -c 'sleep 0.5; exec "$0" sleeper --bridge:enabled=true --dashboard:enabled=false' "$0" > out.txt 2>&1 & echo $!"#,
        if ignored { "" } else { "set -m; " }
    );
    let output = bridge_sh(dir.path(), &script, ignored);
    let pid: i32 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("the child's pid");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    // SAFETY: probing a pid this test started.
    while unsafe { libc::kill(pid, 0) } == 0 {
        if std::time::Instant::now() >= deadline {
            // SAFETY: a signal to the group this test started.
            unsafe { libc::kill(-libc::getpgid(pid), libc::SIGKILL) };
            let out = std::fs::read_to_string(dir.path().join("out.txt")).unwrap_or_default();
            panic!("the child ran on unwatched:\n{out}");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    dir
}

/// `/bin/sh -c <script>` in `dir`, standing in for the browser, in a
/// process group of its own, `$0` this CLI, with SIGINT ignored (as a
/// non-interactive shell's `&` job inherits it) or else at its default,
/// whatever this test inherited; Bazel a stub that leaves `bazel-ran`.
#[cfg(unix)]
fn bridge_sh(dir: &std::path::Path, script: &str, ignored: bool) -> std::process::Output {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    // A Bazel that only says it was started (`bazel-ran`).
    let bazel = dir.join("bazel-stub.sh");
    std::fs::write(&bazel, "#!/bin/sh\ntouch bazel-ran\nexit 1\n").expect("bazel stub");
    std::fs::set_permissions(&bazel, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", script, &aspect_cli()])
        .current_dir(dir)
        .env_clear()
        .envs(base_env())
        .env("ASPECT_HISTORY_DIR", dir.join("history"))
        .env("HOME", dir.join("home"))
        .env("BAZEL_REAL", &bazel)
        .stdin(Stdio::null())
        .process_group(0);
    // SAFETY: signal is async-signal-safe and takes plain values.
    unsafe {
        cmd.pre_exec(move || {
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
    cmd.output().expect("sh")
}

/// A run given a `--task:id` (one `R` made, or one typed, in either form)
/// runs again with `r` and with `R`, each time as a new task of its own:
/// the old ID is left out, as the CLI refuses an ID already used.
#[cfg(unix)]
#[test]
fn a_run_with_a_task_id_runs_again_with_a_new_one() {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::create_dir_all(dir.path().join(".aspect")).expect(".aspect");
    std::fs::create_dir(dir.path().join("history")).expect("history");
    std::fs::write(
        dir.path().join(".aspect/again.axl"),
        r#"load("@aspect//private/lib/history_child.axl", "again_command", "new_task_id")

def _hi(ctx):
    return 0

def _again(ctx):
    history = ctx.std.history
    state = {"browser": {"history": history}}
    for n, old in enumerate(["11111111-1111-4111-8111-111111111111", "22222222-2222-4222-8222-222222222222"]):
        record = history.get(old)
        if record == None:
            fail("no record " + old)
        before = len(history.list(limit = 100))
        r = again_command(state, record, True).stdout("null").stderr("null").spawn().wait()
        if r.code != 0:
            fail("r of %s exited %r" % (old, r.code))
        given = new_task_id(ctx.std.process.id(), 1795365737634, n)
        big_r = again_command(state, record, False, task_id = given).stdout("null").stderr("null").spawn().wait()
        if big_r.code != 0:
            fail("R of %s exited %r" % (old, big_r.code))
        if history.get(given) == None:
            fail("R's run not found by its ID")
        if len(history.list(limit = 100)) != before + 2:
            fail("not two new runs")
    return 0

hi = task(implementation = _hi, summary = "x")
again = task(implementation = _again, summary = "x")
"#,
    )
    .expect("again.axl");
    let cli = |args: &[&str]| {
        let out = Command::new(aspect_cli())
            .args(args)
            .current_dir(dir.path())
            .env_clear()
            .envs(base_env())
            .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
            .env("HOME", dir.path().join("home"))
            .stdin(Stdio::null())
            .output()
            .expect("aspect");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(0), "aspect {args:?}:\n{stderr}");
    };
    cli(&["hi", "--task:id=11111111-1111-4111-8111-111111111111"]);
    cli(&["hi", "--task:id", "22222222-2222-4222-8222-222222222222"]);
    cli(&["again"]);
}

/// A task waiting on a child it runs in the terminal's foreground, as `R`
/// does, for `secs` at most, then saying how it exited: `child <code>`.
#[cfg(unix)]
fn foreground_task(sh: &str) -> String {
    format!(
        r#"def _impl(ctx):
    proc = ctx.std.process.command("sh").arg("-c").arg({sh:?}).foreground().spawn()
    for _ in range(1200):
        status = proc.try_wait(timeout_ms = 50)
        if status != None:
            print("child %r" % status.code)
            return 0
    print("child still waited for")
    return 1

t = task(implementation = _impl, summary = "x")
"#
    )
}

/// A task that stops its child on purpose (SIGSTOP) and waits three
/// seconds for it: `child still stopped` where nothing continued it.
#[cfg(unix)]
fn stopping_task(foreground: bool) -> String {
    format!(
        r#"def _impl(ctx):
    cmd = ctx.std.process.command("sh").arg("-c").arg("kill -STOP $$; echo continued")
    proc = (cmd.foreground() if {foreground} else cmd).spawn()
    status = proc.try_wait(timeout_ms = 3000)
    if status != None:
        print("child ended %r" % status.code)
        return 1
    print("child still stopped")
    proc.kill()
    proc.wait()
    return 0

t = task(implementation = _impl, summary = "x")
"#,
        foreground = if foreground { "True" } else { "False" }
    )
}

/// A child stopped on purpose (SIGSTOP) stays stopped: in the terminal's
/// foreground, and under a CLI that ignores Ctrl+Z as its parent left it
/// (which, unlike a run the History screen hands the terminal, was not told
/// to undo its children's terminal stops).
#[cfg(unix)]
#[test]
fn a_child_stopped_on_purpose_stays_stopped() {
    let dir = with_task(&stopping_task(true));
    let (mut child, got, _keys) = pty_in(dir.path(), &["t"]);
    let mut seen = Vec::new();
    see(&mut child, &got, &mut seen, "child still stopped", 60);
    assert_eq!(exit_within(&mut child, 30).code(), Some(0));

    use std::os::unix::process::CommandExt;
    let dir = with_task(&stopping_task(false));
    let mut cmd = Command::new(aspect_cli());
    cmd.arg("t")
        .current_dir(dir.path())
        .env_clear()
        .envs(base_env())
        .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
        .env("HOME", dir.path().join("home"))
        .stdin(Stdio::null());
    // SAFETY: signal is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGTSTP, libc::SIG_IGN);
            Ok(())
        });
    }
    let out = cmd.output().expect("aspect");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(stderr.contains("child still stopped"), "{stderr}");
    assert_eq!(out.status.code(), Some(0), "{stderr}");
}

/// Ctrl+Z reaches a foreground child that takes it back from being ignored
/// (as a program installing its own handler does): it stops, and is
/// continued, so it runs to its end and the task's wait ends with it.
#[cfg(unix)]
#[test]
fn ctrl_z_in_a_foreground_child_does_not_keep_the_terminal() {
    let dir = with_task(&foreground_task(&format!(
        "exec {} __stops_on_ctrl_z",
        common::basil_bin()
    )));
    let (mut child, got, mut keys) = pty_in(dir.path(), &["t"]);
    let mut seen = Vec::new();
    see(&mut child, &got, &mut seen, "ready", 60);
    type_keys(&mut keys, b"\x1a");
    see(&mut child, &got, &mut seen, "child 0", 30);
    assert!(String::from_utf8_lossy(&seen).contains("finished"));
    assert_eq!(exit_within(&mut child, 30).code(), Some(0));
}

/// Ctrl+Z reaching a program a foreground child runs with the terminal's
/// streams, as `aspect run` runs one under a run handed the terminal: the
/// program, in the child's own group, stops alone, and the child
/// aspect-cli, which the screen told to (`ASPECT_RERUN`'s `terminal`),
/// continues it rather than wait on it for good.
#[cfg(unix)]
#[test]
fn ctrl_z_in_a_foreground_childs_program_does_not_keep_the_terminal() {
    let dir = with_task(&format!(
        r#"def _outer(ctx):
    # As the History screen marks a run it hands the terminal.
    marks = json.encode({{"by": ctx.std.process.id(), "of": "11111111-1111-4111-8111-111111111111", "added": [], "terminal": True}})
    proc = ctx.std.process.command(ctx.std.env.current_exe()).arg("inner").env("ASPECT_RERUN", marks).foreground().spawn()
    for _ in range(1200):
        status = proc.try_wait(timeout_ms = 50)
        if status != None:
            print("child %r" % status.code)
            return 0
    return 1

def _inner(ctx):
    status = ctx.std.process.command({basil:?}).arg("__stops_on_ctrl_z").stdin("inherit").stdout("inherit").stderr("inherit").spawn().wait()
    print("program %r" % status.code)
    return 0

t = task(implementation = _outer, summary = "x")
inner = task(implementation = _inner, summary = "x")
"#,
        basil = common::basil_bin()
    ));
    let (mut child, got, mut keys) = pty_in(dir.path(), &["t"]);
    let mut seen = Vec::new();
    see(&mut child, &got, &mut seen, "ready", 60);
    type_keys(&mut keys, b"\x1a");
    see(&mut child, &got, &mut seen, "program 0", 30);
    see(&mut child, &got, &mut seen, "child 0", 30);
    assert!(String::from_utf8_lossy(&seen).contains("finished"));
    assert_eq!(exit_within(&mut child, 30).code(), Some(0));
}

/// Ctrl+Z on a foreground child aspect-cli holding a screen of its own: it
/// gives the screen back and stops by Ctrl+Z's signal, which the task
/// waiting on it undoes, so the child takes its screen again and goes on to
/// read the key that ends it.
#[cfg(unix)]
#[test]
fn ctrl_z_on_a_foreground_childs_screen_does_not_keep_the_terminal() {
    let dir = with_task(
        r#"def _outer(ctx):
    proc = ctx.std.process.command(ctx.std.env.current_exe()).arg("inner").foreground().spawn()
    for _ in range(1200):
        status = proc.try_wait(timeout_ms = 50)
        if status != None:
            print("child %r" % status.code)
            return 0
    return 1

def _inner(ctx):
    screen = ctx.std.term.take()
    screen.write("SCREEN UP")
    for _ in range(600):
        if screen.key(timeout_ms = 100) == "q":
            break
    screen.release()
    return 0

t = task(implementation = _outer, summary = "x")
inner = task(implementation = _inner, summary = "x")
"#,
    );
    let (mut child, got, mut keys) = pty_in(dir.path(), &["t"]);
    let mut seen = Vec::new();
    see(&mut child, &got, &mut seen, "SCREEN UP", 60);
    seen.clear();
    type_keys(&mut keys, b"\x1a");
    // Given back, then taken again once continued.
    see(&mut child, &got, &mut seen, "\x1b[?1049h", 30);
    type_keys(&mut keys, b"q");
    see(&mut child, &got, &mut seen, "child 0", 30);
    assert_eq!(exit_within(&mut child, 30).code(), Some(0));
}

/// A task run in the terminal's foreground as `R` runs one (marked so), that
/// runs a nested aspect-cli (`inner`) interactively: `{inner}` is that
/// inner task's body.
#[cfg(unix)]
fn nested_task(inner: &str) -> String {
    format!(
        r#"def _outer(ctx):
    marks = json.encode({{"by": ctx.std.process.id(), "of": "11111111-1111-4111-8111-111111111111", "added": [], "terminal": True}})
    proc = ctx.std.process.command(ctx.std.env.current_exe()).arg("mid").env("ASPECT_RERUN", marks).foreground().spawn()
    for _ in range(1200):
        status = proc.try_wait(timeout_ms = 50)
        if status != None:
            print("child %r" % status.code)
            return 0
    return 1

def _mid(ctx):
    status = ctx.std.process.command(ctx.std.env.current_exe()).arg("inner").interactive(True).spawn().wait()
    print("mid %r" % status.code)
    return 0

def _inner(ctx):
{inner}

t = task(implementation = _outer, summary = "x")
mid = task(implementation = _mid, summary = "x")
inner = task(implementation = _inner, summary = "x")
"#
    )
}

/// Ctrl+Z on a program a nested aspect-cli runs under a run handed the
/// terminal (`aspect run` inside a task `R` ran): the watch is handed down
/// (`ASPECT_WATCH_STOPS`), so the nested CLI continues its program.
#[cfg(unix)]
#[test]
fn ctrl_z_in_a_nested_clis_program_does_not_keep_the_terminal() {
    let dir = with_task(&nested_task(&format!(
        r#"    status = ctx.std.process.command({basil:?}).arg("__stops_on_ctrl_z").stdin("inherit").stdout("inherit").stderr("inherit").spawn().wait()
    print("program %r" % status.code)
    return 0"#,
        basil = common::basil_bin()
    )));
    let (mut child, got, mut keys) = pty_in(dir.path(), &["t"]);
    let mut seen = Vec::new();
    see(&mut child, &got, &mut seen, "ready", 60);
    type_keys(&mut keys, b"\x1a");
    see(&mut child, &got, &mut seen, "program 0", 30);
    see(&mut child, &got, &mut seen, "child 0", 30);
    assert!(String::from_utf8_lossy(&seen).contains("finished"));
    assert_eq!(exit_within(&mut child, 30).code(), Some(0));
}

/// Ctrl+Z on a nested aspect-cli holding a screen under a run handed the
/// terminal: its group (led by the CLI `R` ran, whose parent is in another
/// group) is not orphaned, so it stops with SIGTSTP, which that CLI
/// undoes, and the screen comes back.
#[cfg(unix)]
#[test]
fn ctrl_z_on_a_nested_clis_screen_does_not_keep_the_terminal() {
    let dir = with_task(&nested_task(
        r#"    screen = ctx.std.term.take()
    screen.write("SCREEN UP")
    for _ in range(600):
        if screen.key(timeout_ms = 100) == "q":
            break
    screen.release()
    return 0"#,
    ));
    let (mut child, got, mut keys) = pty_in(dir.path(), &["t"]);
    let mut seen = Vec::new();
    see(&mut child, &got, &mut seen, "SCREEN UP", 60);
    seen.clear();
    type_keys(&mut keys, b"\x1a");
    see(&mut child, &got, &mut seen, "\x1b[?1049h", 30);
    type_keys(&mut keys, b"q");
    see(&mut child, &got, &mut seen, "child 0", 30);
    assert_eq!(exit_within(&mut child, 30).code(), Some(0));
}

/// A build that nested aspect-cli runs once its screen took Ctrl+Z: its
/// Bazel client (here a wrapper, as bazelisk is, with the program it runs
/// in the background, both stand-ins over basil) stops with the CLI, and
/// is continued, the wrapper with what it runs, once the CLI is: so the
/// build finishes, though the screen's CLI waits on Bazel's events rather
/// than on the client.
#[cfg(unix)]
#[test]
fn ctrl_z_on_a_nested_clis_screen_lets_its_build_finish() {
    use std::os::unix::fs::PermissionsExt;
    let dir = with_task(&nested_task(
        r#"    screen = ctx.std.term.take()
    screen.write("SCREEN UP")
    build = ctx.bazel.build("//...")
    status = build.wait()
    screen.write("BUILT")
    for _ in range(600):
        if screen.key(timeout_ms = 100) == "q":
            break
    screen.release()
    print("built %r" % status.code)
    return 0"#,
    ));
    let ready = dir.path().join("client.ready");
    let wrapper = dir.path().join("bazel-wrapper.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ncase \" $* \" in *\" build \"*) sleep 4 & touch {ready:?}; wait;; esac\nexec {basil:?} \"$@\"\n",
            basil = common::basil_bin()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (mut child, got, mut keys) =
        pty_in_env(dir.path(), &["t"], &[("BAZEL_REAL", wrapper.as_os_str())]);
    let mut seen = Vec::new();
    see(&mut child, &got, &mut seen, "SCREEN UP", 60);
    let waited = std::time::Instant::now();
    while !ready.exists() {
        assert!(waited.elapsed().as_secs() < 60, "the client never started");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    type_keys(&mut keys, b"\x1a");
    see(&mut child, &got, &mut seen, "BUILT", 30);
    type_keys(&mut keys, b"q");
    see(&mut child, &got, &mut seen, "child 0", 30);
    assert!(String::from_utf8_lossy(&seen).contains("built 0"));
    assert_eq!(exit_within(&mut child, 30).code(), Some(0));
}

/// A program in the group a run handed the terminal stopped on purpose
/// (SIGSTOP) stays stopped through a Ctrl+Z that stops the program that run
/// waits on: that program alone is continued, nothing else in its group.
#[cfg(unix)]
#[test]
fn a_program_stopped_on_purpose_stays_stopped_through_ctrl_z() {
    let dir = with_task(&format!(
        r#"load("@std//time.axl", "sleep")

def _outer(ctx):
    marks = json.encode({{"by": ctx.std.process.id(), "of": "11111111-1111-4111-8111-111111111111", "added": [], "terminal": True}})
    proc = ctx.std.process.command(ctx.std.env.current_exe()).arg("inner").env("ASPECT_RERUN", marks).foreground().spawn()
    for _ in range(1200):
        status = proc.try_wait(timeout_ms = 50)
        if status != None:
            print("child %r" % status.code)
            return 0
    return 1

def _state(ctx, pid):
    return ctx.std.process.command("ps").args(["-o", "stat=", "-p", str(pid)]).stdout("piped").spawn().wait_with_output().stdout.strip()

def _inner(ctx):
    sibling = ctx.std.process.command("sh").arg("-c").arg("kill -STOP $$; echo woke").spawn()
    for _ in range(100):
        if _state(ctx, sibling.id).startswith("T"):
            break
        sleep(50)
    print("sibling before %s" % _state(ctx, sibling.id)[:1])
    status = ctx.std.process.command({basil:?}).arg("__stops_on_ctrl_z").stdin("inherit").stdout("inherit").stderr("inherit").spawn().wait()
    print("program %r, sibling after %s" % (status.code, _state(ctx, sibling.id)[:1]))
    sibling.kill()
    sibling.wait()
    return 0

t = task(implementation = _outer, summary = "x")
inner = task(implementation = _inner, summary = "x")
"#,
        basil = common::basil_bin()
    ));
    let (mut child, got, mut keys) = pty_in(dir.path(), &["t"]);
    let mut seen = Vec::new();
    see(&mut child, &got, &mut seen, "ready", 60);
    type_keys(&mut keys, b"\x1a");
    see(&mut child, &got, &mut seen, "child 0", 30);
    let text = String::from_utf8_lossy(&seen).into_owned();
    assert!(text.contains("sibling before T"), "{text}");
    assert!(text.contains("finished"), "{text}");
    assert!(text.contains("program 0, sibling after T"), "{text}");
    assert_eq!(exit_within(&mut child, 30).code(), Some(0));
}

/// A CLI told to undo its children's terminal stops hands that only to a
/// child that is this CLI (`ASPECT_WATCH_STOPS`), never to another program
/// it runs; the launcher (`aspect`, found on `PATH`) is this CLI once it
/// execs it.
#[cfg(unix)]
#[test]
fn the_stop_watch_goes_only_to_this_cli() {
    let dir = with_task(
        r#"def _impl(ctx):
    for program in ["sh", "aspect"]:
        out = ctx.std.process.command(program).arg("-c").arg("echo $0 seen=$ASPECT_WATCH_STOPS.").stdout("piped").spawn().wait_with_output()
        print(out.stdout.strip())
    return 0

t = task(implementation = _impl, summary = "x")
"#,
    );
    let marks = format!(
        r#"{{"by": {}, "of": "11111111-1111-4111-8111-111111111111", "added": [], "terminal": true}}"#,
        std::process::id()
    );
    // A stand-in for the launcher: a shell, by the launcher's name.
    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::os::unix::fs::symlink("/bin/sh", bin.join("aspect")).unwrap();
    let env = base_env();
    let path = format!(
        "{}:{}",
        bin.display(),
        env.get("PATH").map_or("/usr/bin:/bin", String::as_str)
    );
    let out = Command::new(aspect_cli())
        .arg("t")
        .current_dir(dir.path())
        .env_clear()
        .envs(env)
        .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
        .env("HOME", dir.path().join("home"))
        .env("ASPECT_RERUN", marks)
        .env("PATH", path)
        .stdin(Stdio::null())
        .output()
        .expect("aspect");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(stderr.contains("sh seen=."), "{stderr}");
    let launcher = stderr.split("aspect seen=").nth(1).unwrap_or("");
    let pid: String = launcher.chars().take_while(char::is_ascii_digit).collect();
    assert!(
        !pid.is_empty() && launcher[pid.len()..].starts_with('.'),
        "{stderr}"
    );
}

/// A foreground child killed outright, with the terminal in raw mode, gives
/// the terminal back: to this process's group (a key can be read), in the
/// cooked modes it had before the child ran.
#[cfg(unix)]
#[test]
fn a_killed_foreground_child_gives_the_terminal_back() {
    let dir = with_task(
        r#"def _cooked(ctx):
    out = ctx.std.process.command("stty").arg("-a").stdin("inherit").stdout("piped").spawn().wait_with_output()
    words = out.stdout.replace(";", " ").split()
    return [w for w in ["icanon", "echo", "isig", "ixon", "opost"] if w not in words] == []

def _impl(ctx):
    before = _cooked(ctx)
    proc = ctx.std.process.command("sh").arg("-c").arg("stty raw -echo; kill -KILL $$").foreground().spawn()
    status = proc.wait()
    ctx.std.term.key(timeout_ms = 10)
    print("killed %r · modes %s" % (status.signal, "kept" if before and _cooked(ctx) else "changed"))
    return 0

t = task(implementation = _impl, summary = "x")
"#,
    );
    let (mut child, got, _keys) = pty_in(dir.path(), &["t"]);
    let mut seen = Vec::new();
    see(&mut child, &got, &mut seen, "killed 9 · modes kept", 60);
    assert_eq!(exit_within(&mut child, 30).code(), Some(0));
}

/// `ctx.std.term.key()` with no screen held reads keys as typed, Ctrl+C
/// one of them rather than an interrupt, unechoed, and puts the terminal's
/// modes back.
#[cfg(unix)]
#[test]
fn a_key_is_read_without_a_screen() {
    let dir = with_task(
        r#"def _cooked(ctx):
    out = ctx.std.process.command("stty").arg("-a").stdin("inherit").stdout("piped").spawn().wait_with_output()
    words = out.stdout.replace(";", " ").split()
    return [w for w in ["icanon", "echo", "isig", "ixon", "opost"] if w not in words] == []

def _impl(ctx):
    before = _cooked(ctx)
    got = []
    for n in range(3):
        print("ready %d" % n)
        key = ctx.std.term.key(timeout_ms = 30000)
        got.append(str(key))
    print("got %s · modes %s" % (" ".join(got), "kept" if before and _cooked(ctx) else "changed"))
    return 0

t = task(implementation = _impl, summary = "x")
"#,
    );
    let (mut child, got, mut keys) = pty_in(dir.path(), &["t"]);
    let mut seen = Vec::new();
    // Each key typed once the task says it waits for it: inside a wait,
    // never between two, where the terminal would echo it.
    for (n, key) in [&b"x"[..], b"\x03", b"\r"].into_iter().enumerate() {
        see(&mut child, &got, &mut seen, &format!("ready {n}"), 60);
        std::thread::sleep(std::time::Duration::from_millis(200));
        type_keys(&mut keys, key);
    }
    see(
        &mut child,
        &got,
        &mut seen,
        "got x ctrl-c enter · modes kept",
        30,
    );
    assert!(!String::from_utf8_lossy(&seen).contains("xgot"), "echoed");
    assert_eq!(exit_within(&mut child, 30).code(), Some(0));
}

/// A key wait with no screen ends as soon as the run is cancelled (here a
/// SIGTERM), not when its timeout passes, so a long wait can be one call:
/// the body goes on to its end, its defers run, well before the stop's
/// backstop would end the process.
#[cfg(unix)]
#[test]
fn a_key_wait_ends_at_once_when_the_run_is_cancelled() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.defer(lambda: print("key wait ended"))
    print("waiting")
    ctx.std.term.key(timeout_ms = 120000)
    return 0

t = task(implementation = _impl, summary = "x")
"#,
    );
    let (mut child, got, _keys) = pty_in(dir.path(), &["t"]);
    let mut seen = Vec::new();
    see(&mut child, &got, &mut seen, "waiting", 60);
    std::thread::sleep(std::time::Duration::from_millis(300));
    // SAFETY: a signal to the child this test spawned and has not reaped.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    see(&mut child, &got, &mut seen, "key wait ended", 30);
    exit_within(&mut child, 30);
}

/// A run the History screen starts again (`ASPECT_RERUN`, naming its
/// parent) records which run it runs again and keeps the flags the screen
/// added out of its command line, those alone: any other argument named
/// stays. A command the `aspect` shell starts names no run, and only its
/// flags are kept out. One naming another process, or a run by no task ID's
/// form, is not one; and nothing it starts sees the variable.
#[test]
fn a_run_started_again_says_so_in_its_record() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("seen: %r" % ctx.std.env.var("ASPECT_RERUN"))
    return 0

t = task(implementation = _impl, summary = "x", args = {"what": args.positional(minimum = 0, maximum = 1)})
"#,
    );
    let of = "11111111-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let run = |by: u32, of: Option<&str>, id: &str| {
        let of = of
            .map(|of| format!(r#""of": "{of}", "#))
            .unwrap_or_default();
        let marks = format!(
            r#"{{"by": {by}, {of}"added": ["--bridge:enabled=true", "--task:id={id}", "hidden"]}}"#
        );
        let out = Command::new(aspect_cli())
            .args([
                "t",
                "--bridge:enabled=true",
                &format!("--task:id={id}"),
                "hidden",
            ])
            .current_dir(dir.path())
            .env_clear()
            .envs(base_env())
            .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
            .env("HOME", dir.path().join("home"))
            .env("ASPECT_RERUN", marks)
            .stdin(Stdio::null())
            .output()
            .expect("aspect");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(stderr.contains("seen: None"), "{stderr}");
    };
    run(
        std::process::id(),
        Some(of),
        "22222222-2222-4222-8222-222222222222",
    );
    run(1, Some(of), "33333333-3333-4333-8333-333333333333");
    run(
        std::process::id(),
        Some("11111111-aaaa"),
        "44444444-4444-4444-8444-444444444444",
    );
    run(
        std::process::id(),
        None,
        "55555555-5555-4555-8555-555555555555",
    );
    let listed = history_in(dir.path(), &["list", "--output=json"]);
    let records: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("json");
    let by_id = |id: &str| {
        records
            .as_array()
            .expect("records")
            .iter()
            .find(|r| r["task"]["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("no record {id}: {records}"))
    };
    let mine = by_id("22222222-2222-4222-8222-222222222222");
    assert_eq!(mine["rerun_of"], of);
    assert_eq!(
        mine["argv"].as_array().map(|a| a[1..].to_vec()),
        Some(vec![serde_json::json!("t"), serde_json::json!("hidden")]),
        "{mine}"
    );
    assert_eq!(
        mine["added_flags"],
        serde_json::json!([
            "--bridge:enabled=true",
            "--task:id=22222222-2222-4222-8222-222222222222"
        ])
    );
    let typed = by_id("55555555-5555-4555-8555-555555555555");
    assert!(typed.get("rerun_of").is_none(), "{typed}");
    assert_eq!(
        typed["argv"].as_array().map(|a| a[1..].to_vec()),
        Some(vec![serde_json::json!("t"), serde_json::json!("hidden")]),
        "{typed}"
    );
    for other in [
        "33333333-3333-4333-8333-333333333333",
        "44444444-4444-4444-8444-444444444444",
    ] {
        let other = by_id(other);
        assert!(other.get("rerun_of").is_none(), "{other}");
        assert_eq!(other["argv"].as_array().map(Vec::len), Some(5), "{other}");
    }
}

/// `aspect <args>` in `dir` ([`scratch`]), piped, which must exit 0.
fn cli_ok(dir: &std::path::Path, args: &[&str]) {
    let out = Command::new(aspect_cli())
        .args(args)
        .current_dir(dir)
        .env_clear()
        .envs(base_env())
        .env("ASPECT_HISTORY_DIR", dir.join("history"))
        .env("HOME", dir.join("home"))
        .stdin(Stdio::null())
        .output()
        .expect("aspect");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(0), "aspect {args:?}:\n{stderr}");
}

/// A task that says it started, then waits while `.aspect/hold` exists.
const HELD_TASK: &str = r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    print("held task started")
    for _ in range(1200):
        if not ctx.std.fs.exists(".aspect/hold"):
            break
        sleep(50)
    print("held task done")
    return 0

t = task(implementation = _impl, summary = "x")
"#;

/// `R` end to end: asked first, the screen given back, the run's output on
/// the main screen between a line saying it has the terminal and one
/// saying how it ended, Enter back to the list, and `q` then quits.
#[cfg(unix)]
#[test]
fn a_run_handed_the_terminal_comes_back_to_the_list() {
    let dir = with_task(HELD_TASK);
    cli_ok(dir.path(), &["t"]);
    let (mut child, got, mut keys) = pty_in(dir.path(), &["history", "browse"]);
    let mut seen = Vec::new();
    see(&mut child, &got, &mut seen, "aspect history", 60);
    // Every run, not only builds.
    type_keys(&mut keys, b"f");
    std::thread::sleep(std::time::Duration::from_millis(300));
    type_keys(&mut keys, b"f");
    see(&mut child, &got, &mut seen, "all runs", 30);
    type_keys(&mut keys, b"R");
    see(&mut child, &got, &mut seen, "Run in the terminal here?", 30);
    type_keys(&mut keys, b"\r");
    see(
        &mut child,
        &got,
        &mut seen,
        "has the terminal · Ctrl+C goes to it",
        30,
    );
    see(&mut child, &got, &mut seen, "held task done", 60);
    see(
        &mut child,
        &got,
        &mut seen,
        "✔ done · Enter returns to History",
        30,
    );
    seen.clear();
    type_keys(&mut keys, b"\r");
    see(&mut child, &got, &mut seen, "q quit", 30);
    type_keys(&mut keys, b"q");
    assert_eq!(exit_within(&mut child, 30).code(), Some(0));
}

/// Told to stop (SIGTERM) with a run started again going, the browser asks
/// it to stop once and waits for it: it exits with the signal's code, the
/// run's record says it ran again the one it did and was cancelled, and
/// nothing it started is left.
#[cfg(unix)]
#[test]
fn a_stopped_browser_stops_the_run_it_started() {
    let dir = with_task(HELD_TASK);
    cli_ok(
        dir.path(),
        &["t", "--task:id=44444444-4444-4444-8444-444444444444"],
    );
    std::fs::write(dir.path().join(".aspect/hold"), "").expect("hold");
    let (mut child, got, mut keys) = pty_in(dir.path(), &["history", "browse"]);
    let mut seen = Vec::new();
    see(&mut child, &got, &mut seen, "aspect history", 60);
    type_keys(&mut keys, b"f");
    std::thread::sleep(std::time::Duration::from_millis(300));
    type_keys(&mut keys, b"f");
    see(&mut child, &got, &mut seen, "all runs", 30);
    type_keys(&mut keys, b"r");
    see(&mut child, &got, &mut seen, "Run again here?", 30);
    type_keys(&mut keys, b"\r");
    see(&mut child, &got, &mut seen, "held task started", 60);
    let started = common::descendants(child.id());
    assert!(!started.is_empty(), "no run started");
    // SAFETY: a signal to the child this test started.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    assert_eq!(exit_within(&mut child, 60).code(), Some(143));
    let left: Vec<u32> = started
        .into_iter()
        // SAFETY: a null signal only asks whether the pid names a process.
        .filter(|&pid| unsafe { libc::kill(pid as i32, 0) } == 0)
        .collect();
    assert!(left.is_empty(), "left running: {left:?}");
    let listed = history_in(dir.path(), &["list", "--output=json"]);
    let records: serde_json::Value = serde_json::from_slice(&listed.stdout).expect("json");
    let again = records
        .as_array()
        .expect("records")
        .iter()
        .find(|r| r["rerun_of"] == "44444444-4444-4444-8444-444444444444")
        .cloned()
        .unwrap_or_else(|| panic!("no run of it again: {records}"));
    assert_eq!(again["cancelled"], true, "{again}");
}

/// A task's run is traced as `execute.task`, with its name, kind, ID and
/// exit code (`OTEL_TRACES_EXPORTER=console` prints each span as it ends):
/// the span stays on running a task, beside recording one not run.
#[cfg(unix)]
#[test]
fn a_task_run_is_traced_as_execute_task() {
    let dir = with_task(
        "def _impl(ctx):\n    return 0\n\nt = task(implementation = _impl, summary = \"x\")\n",
    );
    let out = Command::new(aspect_cli())
        .arg("t")
        .current_dir(dir.path())
        .env_clear()
        .envs(base_env())
        .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
        .env("HOME", dir.path().join("home"))
        .env("OTEL_TRACES_EXPORTER", "console")
        .stdin(Stdio::null())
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
