//! The TUI, from the runtime's side.
//!
//! - A bridged child (`ASPECT_BRIDGE` naming its parent, fd 3 the bridge's
//!   write end) reports on fd 3 alone: the messages its task sends, then
//!   what is left of the CLI's own output (`cli`) and `exit`; nothing of it
//!   reaches its stdout or stderr, while its output files keep the run as
//!   any run's. It keeps one record, its command line as typed. Neither the
//!   variable nor the descriptor reaches what it starts. A task that needs
//!   the terminal says so (`terminal`) and runs nothing. It stops itself
//!   once its parent dies or stops reading, never asked twice, and runs
//!   nothing when its parent was gone before it started; its last message is `exit`
//!   with its code and whether it was cancelled.
//! - A task that keeps history and becomes another command (`exec()`)
//!   ends its record first; bridged, the program's output is the run's
//!   own lines, kept with it.
//! - `--tui` off a terminal changes nothing a run prints; on one it
//!   says why it is ignored for a task that needs the terminal, or where
//!   the TUI cannot take the terminal; a bad value is a usage error; the
//!   `--tui=false` keeps a bare `aspect` printing the help, and the
//!   user's `console.tui` set to `auto` leaves a task that keeps no history or writes
//!   for a program to run plainly, once; `--output=json` is a program's only for a task
//!   that takes `--output`; `__tui` cannot be typed.
//! - the TUI on a pseudo-terminal, read through `vt100`: opening on the
//!   alternate screen and leaving with a recap of the session's commands
//!   on the main one, commands run as blocks of its pane (an `answer`
//!   task's its output alone, but for a failure's verdict), a block selected
//!   and its view opened, the pane keeping its place across screens, keys
//!   that change nothing and resizes, following after a terminal task and
//!   a switch into another workspace, the
//!   run's process group getting Ctrl+C, stopping its run on a signal or a
//!   hangup, waiting for a run slow to stop, a terminal task typed running
//!   with the terminal and coming back, a failed build reopened from the
//!   list as it ended, a running build's console taking the terminal's new
//!   width once it is resized, the repository's task hooks running
//!   around its runs, not around it, and `$RANDOM` typed at the prompt a
//!   new number each time its run runs.

#![cfg(unix)]

mod common;
mod foreground_job;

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
    let mut cmd = common::aspect_command();
    cmd.current_dir(dir)
        .env_clear()
        .envs(base_env())
        .env("ASPECT_HISTORY_DIR", dir.join("history"))
        .env("HOME", dir.join("home"))
        .stdin(Stdio::null());
    cmd
}

/// The records `dir`'s history keeps, in every workspace's folder.
fn records(dir: &std::path::Path) -> Vec<(std::path::PathBuf, serde_json::Value)> {
    common::history_entries(&dir.join("history"))
        .into_iter()
        .filter_map(|e| {
            let record = std::fs::read(e.join("task.json")).ok()?;
            Some((e, serde_json::from_slice(&record).ok()?))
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
/// on a thread of its own so a child never waits on a full pipe; bytes that
/// are not UTF-8 (a line cut inside a character) replaced.
fn read_all(mut read: std::io::PipeReader) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut got = Vec::new();
        let _ = read.read_to_end(&mut got);
        String::from_utf8_lossy(&got).into_owned()
    })
}

/// `aspect <args>` in `dir` as this test's bridged child: its output, and
/// the bridge's messages, one JSON object a line.
fn bridged(dir: &std::path::Path, args: &[&str]) -> (Output, Vec<serde_json::Value>) {
    bridged_with(dir, args, &[])
}

/// [`bridged`], with `env` set too (an `ASPECT_BRIDGE` in it replacing
/// the offer's).
fn bridged_with(
    dir: &std::path::Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> (Output, Vec<serde_json::Value>) {
    let (output, messages, _) = bridged_counting_cut(dir, args, env);
    (output, messages)
}

/// [`bridged_with`], and how many of the bridge's lines were skipped as the
/// TUI skips them (`json.try_decode` in `child.axl`): any that is not a
/// JSON object with a string `t`, as the line a bridge cuts where it gives
/// up on a TUI that fell behind.
fn bridged_counting_cut(
    dir: &std::path::Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> (Output, Vec<serde_json::Value>, usize) {
    let (read, write) = std::io::pipe().expect("pipe");
    let mut cmd = cli(dir);
    cmd.args(args)
        .env("ASPECT_BRIDGE", bridge_var(std::process::id()))
        .envs(env.iter().copied());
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
    let mut cut = 0;
    let mut parsed = vec![];
    for line in messages.lines() {
        match serde_json::from_str::<serde_json::Value>(line) {
            Ok(message) if message["t"].is_string() => parsed.push(message),
            _ => cut += 1,
        }
    }
    (output, parsed, cut)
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

sender = task(implementation = _impl, summary = "x")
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

/// A bridged run of a task declared `task(display = "view")` sends
/// `view` and its record says it had its run view (`display: "view"`),
/// which the pane reads; a task that neither builds nor asks says
/// `"pane"`.
#[test]
fn a_bridged_view_task_says_so_in_its_record() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("shown in its run view")
    return 0

own = task(implementation = _impl, summary = "x", display = "view")
plain = task(implementation = _impl, summary = "x")
"#,
    );
    let (out, messages) = bridged(dir.path(), &["own"]);
    assert!(out.status.success(), "{out:?}");
    assert!(messages.iter().any(|m| m["t"] == "view"), "{messages:?}");
    let (out, _) = bridged(dir.path(), &["plain"]);
    assert!(out.status.success(), "{out:?}");
    let mut kept: Vec<(String, Option<String>)> = records(dir.path())
        .into_iter()
        .map(|(_, r)| {
            (
                r["task"]["kind"].as_str().unwrap_or("").to_owned(),
                r["display"].as_str().map(str::to_owned),
            )
        })
        .collect();
    kept.sort();
    assert_eq!(
        kept,
        [
            ("own".to_owned(), Some("view".to_owned())),
            ("plain".to_owned(), Some("pane".to_owned()))
        ]
    );
}

/// A bridged child's messages go to fd 3 alone: its task's own first, then
/// the CLI's lines (its own, as `[line, links, coloured, seq]`) and `exit`
/// last, nothing of them on its stdout or stderr, each stamped with when
/// it was sent (`ms`, never going back), the first, the task's and the
/// exit with the wall clock then (`epoch_ms`). Its record is its one,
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
    let stamps: Vec<Option<u64>> = messages.iter().map(|m| m["ms"].as_u64()).collect();
    assert!(
        stamps.iter().all(Option::is_some) && stamps.is_sorted(),
        "every message timed, in order: {messages:?}"
    );
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_millis() as u64;
    let epoch = messages[0]["epoch_ms"].as_u64().unwrap_or_default();
    assert!(
        epoch <= now_ms && now_ms - epoch < 120_000,
        "the first says the clock: {epoch} {now_ms}"
    );
    // The first, the task's and the exit say the clock, one clock: the
    // wall clock at `ms` 0 alike within a few ms.
    let starts: Vec<(&serde_json::Value, u64)> = messages
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            let epoch = m.get("epoch_ms")?.as_u64()?;
            assert!(i == 0 || m["t"] == "task" || m["t"] == "exit", "{m}");
            Some((&m["t"], epoch - m["ms"].as_u64()?))
        })
        .collect();
    let kinds: Vec<&serde_json::Value> = starts.iter().map(|(t, _)| *t).collect();
    assert!(
        kinds.contains(&&serde_json::json!("task")) && kinds.contains(&&serde_json::json!("exit")),
        "{messages:?}"
    );
    assert!(
        starts.iter().all(|(_, at)| at.abs_diff(starts[0].1) <= 5),
        "{starts:?}"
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

/// What the TUI shows of `messages`' lines ([`child_lines`]).
#[derive(Debug, Default)]
struct ChildLines {
    /// Whether any of the CLI's own lines (`cli` messages and frames'
    /// `cli`) is coloured.
    cli_coloured: bool,
    /// The URLs the CLI's own lines link to.
    cli_links: Vec<String>,
    /// The URLs Bazel's console's lines (frames' `lines`) link to.
    bazel_links: Vec<String>,
    /// Every line's text, plain and coloured, the CLI's and Bazel's.
    texts: Vec<String>,
}

/// What the TUI shows of `messages`' lines.
fn child_lines(messages: &[serde_json::Value]) -> ChildLines {
    let urls = |links: &serde_json::Value| -> Vec<String> {
        links
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| l[2].as_str().map(str::to_owned))
            .collect()
    };
    let strings = |v: &serde_json::Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str().map(str::to_owned))
            .collect()
    };
    let mut got = ChildLines::default();
    for m in messages {
        let entries = match m["t"].as_str() {
            Some("cli") => &m["lines"],
            Some("frame") => &m["cli"],
            _ => continue,
        };
        for entry in entries.as_array().into_iter().flatten() {
            let coloured = entry[2].as_str().unwrap_or_default();
            got.cli_coloured |= coloured.contains("\x1b[");
            got.cli_links.extend(urls(&entry[1]));
            got.texts
                .push(entry[0].as_str().unwrap_or_default().to_owned());
            got.texts.push(coloured.to_owned());
        }
        if m["t"] == "frame" {
            for links in m["links"].as_array().into_iter().flatten() {
                got.bazel_links.extend(urls(links));
            }
            got.texts.extend(strings(&m["lines"]));
            got.texts.extend(strings(&m["colours"]));
        }
    }
    got
}

/// The messages of the run in `dir`'s history recorded last, as its
/// `ui.jsonl` keeps them for the TUI to reopen it from.
fn last_ui_log(dir: &std::path::Path) -> Vec<serde_json::Value> {
    let entry = records(dir)
        .into_iter()
        .map(|(entry, _)| entry)
        .max_by_key(|e| e.file_name().map(|n| n.to_owned()))
        .expect("a record");
    std::fs::read_to_string(entry.join("ui.jsonl"))
        .expect("ui.jsonl")
        .lines()
        .map(|l| serde_json::from_str(l).expect("json"))
        .collect()
}

/// A bridged child's lines reach the TUI through pipes but show on its
/// screen, so they are coloured and linked as on a terminal: the CLI's own
/// lines keep their colour, and a path to a file of the workspace is a
/// link, in a line the task prints and in Bazel's console (basil's), in
/// the messages the TUI shows live and in the `ui.jsonl` it reopens the
/// run from. `NO_COLOR` still takes the colour off and leaves the links;
/// on Terminal.app no URL is written beside a link, as the TUI marks and
/// opens links itself.
#[test]
fn a_bridged_childs_lines_keep_their_colour_and_links() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("see src/a.ts:3:4")
    return 0

prints = task(implementation = _impl, summary = "x")
"#,
    );
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::create_dir_all(dir.path().join("src")).expect("src");
    std::fs::write(dir.path().join("src/a.ts"), "x\n").expect("src/a.ts");
    std::fs::write(
        dir.path().join(".aspect/config.axl"),
        format!(
            r#"load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    ctx.traits[BazelTrait].extra_flags.append("--scenario=console_noise")
    ctx.traits[BazelTrait].extra_flags.append("--basil-scratch={}")
"#,
            dir.path().join("basil").display()
        ),
    )
    .expect("config.axl");
    let credentials = dir.path().join("credentials.json");
    let base = [
        ("BAZEL_REAL", common::basil_bin()),
        (
            "ASPECT_CREDENTIALS_FILE",
            credentials.to_str().expect("utf-8"),
        ),
        ("ASPECT_FILE_HYPERLINK_FORMAT", "vscode"),
    ];
    let file = format!(
        "vscode://file{}",
        dir.path()
            .canonicalize()
            .expect("canonical")
            .join("src/a.ts")
            .display()
    );
    let linked = |urls: &[String]| urls.iter().any(|u| u.starts_with(&file));
    for (extra, coloured) in [
        (None, true),
        (Some(("NO_COLOR", "1")), false),
        (Some(("TERM_PROGRAM", "Apple_Terminal")), true),
    ] {
        let env: Vec<(&str, &str)> = base.iter().copied().chain(extra).collect();
        for (args, bazel) in [(&["prints"][..], false), (&["build", "//..."], true)] {
            let (output, live) = bridged_with(dir.path(), args, &env);
            let what = format!("{extra:?} {args:?}");
            assert!(output.status.success(), "{what}: {output:?}\n{live:?}");
            for (how, messages) in [("live", live), ("reopened", last_ui_log(dir.path()))] {
                let got = child_lines(&messages);
                assert_eq!(
                    got.cli_coloured, coloured,
                    "{what} {how}: the CLI's lines coloured: {messages:?}"
                );
                let links = if bazel {
                    &got.bazel_links
                } else {
                    &got.cli_links
                };
                assert!(linked(links), "{what} {how}: linked to {file}: {links:?}");
                assert!(
                    !got.texts.iter().any(|t| t.contains("vscode://")),
                    "{what} {how}: a URL written beside a link: {:?}",
                    got.texts
                );
            }
        }
    }
}

/// A bridged child takes the TUI's screen as its terminal: its stdout takes
/// colour as its stderr does, so a program its task runs is told to colour
/// its output (`FORCE_COLOR`), and its theme reads the background the TUI's
/// terminal said (the offer's `bg`), unknown with none. `COLORFGBG`, which
/// is surer, still decides where it is set.
#[test]
fn a_bridged_child_colours_as_the_tui_screen_does() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("stdout colour: %s" % ctx.std.io.stdout.color)
    print("background: %s" % ctx.std.theme.info()["background"])
    ctx.std.process.command("sh").args(["-c", 'echo "force=$FORCE_COLOR"']).spawn().wait()
    return 0

shows = task(implementation = _impl, summary = "x")
"#,
    );
    // `base_env`'s `COLORFGBG` (a known dark background) emptied, except in
    // the case that sets its own.
    for (bg, colorfgbg, want) in [
        (Some("light"), "", "light"),
        (Some("dark"), "", "dark"),
        (Some("light"), "15;0", "dark"),
        (None, "", "None"),
    ] {
        let mut offer = serde_json::json!({
            "pid": std::process::id(), "fd": 3, "cols": 100, "rows": 30,
        });
        if let Some(bg) = bg {
            offer["bg"] = bg.into();
        }
        let offer = offer.to_string();
        let what = format!("bg {bg:?}, COLORFGBG {colorfgbg:?}");
        let (output, messages) = bridged_with(
            dir.path(),
            &["shows"],
            &[("ASPECT_BRIDGE", &offer), ("COLORFGBG", colorfgbg)],
        );
        assert!(output.status.success(), "{what}: {output:?}\n{messages:?}");
        let lines = cli_texts(&messages);
        for want in [
            "stdout colour: True".to_owned(),
            format!("background: {want}"),
            "force=1".to_owned(),
        ] {
            assert!(lines.contains(&want), "{what}: {want}: {lines:?}");
        }
    }
}

/// Bazel's `ERROR:` lines as a bridged child's frames colour them.
fn error_colours(messages: &[serde_json::Value]) -> Vec<String> {
    messages
        .iter()
        .filter(|m| m["t"] == "frame")
        .flat_map(|m| {
            let lines = m["lines"].as_array().cloned().unwrap_or_default();
            let colours = m["colours"].as_array().cloned().unwrap_or_default();
            lines.into_iter().zip(colours)
        })
        .filter(|(l, _)| l.as_str().is_some_and(|l| l.starts_with("ERROR:")))
        .filter_map(|(_, c)| c.as_str().map(str::to_owned))
        .collect()
}

/// Bazel's output coloured on request (`--color=yes`) where the CLI's
/// stderr takes no colour (`CLICOLOR=0`) is coloured in a bridged child
/// for the background the TUI's terminal said (the offer's `bg`), as a
/// known light `COLORFGBG` colours it, not as an unknown one does.
#[test]
fn colour_on_request_in_a_bridged_child_takes_the_tuis_background() {
    let dir = with_task("");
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
    let colours = |bg: Option<&str>, colorfgbg: &str| -> Vec<String> {
        let mut offer = serde_json::json!({
            "pid": std::process::id(), "fd": 3, "cols": 100, "rows": 30,
        });
        if let Some(bg) = bg {
            offer["bg"] = bg.into();
        }
        let offer = offer.to_string();
        let (_, messages) = bridged_with(
            dir.path(),
            &["build", "//pkg:all", "--color=yes"],
            &[
                ("BAZEL_REAL", common::basil_bin()),
                (
                    "ASPECT_CREDENTIALS_FILE",
                    credentials.to_str().expect("utf-8"),
                ),
                ("ASPECT_BRIDGE", &offer),
                ("CLICOLOR", "0"),
                ("COLORFGBG", colorfgbg),
            ],
        );
        let got = error_colours(&messages);
        assert!(
            !got.is_empty() && got.iter().all(|c| c.contains("\x1b[")),
            "bg {bg:?}, COLORFGBG {colorfgbg:?}: coloured ERROR lines: {got:?}\n{messages:?}"
        );
        got
    };
    let learnt = colours(Some("light"), "");
    // Bazel's own `ERROR:` in aspect-light's `error` role at 256 colours
    // (`base_env`'s `TERM`); `ERROR: broken`, an action's output, keeps its own.
    let own: Vec<&String> = learnt
        .iter()
        .filter(|c| c.contains("Executing genrule") || c.contains("did NOT complete"))
        .collect();
    assert!(
        own.len() == 2 && own.iter().all(|c| c.starts_with("\x1b[1;38;5;161mERROR: ")),
        "aspect-light's error colour: {learnt:?}"
    );
    assert!(
        learnt
            .iter()
            .any(|c| c.starts_with("\x1b[1;31mERROR: ") && c.ends_with("broken")),
        "the action's own colour: {learnt:?}"
    );
    assert_eq!(learnt, colours(None, "0;15"), "as a known light background");
    assert_ne!(learnt, colours(None, ""), "not as an unknown one");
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

outer = task(implementation = _impl, summary = "x")

def _plain(ctx):
    print("plain err")
    return 0 if ctx.std.bridge == None else 1

plain = task(implementation = _plain, summary = "x")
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

needs = task(implementation = _impl, summary = "x", display = "terminal")
"#,
    );
    let (output, messages) = bridged(dir.path(), &["needs"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let kinds: Vec<&serde_json::Value> = messages.iter().map(|m| &m["t"]).collect();
    assert_eq!(kinds, [&serde_json::json!("terminal")], "{messages:?}");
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

sleeper = task(implementation = _impl, summary = "x")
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
    // Under load the backstop may end it before its closing line is
    // printed: how it ended is what counts.
    let exit = exit.unwrap_or_else(|| panic!("no exit: {messages}"));
    assert!(exit["closing_line_printed"].is_boolean(), "{messages}");
    assert_eq!(
        (&exit["code"], &exit["cancelled"]),
        (&serde_json::json!(130), &serde_json::json!(true)),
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

slow_stop = task(implementation = _impl, summary = "x")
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

/// Start `aspect sleeper` in `dir` offered a bridge by a shell that has exited by the time it starts: named, not its
/// parent, and no process. SIGINT inherited ignored with `ignored`, as a
/// non-interactive shell's `&` job has it. The pid it runs as.
fn orphaned_bridged_child(dir: &std::path::Path, ignored: bool) -> i32 {
    // The child execs the CLI only once the shell that named itself has
    // exited.
    let script = format!(
        r#"{}export ASPECT_BRIDGE="{{\"pid\": $$, \"fd\": 3, \"cols\": 100, \"rows\": 30}}"; sh -c 'sleep 0.5; exec "$0" sleeper' "$0" > out.txt 2>&1 & echo $!"#,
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
        let pid = orphaned_bridged_child(dir.path(), ignored);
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

t = task(implementation = _impl, summary = "x")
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
    let (master, slave) = foreground_job::open_pty();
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

needs = task(implementation = _impl, summary = "x", display = "terminal")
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

t = task(implementation = _impl, summary = "x")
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

/// The user's `console.tui` set to `auto` leaves a task that keeps no history,
/// and a run whose output is a program's (`--output=json`), to run
/// plainly, saying nothing, and once only. `--tui` typed with
/// `--output=json` says why it is ignored.
#[test]
fn tui_auto_leaves_runs_it_cannot_show() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("ran plainly")
    path = ctx.std.env.current_dir() + "/ran.txt"
    ctx.std.fs.write(path, (ctx.std.fs.read_to_string(path) if ctx.std.fs.exists(path) else "") + "ran\n")
    return 0

unkept = task(implementation = _impl, summary = "x", keep_history = False)
t = task(implementation = _impl, summary = "x", args = {"output": args.string(default = "text")})
"#,
    );
    std::fs::write(
        dir.path().join("home/.aspect/config.json"),
        r#"{"settings": {"console": {"tui": "auto"}}}"#,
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

hand = task(implementation = _impl, summary = "x", args = {"fail": args.boolean()})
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
/// user's `console.tui`, saying nothing of the TUI; where `--tui` meets a
/// terminal the TUI cannot take, after saying why; and a bare `aspect` on
/// a terminal that cannot take it, or with a task file that did not load,
/// after a line saying why, but off a terminal, where it says nothing.
#[test]
fn a_bare_aspect_prints_the_help_where_tui_does_not_open() {
    let dir = scratch(true, |_| {});
    let (out, _) = on_a_pty(dir.path(), &["--tui=false"], (100, 30), &[]);
    assert!(out.contains("programmable task runner"), "{out}");
    assert!(!out.contains("\x1b[?1049h"), "{out}");
    assert!(!out.contains("did not open"), "{out}");
    for (size, env, why) in [
        (
            (100, 30),
            &[("TERM", Some("dumb"))][..],
            "the TUI did not open: TERM is dumb",
        ),
        (
            (39, 30),
            &[],
            "the TUI did not open: the terminal is 39x30, under 40x12",
        ),
    ] {
        let (out, _) = on_a_pty(dir.path(), &[], size, env);
        let (said, help) = (out.find(why), out.find("programmable task runner"));
        assert!(
            said.is_some() && help.is_some() && said < help,
            "{env:?}: the reason, then the help: {out}"
        );
        assert_eq!(out.matches("did not open").count(), 1, "{out}");
    }
    let piped = cli(dir.path()).output().expect("aspect");
    let said = String::from_utf8_lossy(&piped.stderr);
    assert!(!said.contains("did not open"), "{said}");
    let broken = with_task("def _impl(ctx:\n");
    let (out, _) = on_a_pty(broken.path(), &[], (100, 30), &[]);
    assert!(
        out.contains("the TUI did not open: a task or config file did not load"),
        "{out}"
    );
    assert!(out.contains("programmable task runner"), "{out}");
    std::fs::write(
        dir.path().join("home/.aspect/config.json"),
        r#"{"settings": {"console": {"tui": "auto"}}}"#,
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

tui = task(implementation = _impl, summary = "The repository's own.")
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
/// shell child of its own whose SIGINT trap writes `int.mark`), then exits
/// 1; `slow_stop` takes 7s to stop once asked; `many` prints 60 lines;
/// `gated` waits for a `gate` file in its folder, removes it, then prints
/// 30 lines; `term` needs the terminal, takes a `--note` it ignores, and
/// prints what it ran with.
///
/// `waits` and `slow_stop` print `waiting for a stop` only once their
/// child has set its traps and written its pid (`waits.pid`, `slow.pid`)
/// through a temp file and a rename: a stop sent sooner could end the
/// child before its traps are set.
const DRIVEN: &str = r#"
load("@std//time.axl", "sleep")

# A shell's pid, written to the file "$0" names through a rename; goes
# after the shell's traps.
_WRITE_PID = "echo $$ > \"$0.tmp\"; mv \"$0.tmp\" \"$0\"; "

def _await_file(ctx, path):
    for _ in range(3000):
        if ctx.std.fs.exists(path):
            return
        sleep(20)
    fail("%s never written" % path)

def _lines(ctx):
    for i in range(3):
        print("line %d of the run" % i)
    return int(ctx.args.code)

lines = task(implementation = _lines, summary = "x", args = {"code": args.string(default = "0")})

def _waits(ctx):
    here = ctx.std.env.current_dir()
    script = 'trap "echo trapped > %s/int.mark; exit 0" INT; ' % here + _WRITE_PID + "while :; do sleep 0.1; done"
    child = ctx.std.process.command("sh").args(["-c", script, here + "/waits.pid"]).spawn()
    _await_file(ctx, here + "/waits.pid")
    print("waiting for a stop")
    child.wait()
    return 1

waits = task(implementation = _waits, summary = "x")

def _slow_stop(ctx):
    # Asked to stop, it goes on until its body is ended (5s, with a child
    # alive that stops for no signal), then its defer takes 2s more: 7s.
    ctx.defer(sleep, 2000)
    pid_file = ctx.std.env.current_dir() + "/slow.pid"
    script = "trap '' INT TERM; " + _WRITE_PID + "exec sleep 8"
    ctx.std.process.command("sh").args(["-c", script, pid_file]).spawn(cancellation = ctx.cancellation.new())
    _await_file(ctx, pid_file)
    print("waiting for a stop")
    for _ in range(600):
        sleep(100)
    return 1

slow_stop = task(implementation = _slow_stop, summary = "x")

def _many(ctx):
    for i in range(60):
        print("row %d of many" % i)
    return 0

many = task(implementation = _many, summary = "x")

def _gated(ctx):
    here = ctx.std.env.current_dir()
    print("waiting for the gate")
    for _ in range(1200):
        if ctx.std.fs.exists(here + "/gate"):
            break
        sleep(50)
    ctx.std.fs.remove_file(here + "/gate")
    for i in range(30):
        print("past the gate %d" % i)
    return 0

gated = task(implementation = _gated, summary = "x")

def _term(ctx):
    print("term ran with stdin a tty: %s" % ctx.std.io.stdin.is_tty)
    print("term mark kept: %s" % (ctx.std.env.var("ASPECT_TUI_DISPLAY") != None))
    return 4

term = task(implementation = _term, summary = "x", display = "terminal", args = {"note": args.string(default = "")})
"#;

/// How much longer than its own figure a session waits: a CI runner under
/// load starts each CLI far slower than a laptop.
const SLOW: u64 = 4;

/// What a terminal shows of what the TUI wrote: read through a terminal
/// emulator (`vt100`), shown only once a frame drawn as a synchronized
/// update (between `ESC[?2026h` and `ESC[?2026l`) is whole, as a terminal
/// that knows them shows it; outside one, as it comes.
struct Shown {
    parser: vt100::Parser,
    /// The screen as last shown.
    shown: String,
    /// Inside a synchronized update.
    in_frame: bool,
    /// The start of a mode 2026 sequence a read cut short.
    held: Vec<u8>,
}

impl Shown {
    /// `ESC[?2026`, then `h` to begin a synchronized update or `l` to end it.
    const SYNC: &[u8] = b"\x1b[?2026";

    fn new(rows: u16, cols: u16) -> Shown {
        Shown {
            parser: vt100::Parser::new(rows, cols, 0),
            shown: String::new(),
            in_frame: false,
            held: vec![],
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        let mut rest = std::mem::take(&mut self.held);
        rest.extend_from_slice(bytes);
        let mut at = 0;
        loop {
            let found = rest[at..]
                .windows(Self::SYNC.len())
                .position(|w| w == Self::SYNC)
                .map(|p| at + p);
            match found {
                Some(begin) if begin + Self::SYNC.len() < rest.len() => {
                    let end = begin + Self::SYNC.len() + 1;
                    self.parser.process(&rest[at..end]);
                    match rest[end - 1] {
                        // What came before the frame shows until it ends.
                        b'h' if !self.in_frame => {
                            self.in_frame = true;
                            self.shown = self.parser.screen().contents();
                        }
                        b'l' => {
                            self.in_frame = false;
                            self.shown = self.parser.screen().contents();
                        }
                        _ => {}
                    }
                    at = end;
                }
                Some(begin) => {
                    self.parser.process(&rest[at..begin]);
                    self.held = rest[begin..].to_vec();
                    break;
                }
                None => {
                    // A tail that may begin the sequence waits for the
                    // next read.
                    let tail = &rest[at..];
                    let keep = (1..Self::SYNC.len().min(tail.len() + 1))
                        .rev()
                        .find(|&k| Self::SYNC.starts_with(&tail[tail.len() - k..]))
                        .unwrap_or(0);
                    self.parser.process(&tail[..tail.len() - keep]);
                    self.held = tail[tail.len() - keep..].to_vec();
                    break;
                }
            }
        }
        if !self.in_frame {
            self.shown = self.parser.screen().contents();
        }
    }
}

/// A frame drawn as a synchronized update shows once whole, however the
/// reads cut it (its end's own sequence among them); text outside one
/// shows as it comes.
#[test]
fn a_synchronized_frame_shows_once_whole() {
    let mut shown = Shown::new(3, 20);
    shown.feed(b"plain");
    assert_eq!(shown.shown.trim_end(), "plain");
    shown.feed(b"\x1b[?2026h\x1b[H\x1b[2Jhalf");
    assert_eq!(shown.shown.trim_end(), "plain", "mid-frame");
    shown.feed(b" whole\x1b[?20");
    assert_eq!(shown.shown.trim_end(), "plain", "its end cut short");
    shown.feed(b"26l");
    assert_eq!(shown.shown.trim_end(), "half whole");
    shown.feed(b"\x1b[?2026h more\x1b[?2026l after\x1b[?2026h unseen");
    assert_eq!(
        shown.shown.trim_end(),
        "half whole more after",
        "the last whole frame"
    );
}

/// The TUI on a pseudo-terminal of its own, driven key by key: the screen
/// as a person sees it ([`Shown`]).
struct Session {
    /// One session at a time: each runs the TUI, a child CLI and their
    /// builtins at once, which a loaded machine does slowly.
    _alone: std::sync::MutexGuard<'static, ()>,
    child: std::process::Child,
    master: Option<std::fs::File>,
    closing: std::sync::Arc<std::sync::atomic::AtomicBool>,
    screen: std::sync::Arc<std::sync::Mutex<Shown>>,
    raw: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    reader: Option<std::thread::JoinHandle<()>>,
}

impl Session {
    /// `aspect <args>` in `dir` on a 120x30 terminal, `env` on top of the
    /// base environment.
    fn start(dir: &std::path::Path, args: &[&str], env: &[(&str, &str)]) -> Session {
        Self::start_as(dir, args, env, false, false)
    }

    /// [`Session::start`] on a terminal that answers each background query
    /// (OSC 11) at once, dark.
    fn start_answering(dir: &std::path::Path, args: &[&str], env: &[(&str, &str)]) -> Session {
        Self::start_as(dir, args, env, false, true)
    }

    /// [`Session::start`] as a shell's foreground job
    /// ([`foreground_job`]), for a test that lends the terminal: a stop
    /// of the CLI (SIGTTOU) fails it. Its pid is the stub shell's, its
    /// exit the CLI's.
    fn start_job(dir: &std::path::Path, args: &[&str], env: &[(&str, &str)]) -> Session {
        Self::start_as(dir, args, env, true, false)
    }

    fn start_as(
        dir: &std::path::Path,
        args: &[&str],
        env: &[(&str, &str)],
        job: bool,
        answers: bool,
    ) -> Session {
        static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let alone = ALONE.lock().unwrap_or_else(|p| p.into_inner());
        let (master, slave) = foreground_job::open_pty();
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
        // A person's terminal: UTF-8, whatever locale the test itself runs
        // under (none under Bazel).
        cmd.args(args)
            .env("TERM", "xterm-256color")
            .env("LANG", "C.UTF-8")
            .stdin(Stdio::from(slave.try_clone().expect("dup")))
            .stdout(Stdio::from(slave.try_clone().expect("dup")))
            .stderr(Stdio::from(slave.try_clone().expect("dup")));
        for (name, value) in env {
            cmd.env(name, value);
        }
        if job {
            foreground_job::run_as_foreground_job(&mut cmd, tty);
        } else {
            // SAFETY: setsid and ioctl are async-signal-safe.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::setsid() < 0 || libc::ioctl(tty, libc::TIOCSCTTY as _, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let child = cmd.spawn().expect("spawn");
        drop(cmd);
        drop(slave);
        let master = std::fs::File::from(master);
        let shown = std::sync::Arc::new(std::sync::Mutex::new(Shown::new(30, 120)));
        let raw = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut screen = master.try_clone().expect("dup master");
        let mut answerer = master.try_clone().expect("dup master");
        let (p, r) = (shown.clone(), raw.clone());
        let closing = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = closing.clone();
        let reader = std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            let mut answered = 0;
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
                        p.lock().unwrap().feed(&buf[..n]);
                        let mut raw = r.lock().unwrap();
                        raw.extend_from_slice(&buf[..n]);
                        if answers {
                            let asked = raw.windows(6).filter(|w| w == b"\x1b]11;?").count();
                            while answered < asked {
                                answered += 1;
                                use std::io::Write;
                                let _ = answerer
                                    .write_all(b"\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\\x1b[?62;22c");
                            }
                        }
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
            screen: shown,
            raw,
            reader: Some(reader),
        }
    }

    fn screen(&self) -> String {
        self.screen.lock().unwrap().shown.clone()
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

    /// The screen once it has stopped changing (the same for 300 ms),
    /// within `secs`.
    fn settled(&self, secs: u64) -> String {
        let deadline = Instant::now() + Duration::from_secs(secs * SLOW);
        let mut last = self.screen();
        let mut since = Instant::now();
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            let now = self.screen();
            if now != last {
                last = now;
                since = Instant::now();
            } else if since.elapsed() >= Duration::from_millis(300) {
                return last;
            }
        }
        panic!("the screen never settled:\n{last}");
    }

    /// Wait up to `secs` for the screen to no longer show `gone`.
    fn wait_gone(&self, gone: &str, secs: u64) {
        let deadline = Instant::now() + Duration::from_secs(secs * SLOW);
        while Instant::now() < deadline {
            if !self.screen().contains(gone) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("{gone:?} never went:\n{}", self.screen());
    }

    /// Wait up to `secs` for the screen to show `want` `n` times or more.
    fn wait_for_count(&self, want: &str, n: usize, secs: u64) {
        let deadline = Instant::now() + Duration::from_secs(secs * SLOW);
        while Instant::now() < deadline {
            if self.screen().matches(want).count() >= n {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("{want:?} never showed {n} times:\n{}", self.screen());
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

    /// Leave with Ctrl+C twice, the second within the TUI's window after
    /// the first (`^C again to exit`): under load a second press can land
    /// after the window, where it only asks again, so press again until the
    /// TUI exits, within `secs`.
    fn ctrl_c_twice(&mut self, secs: u64) {
        let deadline = Instant::now() + Duration::from_secs(secs * SLOW);
        while Instant::now() < deadline {
            self.keys("\x03");
            self.wait_for("^C again to exit", 5);
            self.keys("\x03");
            let pressed = Instant::now();
            while pressed.elapsed() < Duration::from_secs(3) {
                if self.child.try_wait().expect("try_wait").is_some() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            // Still here: the second press came after the window; once its
            // note is gone, start again.
            while self.screen().contains("^C again to exit") && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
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
    /// Resize the terminal to `cols` by `rows`, as a person resizing its
    /// window does: the pty's size set (`TIOCSWINSZ`), which signals the
    /// terminal's foreground group (`SIGWINCH`), the emulator resized too.
    fn resize(&mut self, cols: u16, rows: u16) {
        let winsize = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let master = self.master.as_ref().expect("the terminal").as_raw_fd();
        self.screen.lock().unwrap().parser.set_size(rows, cols);
        // SAFETY: TIOCSWINSZ from a live winsize, on our pty.
        assert_eq!(
            unsafe { libc::ioctl(master, libc::TIOCSWINSZ as _, &winsize) },
            0
        );
        // The TUI's own, should the pty not signal its group.
        self.signal(libc::SIGWINCH);
        std::thread::sleep(Duration::from_millis(300));
    }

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

/// A bare `aspect` on a person's terminal opens the TUI's pane on
/// the alternate screen at once, the title bar at its top and the prompt
/// in its box at its foot, whatever the user's `console.tui`; Ctrl+D
/// leaves with 0, as does Ctrl+C twice at an empty prompt, the main
/// screen given back last.
#[test]
fn a_bare_aspect_opens_tui() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    // The keys as this machine's keyboard names them: Fn with the arrows
    // on a Mac.
    let page = if cfg!(target_os = "macos") {
        "fn↑↓"
    } else {
        "PgUp PgDn"
    };
    s.wait_for(
        &format!("← history · ⌥↑ runs · ^R search · {page} scroll · ? keys"),
        5,
    );
    let first_row = s.screen().lines().next().unwrap_or("").to_owned();
    // The title bar: ` aspect` at the left, its version at the right.
    assert!(
        first_row.starts_with(" aspect ")
            && first_row
                .trim_end()
                .rsplit(' ')
                .next()
                .is_some_and(|v| v.starts_with('v')),
        "{}",
        s.screen()
    );
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
    let (on, off) = (written.find("\x1b[?1049h"), written.rfind("\x1b[?1049l"));
    let version = first_row.trim_end().rsplit(' ').next().unwrap_or("v");
    assert!(
        on.is_some_and(|on| written.find(version).is_some_and(|bar| on < bar)),
        "the alternate screen before the title bar: {written:?}"
    );
    assert!(off > on, "the main screen given back: {written:?}");

    for mode in ["off", "auto"] {
        std::fs::write(
            dir.path().join("home/.aspect/config.json"),
            format!(r#"{{"settings": {{"console": {{"tui": "{mode}"}}}}}}"#),
        )
        .expect("config.json");
        let mut s = Session::start(dir.path(), &[], &[]);
        s.wait_for("│ ⬢ aspect", 30);
        s.ctrl_c_twice(30);
        let (code, _) = s.exit(30);
        assert_eq!(code, Some(0), "{mode}");
    }
}

/// On a terminal known to answer that sets no `COLORFGBG`, a session asks
/// the terminal its background once. A command the TUI opens for (`--tui`,
/// or the user's `console.tui` set to `auto`) asks as a plain run does,
/// before the TUI takes the screen, and the TUI reads that answer rather
/// than asking again; a bare `aspect` leaves it to the TUI, which asks once
/// it has the screen.
#[test]
fn the_tui_asks_the_terminal_its_background_once() {
    let dir = with_task(DRIVEN);
    let config = dir.path().join("home/.aspect/config.json");
    for (args, mode, before_the_screen) in [
        (&["--tui", "lines", "--code=3"][..], "off", true),
        (&["lines", "--code=3"][..], "auto", true),
        (&[][..], "off", false),
    ] {
        std::fs::write(
            &config,
            format!(r#"{{"settings": {{"console": {{"tui": "{mode}"}}}}}}"#),
        )
        .expect("config.json");
        let env = [("TERM_PROGRAM", "iTerm.app"), ("COLORFGBG", "")];
        let mut s = Session::start_answering(dir.path(), args, &env);
        let code = if args.is_empty() {
            s.wait_for("│ ⬢ aspect", 30);
            0
        } else {
            s.wait_for("Failed lines task (exit 3)", 30);
            wait_for_prompt(&s, "", 30);
            3
        };
        s.keys("\x04");
        let (exit, written) = s.exit(30);
        assert_eq!(exit, Some(code), "{args:?}: {written}");
        assert_eq!(
            written.matches("\x1b]11;?").count(),
            1,
            "{args:?} under {mode:?}: {written:?}"
        );
        let (asked, screen) = (written.find("\x1b]11;?"), written.find("\x1b[?1049h"));
        assert_eq!(
            asked < screen,
            before_the_screen,
            "{args:?} under {mode:?}: asked at {asked:?}, the screen taken at {screen:?}"
        );
    }
}

/// What a TUI wrote to the main screen once it gave the terminal back: its
/// exit recap, colours left out.
fn recap(written: &str) -> String {
    without_sgr(written.rsplit("\x1b[?1049l").next().unwrap_or(""))
}

/// `--tui`, before the task or after it, opens the TUI with the command
/// running in the pane, as does a command alone under `console.tui` set to
/// `auto`, in the user's `config.json` or the repository's; a small task
/// stays there (no run view). Once it ended, Ctrl+D leaves with that run's
/// code, its command and how it ended written to the scrollback. After
/// `--` it is the task's own argument. A command alone runs plainly by
/// default (`"off"`), under `"auto"` with `--tui=false`, and under the
/// repository's `"auto"` with the user's `"off"`, which wins.
#[test]
fn tui_runs_the_command_and_exits_with_its_code() {
    let dir = with_task(DRIVEN);
    let config = dir.path().join("home/.aspect/config.json");
    let repo_config = dir.path().join(".aspect/config.json");
    let tui = |mode: &str| format!(r#"{{"settings": {{"console": {{"tui": "{mode}"}}}}}}"#);
    for (args, mode, repo_mode) in [
        (&["lines", "--code=3", "--tui"][..], "off", None),
        (&["--tui", "lines", "--code=3"][..], "off", None),
        (&["lines", "--code=3"][..], "auto", None),
        (&["lines", "--code=3"][..], "unset", Some("auto")),
    ] {
        let user = if mode == "unset" {
            "{}".to_owned()
        } else {
            tui(mode)
        };
        std::fs::write(&config, user).expect("config.json");
        match repo_mode {
            Some(repo_mode) => std::fs::write(&repo_config, tui(repo_mode)).expect("config.json"),
            None => {
                let _ = std::fs::remove_file(&repo_config);
            }
        }
        let mut s = Session::start(dir.path(), args, &[]);
        s.wait_for("line 2 of the run", 30);
        s.wait_for("Failed lines task (exit 3)", 30);
        wait_for_prompt(&s, "", 30);
        let screen = s.screen();
        assert!(
            screen.contains("│ ⬢ aspect") && !screen.contains("─ Output"),
            "in the pane: {screen}"
        );
        s.keys("\x04");
        let (code, written) = s.exit(30);
        assert_eq!(code, Some(3), "{args:?}: {written}");
        assert!(
            written.contains("\x1b[?1049h"),
            "{args:?} under {mode:?}: the alternate screen taken: {written:?}"
        );
        let after = recap(&written);
        assert!(after.contains("aspect lines --code=3"), "{after:?}");
        assert!(after.contains("└ ✗ exit 3 · "), "{after:?}");
    }
    let (out, code) = on_a_pty(
        dir.path(),
        &["lines", "--code=0", "--", "--tui"],
        (100, 30),
        &[],
    );
    assert!(!out.contains("\x1b[?1049h"), "after --, no screen: {out}");
    assert_ne!(code, Some(0), "an argument the task does not take: {out}");
    for (args, mode, repo_mode) in [
        (&["lines", "--code=0"][..], "off", None),
        (&["lines", "--code=0", "--tui=false"][..], "auto", None),
        (&["lines", "--code=0"][..], "off", Some("auto")),
    ] {
        std::fs::write(&config, tui(mode)).expect("config.json");
        match repo_mode {
            Some(repo_mode) => std::fs::write(&repo_config, tui(repo_mode)).expect("config.json"),
            None => {
                let _ = std::fs::remove_file(&repo_config);
            }
        }
        let (out, code) = on_a_pty(dir.path(), args, (100, 30), &[]);
        assert!(!out.contains("\x1b[?1049h"), "{args:?} {mode}: {out}");
        assert_eq!(code, Some(0), "{args:?} {mode}: {out}");
    }
    assert_eq!(outcomes(dir.path()).len(), 7, "one record a run");
}

/// Ctrl+C with a run going, in the pane or in the run's view (Enter on
/// the empty prompt), reaches the run's whole process group, as a
/// terminal's would: the shell the run started gets the SIGINT itself (its
/// trap marks it), rather than the run's own stop after a SIGINT to the
/// run alone; the run reads cancelled, and Ctrl+D (from the pane, Esc
/// back from the view) leaves with its code.
#[test]
fn ctrl_c_stops_the_run_going() {
    for in_view in [false, true] {
        let dir = with_task(DRIVEN);
        let mut s = Session::start(dir.path(), &["waits", "--tui"], &[]);
        s.wait_for("waiting for a stop", 30);
        let pid: i32 = std::fs::read_to_string(dir.path().join("waits.pid"))
            .expect("waits.pid")
            .trim()
            .parse()
            .expect("pid");
        if in_view {
            s.keys("\r");
            s.wait_for("─ Output", 10);
        }
        s.keys("\x03");
        s.wait_for("Cancelled waits task", 30);
        gone_within(pid, 10, "the run's shell");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("int.mark")).unwrap_or_default(),
            "trapped\n",
            "in view {in_view}: the run's shell got the SIGINT"
        );
        if in_view {
            s.keys("\x1b");
        }
        wait_for_prompt(&s, "", 30);
        s.keys("\x04");
        let (code, written) = s.exit(30);
        assert_eq!(code, Some(1), "in view {in_view}: {written}");
        assert!(recap(&written).contains("└ ■ cancelled"), "{written}");
        assert_eq!(outcomes(dir.path()), ["cancelled"]);
    }
}

/// `q` or Esc in the view of the run going (Enter on the empty prompt)
/// goes back to the pane at once, asking nothing: the run goes on, its
/// block's live line (`▶`) saying so, and Enter opens its view again;
/// Ctrl+C at the pane stops it, and Ctrl+D then leaves with its code.
#[test]
fn q_and_esc_leave_a_run_going_on_in_the_pane() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &["waits", "--tui"], &[]);
    s.wait_for("waiting for a stop", 30);
    for leaver in ["\x1b", "q"] {
        s.keys("\r");
        s.wait_for("─ Output", 10);
        // Each key apart: an Esc read with the key after it is Alt+ it.
        s.keys(leaver);
        s.wait_for("│ ⬢ aspect", 10);
        assert!(!s.screen().contains("y/N"), "{}", s.screen());
        assert_eq!(outcomes(dir.path()), ["running"], "kept going");
    }
    s.keys("\x03");
    wait_for_prompt(&s, "", 30);
    assert_eq!(outcomes(dir.path()), ["cancelled"]);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(1), "{written}");
}

/// Told to stop (SIGTERM, a hangup), the TUI asks its run to stop once,
/// waits for it and exits with the signal's code, or opened for that run
/// (`--tui`), with the run's, which ends as a plain run told so does;
/// killed outright, its run stops itself.
#[test]
fn tui_told_to_stop_stops_its_run() {
    for (signal, want) in [(libc::SIGTERM, 143), (libc::SIGHUP, 143)] {
        let dir = with_task(DRIVEN);
        let mut s = Session::start(dir.path(), &[], &[]);
        s.wait_for("│ ⬢ aspect", 30);
        s.keys("waits\r");
        s.wait_for("waiting for a stop", 30);
        s.signal(signal);
        let (code, written) = s.exit(30);
        assert_eq!(code, Some(want), "signal {signal}: {written}");
        assert_eq!(outcomes(dir.path()), ["cancelled"], "signal {signal}");
    }
    // Opened for the run, SIGTERM ends the TUI as it ends a plain run of
    // the same task: the run is passed SIGTERM, not SIGINT.
    let dir = with_task(DRIVEN);
    let plain = Session::start(dir.path(), &["waits", "--tui=false"], &[]);
    plain.wait_for("waiting for a stop", 30);
    plain.signal(libc::SIGTERM);
    let (plain_code, _) = plain.exit(30);
    let dir = with_task(DRIVEN);
    let s = Session::start(dir.path(), &["waits", "--tui"], &[]);
    s.wait_for("waiting for a stop", 30);
    s.signal(libc::SIGTERM);
    let (code, written) = s.exit(30);
    assert_eq!(code, plain_code, "as a plain run: {written}");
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
    let pid: i32 = std::fs::read_to_string(dir.path().join("waits.pid"))
        .expect("waits.pid")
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
/// ending itself or killing the run: the run, passed SIGTERM, ends as a
/// plain run told so does (its one `ERROR: terminated`), its record
/// cancelled, and the TUI exits 143 with no error of its own.
#[test]
fn tui_waits_for_a_run_slow_to_stop() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("slow-stop\r");
    s.wait_for("waiting for a stop", 30);
    let _cleanup = common::KillIfRunning {
        pid: std::fs::read_to_string(dir.path().join("slow.pid"))
            .expect("slow.pid")
            .trim()
            .parse()
            .expect("pid"),
        command: "sleep 8",
    };
    let asked = Instant::now();
    s.signal(libc::SIGTERM);
    let (code, written) = s.exit(30);
    assert!(
        asked.elapsed() >= Duration::from_secs(6),
        "The TUI left before its run stopped: {written}"
    );
    assert_eq!(code, Some(143), "{written}");
    let shown = without_sgr(&written);
    assert!(shown.matches("ERROR: terminated").count() <= 1, "{shown}");
    assert!(!shown.contains("killed"), "{shown}");
    assert_eq!(outcomes(dir.path()), ["cancelled"]);
}

/// A task that needs the terminal (`display = "terminal"`), typed at the
/// prompt, gets it: the TUI gives the screen up, the task runs on the
/// main screen with the terminal as its stdin, and the TUI takes the
/// screen back, the task's block closed with how it ended (`└ ✗ exit 4`),
/// one record of it, which says it was shown on the terminal (`display:
/// "terminal"`), the TUI's mark of it gone from the task's environment;
/// the TUI itself goes on, and leaves with 0.
#[test]
fn a_terminal_task_typed_runs_with_the_terminal_and_comes_back() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start_job(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("term\r");
    s.wait_for("└ ✗ exit 4", 30);
    wait_for_prompt(&s, "", 30);
    s.wait_for("│ ⬢ aspect", 5);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
    let ran = written
        .find("term ran with stdin a tty: True")
        .unwrap_or_else(|| panic!("{written:?}"));
    let (before, after) = written.split_at(ran);
    assert!(
        before.rfind("\x1b[?1049l") > before.rfind("\x1b[?1049h"),
        "on the main screen: {written:?}"
    );
    assert!(
        after.contains("\x1b[?1049h"),
        "the screen taken back: {written:?}"
    );
    let left = recap(&written);
    assert!(
        left.contains("aspect term") && left.contains("└ ✗ exit 4"),
        "{left:?}"
    );
    assert!(written.contains("term mark kept: False"), "{written:?}");
    let records = records(dir.path());
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].1["display"], "terminal", "{}", records[0].1);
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

/// The times of every CLI line `messages` carry, in order: each line's
/// text and the `ms` its message's `times` runs give it.
fn timed_cli_lines(messages: &[serde_json::Value]) -> Vec<(String, u64)> {
    let mut timed = vec![];
    for m in messages.iter().filter(|m| m["t"] == "cli") {
        let lines = m["lines"].as_array().expect("lines");
        let mut times = vec![];
        for run in m["times"].as_array().expect("times") {
            let (ms, n) = (
                run[0].as_u64().expect("ms"),
                run[1].as_u64().expect("count"),
            );
            times.extend(std::iter::repeat_n(ms, n as usize));
        }
        assert_eq!(times.len(), lines.len(), "{m}");
        for (line, ms) in lines.iter().zip(times) {
            timed.push((line[0].as_str().unwrap_or_default().to_owned(), ms));
        }
    }
    timed
}

/// A pre-task hook that blocks (prints, waits, prints) runs after the
/// task's start: the runtime sends `task` and the echo before any hook,
/// so they come first, the hook's lines are timed after the task's start,
/// no time goes back, and the task's last line, timed from the task's
/// start, covers the hook's wait too, as the closing line counts it.
#[test]
fn a_blocking_pre_task_hook_is_timed_from_the_tasks_start() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    print("task line 1")
    sleep(1000)
    print("task line 2")
    return 0

hooked = task(implementation = _impl, summary = "x")
"#,
    );
    std::fs::write(
        dir.path().join(".aspect/config.axl"),
        r#"load("@std//time.axl", "sleep")

def _pre(ctx):
    print("hook line 1")
    sleep(1200)
    print("hook line 2")

def config(ctx: ConfigContext):
    ctx.hooks.pre_task(_pre)
"#,
    )
    .expect("config.axl");
    let (output, messages) = bridged(dir.path(), &["hooked"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}\n{messages:?}");
    let at = |t: &str| messages.iter().position(|m| m["t"] == t);
    let (task_at, echo_at, cli_at) = (at("task"), at("echo"), at("cli"));
    assert!(
        task_at.is_some() && task_at < echo_at && echo_at < cli_at,
        "task, then echo, before any line: {messages:?}"
    );
    let task_ms = messages[task_at.unwrap()]["ms"].as_u64().expect("ms");
    let timed = timed_cli_lines(&messages);
    let time_of = |prefix: &str| -> (String, u64) {
        timed
            .iter()
            .find(|(l, _)| l.starts_with(prefix))
            .cloned()
            .unwrap_or_else(|| panic!("{prefix:?}: {timed:?}"))
    };
    let times: Vec<u64> = timed.iter().map(|(_, ms)| *ms).collect();
    assert!(times.is_sorted(), "never back: {timed:?}");
    assert!(time_of("hook line 1").1 >= task_ms, "{task_ms} {timed:?}");
    let last = time_of("task line 2").1;
    assert!(
        last - task_ms >= 2100,
        "the hook's wait counted: {task_ms} {timed:?}"
    );
    // The closing line's duration, as the time since the task's start its
    // own line shows.
    let (closing, closing_ms) = time_of("✓ Passed hooked task in ");
    let said: f64 = closing
        .rsplit(' ')
        .next()
        .and_then(|d| d.strip_suffix('s'))
        .and_then(|d| d.parse().ok())
        .unwrap_or_else(|| panic!("{closing:?}"));
    let shown = (closing_ms - task_ms) as f64 / 1000.0;
    assert!(
        (said - shown).abs() < 0.2,
        "{closing:?} against {shown}s since the task's start"
    );
}

/// A task busy in its own code sends its lines late, all at once, yet each
/// line carries when it was written (its message's `times`, runs of `[ms,
/// count]`): lines a second of work apart are a second apart.
#[test]
fn a_busy_tasks_lines_keep_when_they_were_written() {
    let dir = with_task(
        r#"load("@std//time.axl", "monotonic")

def _spin(seconds):
    end = monotonic() + seconds
    for _ in range(1 << 30):
        if monotonic() >= end:
            return

def _impl(ctx):
    for i in range(4):
        print("busy step %d" % i)
        _spin(1.0)
    return 0

busy = task(implementation = _impl, summary = "x")
"#,
    );
    let (output, messages) = bridged(dir.path(), &["busy"]);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let timed = timed_cli_lines(&messages);
    let steps: Vec<u64> = (0..4)
        .map(|i| {
            let want = format!("busy step {i}");
            timed
                .iter()
                .find(|(l, _)| *l == want)
                .unwrap_or_else(|| panic!("{want}: {timed:?}"))
                .1
        })
        .collect();
    for pair in steps.windows(2) {
        assert!(pair[1] >= pair[0] + 800, "a second apart: {steps:?}");
    }
}

/// `t` in a run's Output shows when each line came, in a muted gutter
/// before it: since the task started (a line printed 2.2s after another is
/// 2s later or more), then the time of day, then none again.
#[test]
fn t_times_the_output_lines() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _impl(ctx):
    print("first of the run")
    sleep(2200)
    print("after a wait")
    return 0

timed = task(implementation = _impl, summary = "x", display = "view")
"#,
    );
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("timed\r");
    s.wait_for("after a wait", 30);
    s.wait_for("✓", 30);
    // The gutter of the row showing `text`, trimmed.
    let gutter = |screen: &str, text: &str| -> String {
        let row = screen
            .lines()
            .find(|l| l.contains(text))
            .unwrap_or_else(|| panic!("{text:?} not shown:\n{screen}"));
        let inside = row.trim_start_matches('│');
        inside[..inside.find(text).expect("text")].trim().to_owned()
    };
    assert_eq!(gutter(&s.settled(10), "after a wait"), "", "off by default");
    s.keys("t");
    s.wait_for("s after a wait", 10);
    let screen = s.settled(10);
    let seconds = |text: &str| -> u64 {
        let stamp = gutter(&screen, text);
        stamp
            .strip_prefix('+')
            .and_then(|t| t.strip_suffix('s'))
            .and_then(|t| t.parse().ok())
            .unwrap_or_else(|| panic!("{text:?}: {stamp:?}\n{screen}"))
    };
    assert!(
        seconds("after a wait") >= seconds("first of the run") + 2,
        "{screen}"
    );
    s.keys("t");
    s.wait_gone("s after a wait", 10);
    let clock: Vec<char> = gutter(&s.settled(10), "after a wait").chars().collect();
    assert!(
        clock.len() == 8
            && clock.iter().enumerate().all(|(i, c)| if i == 2 || i == 5 {
                *c == ':'
            } else {
                c.is_ascii_digit()
            }),
        "the time of day: {clock:?}"
    );
    s.keys("t");
    s.wait_for("│ after a wait", 10);
    s.keys("\x1b");
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// A build typed at the prompt opens its run view once Bazel starts; its last
/// screen live is the screen it opens to from History once another run
/// went after it, read back from what it sent: basil plays Bazel, an
/// action failing with its stderr, a failed test and Bazel's own lines.
/// Back in the pane, its block keeps its recap (its line and failures),
/// and leaving prints its line to the scrollback.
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
    // Typed at the prompt, a build opens its run view once it starts.
    let mut s = Session::start(dir.path(), &[], &env);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("build //pkg:all\r");
    s.wait_for("exit 1", 30);
    s.wait_for("Failures", 5);
    let live = s.settled(10);
    // Esc back to the pane: its recap in its block; a run typed after it
    // stays in the pane.
    s.keys("\x1b");
    s.wait_for("└ ✗ exit 1 · ", 30);
    s.wait_for("✗ //pkg:broken", 5);
    s.keys("lines --code=0\r");
    s.wait_for("line 2 of the run", 30);
    wait_for_prompt(&s, "", 30);
    // ← History, its main tasks' runs by default: the build alone listed, reopened,
    // reads as it ended.
    s.keys("\x1b[D");
    s.wait_for("Main tasks · 1 ─", 10);
    s.keys("\r");
    s.wait_for("exit 1", 10);
    let reopened = s.settled(10);
    let above = |screen: &str| -> String {
        let rows: Vec<&str> = screen.lines().collect();
        without_age(&rows[..rows.len().saturating_sub(3)].join("\n"))
    };
    assert!(above(&live).contains("//pkg:broken"), "{live}");
    assert_eq!(above(&reopened), above(&live));
    // q back to History, whence it was opened; q there to the pane.
    s.keys("q");
    s.wait_for("Main tasks · 1 ─", 10);
    s.keys("q");
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
    let left = recap(&written);
    assert!(left.contains("aspect build //pkg:all"), "{left:?}");
    assert!(left.contains("└ ✗ exit 1 · "), "{left:?}");
}

/// The Details tab of a build typed at the prompt names where each option
/// came from (an rc line through the typed `--config` that expanded it, a
/// `BazelTrait` field, a `BazelTrait.rc_flags` hook), and so does the run
/// reopened from History; its
/// history folder keeps the same, structured, without the CLI's requests
/// to itself, and its `task.json` does not.
#[test]
fn details_name_where_each_option_came_from() {
    let dir = with_task(DRIVEN);
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::write(dir.path().join(".bazelrc"), "build:ci --jobs=3\n").expect(".bazelrc");
    std::fs::write(
        dir.path().join(".aspect/config.axl"),
        format!(
            r#"load("@aspect//traits.axl", "BazelTrait")

def _verbose(ctx, rc, command):
    return ["--verbose_failures"]

def config(ctx: ConfigContext):
    ctx.traits[BazelTrait].extra_flags.append("--scenario=action_and_test_logs_console")
    ctx.traits[BazelTrait].extra_flags.append("--basil-scratch={}")
    ctx.traits[BazelTrait].rc_flags.append(_verbose)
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
    let rc_line = "--jobs=3 ← .bazelrc:1 build:ci · via --config=ci typed";
    let hook = "--verbose_failures ← BazelTrait.rc_flags hook";
    let trait_field = "--scenario=action_and_test_logs_console ← BazelTrait.extra_flags";
    let to_origins = |s: &mut Session| {
        for _ in 0..5 {
            if s.screen().contains("Option origins") {
                break;
            }
            s.keys("\t");
            s.keys(&"\x1b[B".repeat(80));
        }
        s.wait_for("Option origins", 10);
    };
    let mut s = Session::start(dir.path(), &[], &env);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("build //pkg:all --config=ci\r");
    s.wait_for("exit 1", 30);
    to_origins(&mut s);
    s.wait_for(rc_line, 5);
    s.wait_for(trait_field, 5);
    s.wait_for(hook, 5);

    let (entry, record) = records(dir.path())
        .into_iter()
        .find(|(_, r)| r["task"]["kind"] == "build")
        .expect("the build's record");
    assert!(
        record["bazel"][0].get("option_origins").is_none(),
        "{record}"
    );
    let folder = record["bazel"][0]["folder"].as_str().expect("its folder");
    let origins: serde_json::Value = serde_json::from_slice(
        &std::fs::read(entry.join(folder).join("option_origins.json")).expect("its options"),
    )
    .expect("JSON");
    let origins = &origins;
    let options = origins["options"].as_array().expect("its options");
    assert!(
        options.iter().all(|o| !o["option"]
            .as_str()
            .unwrap_or_default()
            .contains("%aspect_")),
        "the CLI's requests to itself are not listed: {options:?}"
    );
    assert!(
        options.iter().all(|o| {
            let option = o["option"].as_str().unwrap_or_default();
            !["--isatty", "--curses", "--color", "--show_progress"]
                .iter()
                .any(|console| option.starts_with(console))
        }),
        "the console's capture flags are not listed: {options:?}"
    );
    let verbose = options
        .iter()
        .find(|o| o["option"] == "--verbose_failures")
        .expect("--verbose_failures");
    assert_eq!(
        (&verbose["kind"], &verbose["field"]),
        (
            &serde_json::json!("hook"),
            &serde_json::json!("BazelTrait.rc_flags")
        ),
        "{verbose}"
    );
    let jobs = options
        .iter()
        .find(|o| o["option"] == "--jobs=3")
        .expect("--jobs=3");
    assert_eq!(
        (
            &jobs["kind"],
            &jobs["path"],
            &jobs["line"],
            &jobs["section"]
        ),
        (
            &serde_json::json!("rc_file"),
            &serde_json::json!(".bazelrc"),
            &serde_json::json!(1),
            &serde_json::json!("build:ci")
        ),
        "{jobs}"
    );
    let request = jobs["requested_by"][0].as_u64().expect("a request index") as usize;
    assert_eq!(
        origins["requests"][request],
        serde_json::json!({"flag": "--config=ci", "config": "ci", "kind": "command_line"})
    );

    // Reopened from History once another run went after it: the same.
    s.keys("\x1b");
    s.wait_for("└ ✗ exit 1 · ", 30);
    s.keys("lines --code=0\r");
    s.wait_for("line 2 of the run", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("\x1b[D");
    s.wait_for("Main tasks · 1 ─", 10);
    s.keys("\r");
    s.wait_for("exit 1", 10);
    to_origins(&mut s);
    s.wait_for(rc_line, 5);
    s.wait_for(trait_field, 5);
    s.wait_for(hook, 5);
    s.keys("q");
    s.wait_for("Main tasks · 1 ─", 10);
    s.keys("q");
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// A task typed at the prompt that hands its run over to a ticking
/// program (`exec()`): the ticks show live, and once Ctrl+C stopped it,
/// the next session's pane (from its `output.ansi`) and the run reopened
/// from History (from its `ui.jsonl`) still show them.
#[test]
fn a_handed_over_programs_ticks_show_live_and_reopened() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("before the ticks")
    ctx.std.process.command("sh").args(["-c", "for i in 1 2 3; do echo tick $i; sleep 0.3; done; echo ticks done; while :; do sleep 0.1; done"]).exec()
    return 1

ticker = task(implementation = _impl, summary = "x")
"#,
    );
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("ticker\r");
    s.wait_for("tick 1", 30);
    s.wait_for("ticks done", 30);
    let live = s.screen();
    let place = |text: &str| {
        live.find(text)
            .unwrap_or_else(|| panic!("{text:?}:\n{live}"))
    };
    assert!(place("before the ticks") < place("tick 1"), "{live}");
    s.keys("\x03");
    wait_for_prompt(&s, "", 30);
    s.keys("\x04");
    let _ = s.exit(30);

    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.wait_for("ticks done", 10);
    assert!(s.screen().contains("tick 2"), "{}", s.screen());
    s.keys("\x1b[D");
    s.wait_for("f shows the 1 run", 10);
    s.keys("f");
    s.wait_for("All tasks · 1 ─", 10);
    s.keys("\r");
    s.wait_for("─ Output", 10);
    s.wait_for("ticks done", 10);
    let reopened = s.screen();
    for tick in ["before the ticks", "tick 1", "tick 2", "tick 3"] {
        assert!(reopened.contains(tick), "{tick:?}:\n{reopened}");
    }
    s.keys("q");
    s.wait_for("All tasks · 1 ─", 10);
    s.keys("q");
    wait_for_prompt(&s, "", 10);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// A build typed at the prompt, its terminal resized while it runs: Bazel
/// (basil, which fails the build with `basil: no SIGWINCH` where none
/// comes within 10s, and the test with it at once) is told with a SIGWINCH
/// and finds its terminal the new size, so the line it writes after the
/// resize has the new width, while the one before it keeps the old.
#[test]
fn a_running_build_takes_the_terminals_new_width() {
    let dir = with_task("");
    let scratch = dir.path().join("basil");
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::write(
        dir.path().join(".aspect/config.axl"),
        format!(
            r#"load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    ctx.traits[BazelTrait].extra_flags.append("--scenario=stderr_kind_resized")
    ctx.traits[BazelTrait].extra_flags.append("--basil-scratch={}")
"#,
            scratch.display()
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
    let mut s = Session::start(dir.path(), &[], &env);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("build //pkg:all\r");
    let deadline = Instant::now() + Duration::from_secs(60 * SLOW);
    while !scratch.join("waiting_for_resize").exists() {
        assert!(
            Instant::now() < deadline,
            "basil never waited for a resize:\n{}\n{}",
            s.screen(),
            s.processes()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    s.resize(100, 30);
    let deadline = Instant::now() + Duration::from_secs(30 * SLOW);
    loop {
        let screen = s.screen();
        if screen.contains("stderr: a terminal of 100x30") {
            break;
        }
        assert!(
            !screen.contains("basil: no SIGWINCH"),
            "Bazel was never told of the resize:\n{screen}"
        );
        assert!(
            Instant::now() < deadline,
            "the new size never showed:\n{screen}\n{}",
            s.processes()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    s.wait_for("Passed build task", 30);
    s.keys("\x1b");
    wait_for_prompt(&s, "", 30);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
    let ansi = records(dir.path())
        .into_iter()
        .map(|(entry, _)| entry.join("output.ansi"))
        .find(|p| p.exists())
        .map(|p| std::fs::read_to_string(p).expect("output.ansi"))
        .expect("the build's output.ansi");
    let before = ansi
        .find("stderr: a terminal of 120x30")
        .unwrap_or_else(|| panic!("the first size: {ansi}"));
    let after = ansi
        .find("stderr: a terminal of 100x30")
        .unwrap_or_else(|| panic!("the new size: {ansi}"));
    assert!(before < after, "{ansi}");
}

/// A second SIGTERM to the TUI while its run winds down from the first
/// passes the run its own second stop and gives it a moment to end its
/// record before anything is killed: the run reads cancelled, never
/// abandoned.
#[test]
fn a_second_signal_to_the_tui_lets_its_run_record_its_stop() {
    let dir = with_task(DRIVEN);
    // A TUI ended by force cannot remove its run's folder (`aspect gc`
    // sweeps it): in the test's own temp dir.
    let tmp = dir.path().join("tmp");
    std::fs::create_dir_all(&tmp).expect("tmp");
    let mut s = Session::start(dir.path(), &[], &[("TMPDIR", tmp.to_str().expect("utf-8"))]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("slow-stop\r");
    s.wait_for("waiting for a stop", 30);
    s.signal(libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(500));
    s.signal(libc::SIGTERM);
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(143), "{written}");
    assert_eq!(outcomes(dir.path()), ["cancelled"]);
}

/// Its terminal closed (the window shut), the TUI stops its run, waits
/// for it and exits, rather than waiting on a terminal that is gone.
#[test]
fn tui_whose_terminal_closes_stops_its_run() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("waits\r");
    s.wait_for("waiting for a stop", 30);
    let pid: i32 = std::fs::read_to_string(dir.path().join("waits.pid"))
        .expect("waits.pid")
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
    wait_for_prompt(&s, "", 30);
    s.keys("\x04");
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
/// with the run in its pane, saying nothing about it.
#[test]
fn tui_opens_for_an_output_flag_the_task_forwards() {
    let dir = with_task(
        r#"def _fwd(ctx):
    print("forwarded " + " ".join(ctx.args.claim("rest")))
    return 3

fwd = task(implementation = _fwd, summary = "x", args = {"rest": args.passthrough(position = "post_command")})
"#,
    );
    let mut s = Session::start(dir.path(), &["fwd", "--output=json", "--tui"], &[]);
    s.wait_for("forwarded --output=json", 30);
    s.wait_for("exit 3", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(3), "{written}");
    assert!(written.contains("\x1b[?1049h"), "no screen: {written:?}");
    let after = recap(&written);
    assert!(after.contains("aspect fwd --output=json"), "{after:?}");
    assert!(after.contains("└ ✗ exit 3 · "), "{after:?}");
    assert!(!written.contains("ignored --tui"), "{written}");
}

/// A bridged run that hands its process over to another command
/// (`exec()`) sends the CLI's lines it has left (an unended one ended),
/// then `replaced`, then the program's output as the CLI's own lines, in
/// the order written, never on the stdout or stderr the TUI reads raw: its
/// colour kept, told to colour (`FORCE_COLOR`) as a child whose stdout
/// reaches the TUI's screen, its unended last line ended, and the run's
/// secret redacted from what the TUI gets, `ui.jsonl` and `output.log`,
/// which keep the program's lines too. Its record reads `replaced` with
/// the program's exit code, not cancelled, and the process ends with it.
#[test]
fn a_bridged_run_that_execs_sends_the_programs_lines_after_its_own() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("cli line one")
    ctx.std.io.stdout.write("cli line two\n")
    ctx.std.io.stdout.write("cli unended")
    script = "echo prog one; echo \"prog $1 two\"; printf '\\033[31mprog red\\033[0m\\n'; echo \"prog colour ${FORCE_COLOR:-unset}\"; echo prog err >&2; printf 'prog unended'; exit 5"
    ctx.std.process.command("sh").args(["-c", script, "sh", ctx.args.token]).exec()
    return 1

hands = task(implementation = _impl, summary = "x", args = {"token": args.string(secret = True)})
"#,
    );
    let token = "zq9Kp3mW7";
    let (output, messages) = bridged(dir.path(), &["hands", &format!("--token={token}")]);
    let raw = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(5), "{raw}\n{messages:?}");
    assert!(
        !raw.contains("prog"),
        "the program's output read raw: {raw}"
    );
    let exit = messages.last().expect("messages");
    assert_eq!(
        (&exit["t"], &exit["code"], &exit["cancelled"]),
        (
            &serde_json::json!("exit"),
            &serde_json::json!(5),
            &serde_json::json!(false)
        ),
        "{messages:?}"
    );

    // Each CLI line with the index of the message that carried it.
    let lines: Vec<(usize, String, String)> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m["t"] == "cli")
        .flat_map(|(i, m)| {
            m["lines"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(move |l| {
                    let text = l[0].as_str().unwrap_or_default().to_owned();
                    (i, text, l[2].as_str().unwrap_or_default().to_owned())
                })
        })
        .collect();
    let at = |want: &str| -> usize {
        lines
            .iter()
            .position(|(_, l, _)| l == want)
            .unwrap_or_else(|| panic!("no {want:?}: {lines:?}"))
    };
    let replaced = messages
        .iter()
        .position(|m| m["t"] == "replaced")
        .unwrap_or_else(|| panic!("no replaced message: {messages:?}"));
    let ordered = [
        "cli line one",
        "cli line two",
        "cli unended",
        "prog one",
        "prog <REDACTED> two",
        "prog red",
        "prog colour 1",
        "prog unended",
    ];
    let places: Vec<usize> = ordered.iter().map(|l| at(l)).collect();
    assert!(places.windows(2).all(|w| w[0] < w[1]), "{lines:?}");
    for (line, place) in ordered.iter().zip(&places) {
        let sent = lines[*place].0;
        if line.starts_with("cli") {
            assert!(sent < replaced, "{line:?} after replaced: {messages:?}");
        } else {
            assert!(sent > replaced, "{line:?} before replaced: {messages:?}");
        }
    }
    assert!(lines[at("prog err")].0 > replaced, "{messages:?}");
    assert!(
        lines[at("prog red")].2.contains("\x1b[31m"),
        "its colour: {lines:?}"
    );
    let all = serde_json::to_string(&messages).expect("json");
    assert!(!all.contains(token), "the secret sent: {all}");

    let kept = records(dir.path());
    assert_eq!(kept.len(), 1, "{kept:?}");
    let (entry, record) = &kept[0];
    assert_eq!(record["exit_code"], 5, "{record}");
    assert_eq!(record["handed_over"], true, "{record}");
    assert_eq!(record["cancelled"], false, "{record}");
    let ui = std::fs::read_to_string(entry.join("ui.jsonl")).expect("ui.jsonl");
    let log = std::fs::read_to_string(entry.join("output.log")).expect("output.log");
    for line in [
        "prog one",
        "prog <REDACTED> two",
        "prog red",
        "prog err",
        "prog unended",
    ] {
        assert!(ui.contains(line), "{line:?} not in ui.jsonl: {ui}");
        assert!(log.contains(line), "{line:?} not in output.log: {log}");
    }
    assert!(!ui.contains(token), "the secret in ui.jsonl: {ui}");
    assert!(!log.contains(token), "the secret in output.log: {log}");
}

/// A program a bridged run hands over to that leaves a grandchild writing
/// the run's secret to its pipe as it exits: the run ends with the
/// program's code at once, its record and its `exit` timed to the
/// program's end, not to how long the grandchild was waited for, on the
/// same clock as its `task`; nothing the grandchild writes reaches the
/// CLI's own stdout or stderr, which the TUI reads unredacted; and the
/// secret reaches neither the bridge, `ui.jsonl` nor `output.log`.
/// Repeated, as the grandchild's last writes race the bridge's end.
#[test]
fn a_handed_over_programs_grandchild_leaks_nothing_and_holds_up_no_end() {
    let dir = with_task(
        r#"def _impl(ctx):
    script = '(while :; do echo "bg $1"; sleep 0.002; done) & echo main; exit 4'
    ctx.std.process.command("sh").args(["-c", script, "sh", ctx.args.token]).exec()
    return 1

hands = task(implementation = _impl, summary = "x", args = {"token": args.string(secret = True)})
"#,
    );
    let token = "zq9Kp3mW7";
    for round in 0..4 {
        let (output, messages) = bridged(dir.path(), &["hands", &format!("--token={token}")]);
        let raw = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.status.code(), Some(4), "{round}: {raw}");
        assert!(!raw.contains("bg "), "{round}: read raw: {raw}");
        let exit = messages.last().expect("messages");
        assert_eq!(
            (&exit["t"], &exit["code"]),
            (&serde_json::json!("exit"), &serde_json::json!(4)),
            "{round}: {messages:?}"
        );
        let task = messages
            .iter()
            .find(|m| m["t"] == "task")
            .expect("a task message");
        let (start, end) = (task["ms"].as_u64(), exit["ms"].as_u64());
        assert!(
            end.zip(start).is_some_and(|(e, s)| e - s < 1500),
            "{round}: the exit timed to the grandchild's wait: {task} {exit}"
        );
        let zero = |m: &serde_json::Value| {
            m["epoch_ms"].as_i64().expect("epoch_ms") - m["ms"].as_i64().expect("ms")
        };
        assert!(
            (zero(exit) - zero(task)).abs() <= 2,
            "{round}: one clock: {task} {exit}"
        );
        let texts = cli_texts(&messages);
        assert!(texts.iter().any(|l| l == "main"), "{round}: {texts:?}");
        let all = serde_json::to_string(&messages).expect("json");
        assert!(!all.contains(token), "{round}: the secret sent: {all}");
    }
    for (entry, record) in records(dir.path()) {
        assert_eq!(record["exit_code"], 4, "{record}");
        let took = record["duration_ms"].as_u64().expect("duration_ms");
        assert!(took < 1500, "timed to the grandchild's wait: {record}");
        for file in ["ui.jsonl", "output.log"] {
            let text = std::fs::read_to_string(entry.join(file)).expect(file);
            assert!(!text.contains(token), "the secret in {file}: {text}");
        }
    }
}

/// A flood from a program a bridged run hands over to, long lines or short,
/// reaches a TUI that keeps up whole: every line, in order, none let go.
/// This test's reader is healthy but may be starved on a loaded machine
/// past the bridge's give-up, 2 s after the program's reap (`process.rs`'s
/// `FORWARD_BOUND`), as a slow TUI may: the run then passes only where the
/// bridge says it gave up (a cut line, or a `dropped` count), what it sent
/// is the flood's start, in order, and `output.log` has every line.
#[test]
fn a_handed_over_programs_flood_is_sent_whole() {
    let dir = with_task(
        r#"def _impl(ctx):
    if ctx.args.short:
        ctx.std.process.command("sh").args(["-c", "yes y | head -n 200001"]).exec()
    ctx.std.process.command("seq").args(["1", "50000"]).exec()
    return 1

flood = task(implementation = _impl, summary = "x", args = {"short": args.boolean(default = False)})
"#,
    );
    let numbers: Vec<String> = (1..=50000).map(|n| n.to_string()).collect();
    let ys = vec!["y".to_owned(); 200001];
    for (args, wanted) in [(&["flood"][..], numbers), (&["flood", "--short"][..], ys)] {
        let (output, messages, cut) = bridged_counting_cut(dir.path(), args, &[]);
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        let got: Vec<String> = cli_texts(&messages)
            .into_iter()
            .filter(|l| l.as_str() == "y" || l.parse::<u64>().is_ok())
            .collect();
        if got == wanted {
            continue;
        }
        let dropped: u64 = messages.iter().filter_map(|m| m["dropped"].as_u64()).sum();
        assert!(
            cut > 0 || dropped > 0,
            "{args:?}: {} of {} lines reached the bridge, which gave up on none",
            got.len(),
            wanted.len()
        );
        let gave_up = format!("{args:?}: the bridge gave up ({cut} cut, {dropped} dropped)");
        assert!(
            wanted.starts_with(&got),
            "{gave_up}, and its {} lines are not the flood's start",
            got.len()
        );
        let records = records(dir.path());
        let (entry, _) = records
            .iter()
            .max_by_key(|(_, r)| r["started"].as_str().unwrap_or_default().to_owned())
            .expect("a record");
        let log = std::fs::read_to_string(entry.join("output.log")).expect("output.log");
        let kept: Vec<&str> = log
            .lines()
            .filter(|l| *l == "y" || l.parse::<u64>().is_ok())
            .collect();
        assert!(
            kept == wanted,
            "{gave_up}, and output.log has {} of {} lines",
            kept.len(),
            wanted.len()
        );
    }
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

hands = task(implementation = _impl, summary = "x")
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

hands = task(implementation = _impl, summary = "x")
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
    let pid = pid_in(dir.path(), "prog.txt");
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
/// Ctrl+C is, else to the run alone by another process, `kill`, which the
/// program misses): the run's exit code, and what the program wrote of the
/// signal it got; then the run's stderr, for a failure to name its path.
fn handed_over_signalled(signal: i32) -> ((Option<i32>, String), String) {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "trap 'echo INT > got.txt; exit 7' INT; trap 'echo TERM > got.txt; exit 8' TERM; echo $$ > prog.txt; while :; do sleep 0.1; done"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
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
    pid_in(dir.path(), "prog.txt");
    let run = child.id() as i32;
    if signal == libc::SIGINT {
        // SAFETY: a signal to this test's own child's group.
        unsafe { libc::kill(-run, signal) };
    } else {
        let sent = Command::new("kill")
            .arg(format!("-{signal}"))
            .arg(run.to_string())
            .status()
            .expect("kill");
        assert!(sent.success(), "kill -{signal} {run}");
    }
    let output = wait_output(child, 30);
    let _ = messages.join();
    let got = std::fs::read_to_string(dir.path().join("got.txt")).unwrap_or_default();
    (
        (output.status.code(), got.trim().to_string()),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// The TUI's Ctrl+C reaches the program a bridged run handed over to, and
/// the run ends with the program's code.
#[test]
fn ctrl_c_reaches_the_program_a_bridged_run_hands_over_to() {
    let (got, stderr) = handed_over_signalled(libc::SIGINT);
    assert_eq!(got, (Some(7), "INT".into()), "{stderr}");
}

/// A SIGTERM another process sends a bridged run that handed over to a
/// program alone is passed on to it, and the run ends with the program's
/// code.
#[test]
fn sigterm_is_passed_on_to_the_program_a_bridged_run_hands_over_to() {
    let (got, stderr) = handed_over_signalled(libc::SIGTERM);
    assert_eq!(got, (Some(8), "TERM".into()), "{stderr}");
}

/// A bridged run says first, before its console, where it runs and its
/// command line as the task history keeps it (`echo`): the program first,
/// a secret flag's value redacted, nothing of the bridge's. What its
/// `ui.jsonl` keeps of every message, the CLI's lines and a frame's among
/// them, holds no secret value, one a colour change splits neither.
#[test]
fn a_bridged_run_echoes_its_folder_and_command_redacted() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("token is " + ctx.args.token)
    t = ctx.args.token
    ctx.std.bridge.send({"t": "frame", "lines": ["frame " + t, "split \x1b[1m" + t[:3] + "\x1b[0m" + t[3:]]})
    return 0

secretive = task(implementation = _impl, summary = "x", args = {"token": args.string(secret = True), "level": args.int(default = 0)})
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

    assert!(
        messages.iter().any(|m| m["t"] == "frame"),
        "the frame sent: {messages:?}"
    );
    let records = records(dir.path());
    let (entry, _) = records.first().expect("a record");
    let ui = std::fs::read_to_string(entry.join("ui.jsonl")).expect("ui.jsonl");
    fn texts(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::String(s) => out.push(s.clone()),
            serde_json::Value::Array(items) => items.iter().for_each(|v| texts(v, out)),
            serde_json::Value::Object(fields) => fields.iter().for_each(|(k, v)| {
                out.push(k.clone());
                texts(v, out);
            }),
            _ => {}
        }
    }
    let mut kept = vec![];
    for line in ui.lines() {
        let message: serde_json::Value =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
        texts(&message, &mut kept);
    }
    for text in &kept {
        assert!(!without_sgr(text).contains("s3cr3t"), "{text:?} in {ui}");
    }
    for want in [
        "token is <REDACTED>",
        "frame <REDACTED>",
        "split <REDACTED>",
    ] {
        assert!(
            kept.iter().any(|t| without_sgr(t) == want),
            "{want:?} in {ui}"
        );
    }
}

/// What a bridged run hands over to in the tests below: a program that
/// ignores Ctrl+C and starts a child of its own, which ignores it too,
/// each writing its pid.
const STUBBORN: &str = r#"def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", "trap '' INT; sleep 300 & echo $! > kid.txt; echo $$ > prog.txt; wait"]).exec()
    return 1

hands = task(implementation = _impl, summary = "x")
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
/// 128 + the signal, and say so in its block's line, as its record has no
/// word for it, and in the scrollback once left.
#[test]
fn a_run_a_signal_ended_gives_the_tui_its_code() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("signalling")
    ctx.std.process.command("sh").args(["-c", "kill -USR1 $PPID; sleep 5"]).spawn().wait()
    return 0

sig = task(implementation = _impl, summary = "x")
"#,
    );
    let mut s = Session::start(dir.path(), &["sig", "--tui"], &[]);
    // Its own lines die with it unsent; its echo came first.
    s.wait_for("⬢ aspect sig", 30);
    let ended = format!("└ ✗ ended by signal {}", libc::SIGUSR1);
    s.wait_for(&ended, 30);
    wait_for_prompt(&s, "", 30);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(128 + libc::SIGUSR1), "{written}");
    assert!(recap(&written).contains(&ended), "{written}");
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

nohist = task(implementation = _impl, summary = "x", keep_history = False)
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

/// Under the TUI, a run of a task that keeps no history is shown live in
/// the pane as any other, then leaves no row in the runs list and no
/// `aspect history info` in the scrollback, and the TUI opened for it
/// exits with its code.
#[test]
fn a_run_that_keeps_no_history_leaves_no_row_and_no_hint() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("ran without a history")
    return 3

nohist = task(implementation = _impl, summary = "x", keep_history = False)
"#,
    );
    let mut s = Session::start(dir.path(), &["nohist", "--tui"], &[]);
    s.wait_for("ran without a history", 30);
    s.wait_for("Failed nohist task (exit 3)", 30);
    // ← to History, which lists no run.
    wait_for_prompt(&s, "", 30);
    s.keys("\x1b[D");
    s.wait_for("No runs yet", 30);
    s.keys("q");
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(3), "{written}");
    let shown = without_sgr(&written);
    assert!(shown.contains("└ ✗ exit 3 · "), "{shown:?}");
    assert!(!written.contains("history info"), "{written}");
    assert!(records(dir.path()).is_empty(), "no record");
}

/// A task declared `console_template_preset = "answer"` under the TUI: a run that
/// passes shows its input line and its own output in the pane, with no
/// header or verdict and no line of the TUI's own, as its output says
/// nothing of how it ended but it ended ok; one that fails ends on its
/// verdict, once, and the TUI adds no line of its own under it. Both keep
/// their records.
#[test]
fn an_answer_task_shows_only_its_output_in_the_pane() {
    let dir = with_task(
        r#"def _impl(ctx):
    print("the short answer")
    return ctx.args.code

hushed = task(implementation = _impl, summary = "x", console_template_preset = "answer", args = {"code": args.int(default = 0)})
"#,
    );
    let mut s = Session::start(dir.path(), &["hushed", "--tui"], &[]);
    s.wait_for("the short answer", 30);
    wait_for_prompt(&s, "", 30);
    let shown = s.settled(30);
    assert!(shown.contains("⬢ aspect hushed"), "{shown}");
    for framing in ["Running", "Passed", "└ "] {
        assert!(!shown.contains(framing), "{framing} in:\n{shown}");
    }
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");

    let mut s = Session::start(dir.path(), &["hushed", "--code", "3", "--tui"], &[]);
    s.wait_for("Failed hushed task (exit 3)", 30);
    wait_for_prompt(&s, "", 30);
    let shown = s.settled(30);
    assert_eq!(shown.matches("Failed hushed task").count(), 1, "{shown}");
    assert!(!shown.contains("Running"), "{shown}");
    assert!(!shown.contains("└ ✗"), "{shown}");
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(3), "{written}");

    let mut codes: Vec<_> = records(dir.path())
        .into_iter()
        .map(|(_, r)| r["exit_code"].clone())
        .collect();
    codes.sort_by_key(|c| c.as_i64());
    assert_eq!(codes, vec![serde_json::json!(0), serde_json::json!(3)]);
}

/// A task that keeps no history but builds, under the TUI: its build's
/// events reach the TUI through the run folder the TUI gave it
/// (`aspect-tui-*`), so its view's Failures and its block's recap (its
/// line and failures; its line in the scrollback once left) are there as
/// for a task that keeps one; `q` goes back from its view to the pane; the
/// folder is gone once the run is read, and the run keeps no record.
#[test]
fn a_build_that_keeps_no_history_shows_its_failures() {
    let scratch = tempfile::tempdir().expect("scratch");
    let dir = with_task(&format!(
        r#"def _impl(ctx):
    build = ctx.bazel.build("//pkg:all", flags = ["--scenario=action_and_test_logs_console", "--basil-scratch={}"])
    return 0 if build.wait().success else 1

nhbuild = task(implementation = _impl, summary = "x", keep_history = False)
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
    // Its failures listed from the build's events, a Tab away.
    s.keys("\t");
    s.wait_for("//pkg:broken", 30);
    s.keys("q");
    s.wait_for("│ ⬢ aspect", 30);
    s.wait_for("└ ✗ exit 1 · ", 30);
    s.wait_for("✗ //pkg:broken", 5);
    wait_for_prompt(&s, "", 30);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(1), "{written}");
    let after = recap(&written);
    assert!(after.contains("└ ✗ exit 1 · "), "{after:?}");
    assert!(!written.contains("history info"), "{written}");
    let left: Vec<_> = std::fs::read_dir(&tmp)
        .expect("tmp")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("aspect-tui-"))
        .collect();
    assert!(left.is_empty(), "run folders left: {left:?}");
    assert!(records(dir.path()).is_empty(), "no record");
}

/// A small task printing 30,000 long lines, more than its bridge keeps
/// between sends (a task that never blocks sends its lines as it ends,
/// its newest 10,000), so its first lines never reach the TUI: once it ended,
/// its block reads as the next session's pane will, from its record's
/// output: its head the run's first lines whole and in order, the fold
/// counting every line, no line saying any never came.
#[test]
fn thirty_thousand_long_lines_fold_as_they_ran() {
    let dir = with_task(
        r#"def _impl(ctx):
    for i in range(30000):
        print("long %d " % i + "x" * 300)
    return 0

manylong = task(implementation = _impl, summary = "x")
"#,
    );
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.resize(120, 70);
    s.keys("manylong\r");
    s.wait_for("long 29999 ", 120);
    wait_for_prompt(&s, "", 120);
    let screen = s.settled(10);
    let rows: Vec<&str> = screen.lines().map(str::trim).collect();
    let at = rows
        .iter()
        .position(|r| r.ends_with("⬢ aspect manylong"))
        .unwrap_or_else(|| panic!("its input line: {screen}"));
    // Its head: what came first, up to the fold, the CLI's own lines
    // among them (`▸ Running manylong task`).
    let fold_at = rows[at + 1..]
        .iter()
        .position(|r| r.starts_with("… ") && r.ends_with(" more lines"))
        .map(|p| at + 1 + p)
        .unwrap_or_else(|| panic!("a fold: {screen}"));
    let head = &rows[at + 1..fold_at];
    let longs: Vec<&&str> = head.iter().filter(|r| r.starts_with("long ")).collect();
    for (i, line) in longs.iter().enumerate() {
        assert!(
            line.starts_with(&format!("long {i} ")),
            "in order from the first: {screen}"
        );
    }
    let folded: u64 = rows[fold_at]
        .strip_prefix("… ")
        .and_then(|f| f.strip_suffix(" more lines"))
        .map(|n| n.replace(',', ""))
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("the fold's count: {screen}"));
    assert_eq!(head.len(), 40, "its head whole: {screen}");
    assert!(longs.len() >= 38, "the run's own lines: {screen}");
    assert!(!screen.contains("never reached the TUI"), "{screen}");
    // Every line counted: the 30,000 and the CLI's own three (its
    // `▸ Running` line, a blank line and its closing line).
    assert_eq!(head.len() as u64 + folded + 3, 30003, "{screen}");
    // Its bridge let its first lines go, the head above read back.
    let records = records(dir.path());
    let (entry, _) = records.first().expect("a record");
    let ui = std::fs::read_to_string(entry.join("ui.jsonl")).expect("ui.jsonl");
    assert!(ui.contains(r#""dropped":"#), "lines let go: {}", ui.len());
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// A group typed bare at the prompt (`worktree`, its run given a task ID
/// as every run is) shows the group's help in its block, as `aspect
/// worktree` does, and the TUI goes on.
#[test]
fn a_bare_group_typed_shows_its_help() {
    let dir = with_task("");
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("worktree\r");
    s.wait_for("Usage: aspect worktree <COMMAND>", 60);
    wait_for_prompt(&s, "", 60);
    let screen = s.settled(10);
    assert!(!screen.contains("panicked"), "{screen}");
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// A test target that fails to build counts once in a run's line (`1
/// failed`, a failed target that is a failed test too): from the run's
/// record, in its block and in the next session's pane, and from what its
/// build sent for a run that keeps no record.
#[test]
fn a_test_that_fails_to_build_counts_once() {
    let dir = with_task(
        r#"def _impl(ctx):
    return 0 if ctx.bazel.test("//pkg:unbuilt", flags = ["--scenario=test_fails_to_build"]).wait().success else 1

unbuilt = task(implementation = _impl, summary = "x")
nhunbuilt = task(implementation = _impl, summary = "x", keep_history = False)
"#,
    );
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    let credentials = dir.path().join("credentials.json");
    let env = [
        ("BAZEL_REAL", common::basil_bin()),
        (
            "ASPECT_CREDENTIALS_FILE",
            credentials.to_str().expect("utf-8"),
        ),
    ];
    for task in ["unbuilt", "nhunbuilt"] {
        let mut s = Session::start(dir.path(), &[task, "--tui"], &env);
        s.wait_for("exit 1", 30);
        s.wait_for("Failures ✗1", 30);
        s.keys("q");
        s.wait_for("└ ✗ exit 1 · 1 failed", 30);
        wait_for_prompt(&s, "", 30);
        s.keys("\x04");
        let (code, written) = s.exit(30);
        assert_eq!(code, Some(1), "{task}: {written}");
        assert!(
            recap(&written).contains("└ ✗ exit 1 · 1 failed"),
            "{task}: {written:?}"
        );
    }
    let records = records(dir.path());
    assert_eq!(records.len(), 1, "the one that keeps a record");
    let mut s = Session::start(dir.path(), &[], &env);
    s.wait_for("⬢ aspect unbuilt", 30);
    s.wait_for("└ ✗ exit 1 · 1 failed", 10);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// A run of two builds, `//pkg:bin` failing by itself in the first and
/// blocked by `//pkg:broken` in the second, counts and lists what failed
/// over both: `2 failed`, no `blocked`, `//pkg:bin` a `✗` row and no `○`
/// one; in its view's header, in its block, and in the next session's
/// pane; from its record, and from what its builds sent for a run that
/// keeps none.
#[test]
fn a_run_of_two_builds_counts_its_rows() {
    let dir = with_task(
        r#"def _impl(ctx):
    first = ctx.bazel.build("//pkg:bin", flags = ["--scenario=bin_fails_itself"]).wait().success
    second = ctx.bazel.build("//pkg:all", flags = ["--scenario=bin_blocked_by_broken"]).wait().success
    return 0 if first and second else 1

twobuilds = task(implementation = _impl, summary = "x")
nhtwobuilds = task(implementation = _impl, summary = "x", keep_history = False)
"#,
    );
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    let credentials = dir.path().join("credentials.json");
    let env = [
        ("BAZEL_REAL", common::basil_bin()),
        (
            "ASPECT_CREDENTIALS_FILE",
            credentials.to_str().expect("utf-8"),
        ),
    ];
    let rows = |shown: &str| {
        assert!(shown.contains("✗ //pkg:bin"), "{shown}");
        assert!(shown.contains("✗ //pkg:broken"), "{shown}");
        assert!(!shown.contains("○ //pkg:bin"), "{shown}");
    };
    for task in ["twobuilds", "nhtwobuilds"] {
        let mut s = Session::start(dir.path(), &[task, "--tui"], &env);
        s.wait_for(&format!("aspect {task} · exit 1 · 2 failed"), 30);
        let header = s.screen().lines().next().unwrap_or_default().to_owned();
        assert!(
            header.contains("exit 1 · 2 failed"),
            "{task}: the run's pair in its header: {header:?}\n{}",
            s.screen()
        );
        s.keys("q");
        s.wait_for("└ ✗ exit 1 · 2 failed · ", 30);
        wait_for_prompt(&s, "", 30);
        let screen = s.screen();
        assert!(!screen.contains("blocked"), "{task}: {screen}");
        rows(&screen);
        s.keys("\x04");
        let (code, written) = s.exit(30);
        assert_eq!(code, Some(1), "{task}: {written}");
        assert!(
            recap(&written).contains("└ ✗ exit 1 · 2 failed · "),
            "{task}: {written:?}"
        );
    }
    assert_eq!(records(dir.path()).len(), 1, "the one that keeps a record");
    let mut s = Session::start(dir.path(), &[], &env);
    s.wait_for("⬢ aspect twobuilds", 30);
    s.wait_for("└ ✗ exit 1 · 2 failed · ", 10);
    let screen = s.screen();
    assert!(!screen.contains("blocked"), "{screen}");
    rows(&screen);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// The prompt's line on the screen, after `⬢ aspect` in its box, trimmed
/// (an empty pane's dimmed example, `build //...`, reads as nothing);
/// None while the prompt is disabled (a run going: its spinner at the
/// box's right end).
fn prompt_line(screen: &str) -> Option<String> {
    let line = screen
        .lines()
        .filter_map(|l| l.strip_prefix("│ ⬢ aspect"))
        .last()?
        .trim_end()
        .trim_end_matches('│')
        .trim()
        .to_owned();
    if line.chars().any(|c| "⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏".contains(c)) {
        return None;
    }
    Some(if line == "build //..." {
        String::new()
    } else {
        line
    })
}

/// Wait up to `secs` for the prompt, enabled, to read `want`.
fn wait_for_prompt(s: &Session, want: &str, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs * SLOW);
    while Instant::now() < deadline {
        if prompt_line(&s.screen()).as_deref() == Some(want) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("the prompt never read {want:?}:\n{}", s.screen());
}

/// A command typed at the prompt runs in the pane, its lines in its block, and
/// opened again the pane has them among its earlier runs; ↑ recalls it
/// with the line typed kept as a draft, ↓ past the newest gives the draft
/// back; Ctrl+R finds it as one types, readline's
/// way, and Enter runs it; ← on an empty prompt opens History, but twice
/// where the key before it emptied the line, and ← there Workspaces, →
/// back.
#[test]
fn the_prompt_runs_recalls_and_searches() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("lines --code=3\r");
    s.wait_for("line 2 of the run", 30);
    s.wait_for("Failed lines task (exit 3)", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("draft");
    wait_for_prompt(&s, "draft", 5);
    s.keys("\x1b[A");
    wait_for_prompt(&s, "lines --code=3", 5);
    s.keys("\x1b[B");
    wait_for_prompt(&s, "draft", 5);

    // Ctrl+C clears the line, then Ctrl+R searches.
    s.keys("\x03");
    wait_for_prompt(&s, "", 5);
    s.keys("\x12");
    s.keys("code");
    s.wait_for("(search) 'code': lines --code=3", 5);
    s.keys("zz");
    s.wait_for("(no match) 'codezz': lines --code=3", 5);
    s.keys("\x1b");
    wait_for_prompt(&s, "", 5);
    s.keys("\x12");
    s.keys("--code");
    s.wait_for("(search) '--code': lines --code=3", 5);
    s.keys("\r");
    s.wait_for_count("Failed lines task (exit 3)", 2, 30);

    // ← on the line a Backspace just emptied asks for a second.
    wait_for_prompt(&s, "", 30);
    s.keys("a");
    s.keys("\x7f");
    s.keys("\x1b[D");
    s.wait_for("← again for History", 5);
    s.keys("\x1b[D");
    s.wait_for("No main-task runs here · f shows all 2", 10);
    // ← again: Workspaces, this one listed; → back to History, q the pane.
    s.keys("\x1b[D");
    s.wait_for("Workspaces · 1", 10);
    s.keys("\x1b[C");
    s.wait_for("f shows all 2", 10);
    s.keys("q");
    s.wait_for("│ ⬢ aspect", 10);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
    assert_eq!(outcomes(dir.path()), ["failed", "failed"]);

    // Opened again, the pane has what ran here: each run's command, then
    // what it printed.
    let s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.wait_for_count("⬢ aspect lines --code=3", 2, 10);
    s.wait_for_count("Failed lines task (exit 3)", 2, 10);
}

/// `aspect history open <id>` opens the run in the TUI's run view, by its
/// whole ID or the start of one, whatever the `tui` setting; Esc (`Esc
/// exit`) leaves the TUI; `--tui=false` refuses. Typed at the TUI's prompt,
/// `history open` opens it in place to view, another workspace's run too,
/// Esc back to the pane in the workspace the TUI is in.
#[test]
fn history_open_shows_a_run_and_esc_leaves() {
    let dir = with_task(DRIVEN);
    let ran = cli(dir.path())
        .args(["lines", "--code=3"])
        .output()
        .expect("a run");
    assert_eq!(ran.status.code(), Some(3), "{ran:?}");
    let id = records(dir.path())
        .into_iter()
        .find_map(|(_, r)| r["task"]["id"].as_str().map(str::to_owned))
        .expect("the run's ID");
    for asked in [id.as_str(), &id[..8]] {
        let mut s = Session::start(dir.path(), &["history", "open", asked], &[]);
        s.wait_for("line 2 of the run", 30);
        s.wait_for("Esc exit", 10);
        s.keys("\x1b");
        let (code, written) = s.exit(30);
        assert_eq!(code, Some(0), "{asked}: {written}");
    }
    // `--tui=false` says no TUI: refused, naming `info`.
    let off = cli(dir.path())
        .args(["history", "open", &id, "--tui=false"])
        .output()
        .expect("open, --tui=false");
    let said = String::from_utf8_lossy(&off.stderr);
    assert_eq!(off.status.code(), Some(2), "{said}");
    assert!(
        said.contains("(--tui=false turns it off)") && said.contains("aspect history info"),
        "{said}"
    );

    // Another workspace's run, in the same history.
    let other = with_task(DRIVEN);
    let elsewhere = cli(other.path())
        .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
        .args(["lines"])
        .output()
        .expect("a run elsewhere");
    assert!(elsewhere.status.success(), "{elsewhere:?}");
    let other_id = records(dir.path())
        .into_iter()
        .filter_map(|(_, r)| r["task"]["id"].as_str().map(str::to_owned))
        .find(|i| *i != id)
        .expect("the other run's ID");

    // At the prompt: opened in place to view, Esc back to the pane in the
    // workspace the TUI is in, whichever workspace the run was of.
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    let here = dir
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let there = other
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    for asked in [&id[..8], &other_id[..8]] {
        s.keys(&format!("history open {asked}\r"));
        s.wait_for("line 2 of the run", 30);
        s.wait_for("Esc back", 10);
        s.keys("\x1b");
        s.wait_for("opened in its run view", 10);
        let (_, top) = row_where(&s, |l| l.starts_with('╭'));
        assert!(
            !top.contains("from ") && !top.contains(&there),
            "no switch: {}",
            s.screen()
        );
        assert!(top.contains(&here), "still here: {}", s.screen());
        wait_for_prompt(&s, "", 10);
    }
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// The words a variable expanded at the prompt: run with their values, kept
/// nowhere (a secret flag's `$TOKEN` in no file of the run's), and recalled
/// as typed in the next session, which runs it from its record, a literal
/// secret beside them as it was and the variables expanded anew. A literal
/// `$`, typed or from a run a shell started, stays one.
#[test]
fn typed_variables_run_their_values_and_are_recalled_as_typed() {
    let dir = with_task(
        r#"def _echoes(ctx):
    print("token ends " + ctx.args.token[-1:] + ", key ends " + ctx.args.key[-1:])
    print(" ".join(["[" + w + "]" for w in ctx.args.words]))
    return 0

echoes = task(implementation = _echoes, summary = "x", args = {"token": args.string(secret = True, default = "-"), "key": args.string(secret = True, default = "-"), "words": args.positional(minimum = 0, maximum = 8)})
"#,
    );
    let shell = cli(dir.path())
        .args(["echoes", "price$HOME"])
        .output()
        .expect("a run from a shell");
    assert!(shell.status.success(), "{shell:?}");

    let first = [("TOKEN", "tok-s3cr3t-1"), ("VV", "v v")];
    let mut s = Session::start(dir.path(), &[], &first);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("\x1b[A");
    wait_for_prompt(&s, "echoes 'price$HOME'", 5);
    s.keys("\x15");
    s.keys(r#"echoes --key=k3y-lit3ral --token=$TOKEN "$VV two" 'lit$VV' a\\$VV"#);
    s.keys("\r");
    s.wait_for(r"[v v two] [lit$VV] [a\v v]", 30);
    s.wait_for("token ends 1, key ends l", 10);
    wait_for_prompt(&s, "", 30);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
    let typed = records(dir.path())
        .into_iter()
        .find(|(_, r)| r["typed_argv"].is_array())
        .expect("the typed run's record");
    // Every file of its entry, however deep (`bazel/N/` too).
    let mut dirs = vec![typed.0.clone()];
    while let Some(dir) = dirs.pop() {
        for f in std::fs::read_dir(&dir).expect("its entry") {
            let path = f.expect("an entry file").path();
            if path.is_dir() {
                dirs.push(path);
            } else if let Ok(text) = std::fs::read_to_string(&path) {
                assert!(
                    !text.contains("tok-s3cr3t"),
                    "the value in {}: {text}",
                    path.display()
                );
            }
        }
    }

    // The next session recalls it as typed, the literal secret redacted,
    // and runs it from its record, the secret as it was and the variables
    // expanded anew.
    let next = [("TOKEN", "tok-s3cr3t-2"), ("VV", "w w")];
    let mut s = Session::start(dir.path(), &[], &next);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("\x1b[A");
    wait_for_prompt(
        &s,
        r#"echoes '--key=<REDACTED>' --token=$TOKEN "$VV two" 'lit$VV' "a\\$VV""#,
        5,
    );
    s.keys("\r");
    s.wait_for(r"[w w two] [lit$VV] [a\w w]", 30);
    s.wait_for("token ends 2, key ends l", 10);
    wait_for_prompt(&s, "", 30);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// Wait for the run view open on `s` to end `ok`: its header says so once
/// it ends (` · ok · `, or ` · ok` where the header is cut there).
fn wait_ended_ok(s: &Session) {
    let deadline = Instant::now() + Duration::from_secs(30 * SLOW);
    loop {
        let screen = s.screen();
        let header = screen.lines().next().unwrap_or_default().trim_end();
        if screen.contains("Esc back") && (header.contains(" · ok · ") || header.ends_with(" · ok"))
        {
            return;
        }
        assert!(Instant::now() < deadline, "never ended ok:\n{screen}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A run `aspect … --tui` started from a shell, a `$` in its words the
/// shell's literal (`'--define=X=$HOME'`), runs it as given, and so
/// does the next session's ↑ Enter, from its record: nothing expands it.
#[test]
fn a_shell_literal_dollar_from_a_tui_start_never_expands() {
    let dir = with_task("");
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    let argv_log = dir.path().join("argv.log");
    let credentials = dir.path().join("credentials.json");
    let env = [
        ("BAZEL_REAL", common::basil_bin()),
        ("BASIL_ARGV_LOG", argv_log.to_str().expect("utf-8")),
        (
            "ASPECT_CREDENTIALS_FILE",
            credentials.to_str().expect("utf-8"),
        ),
    ];
    let mut s = Session::start(
        dir.path(),
        &["build", "//pkg:all", "--define=X=$HOME", "--tui"],
        &env,
    );
    wait_ended_ok(&s);
    s.keys("\x1b");
    wait_for_prompt(&s, "", 30);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");

    let mut s = Session::start(dir.path(), &[], &env);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("\x1b[A");
    wait_for_prompt(&s, "build //pkg:all '--define=X=$HOME'", 5);
    s.keys("\r");
    wait_ended_ok(&s);
    s.keys("\x1b");
    wait_for_prompt(&s, "", 30);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");

    let given: Vec<String> = std::fs::read_to_string(&argv_log)
        .expect("Bazel's command lines")
        .lines()
        .filter(|l| l.split(' ').any(|w| w == "build"))
        .filter_map(|l| {
            l.split(' ')
                .find(|w| w.starts_with("--define=X="))
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(given, ["--define=X=$HOME"; 2], "the literal, both times");
}

/// A build typed with bash's `$RANDOM` gets a new number each time it runs
/// (typed, recalled with ↑, and recalled in the next session, which runs
/// it from its record), with or without a secret on the line: Bazel is
/// given the number, the record keeps it (beside a secret's redaction),
/// and the typed form keeps `$RANDOM`, which the next session recalls.
/// `$EPOCHREALTIME` beside it shows each run expanded anew: its values only
/// grow.
#[test]
fn random_is_a_new_number_each_run_and_kept_as_typed() {
    let plain = "build //pkg:all --action_env=CACHEBUST=$RANDOM --action_env=AT=$EPOCHREALTIME";
    for line in [plain.to_owned(), format!("{plain} --action_env=T=$TOKEN")] {
        random_runs(&line);
    }
}

fn random_runs(line: &str) {
    let dir = with_task("");
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    let argv_log = dir.path().join("argv.log");
    let credentials = dir.path().join("credentials.json");
    let env = [
        ("BAZEL_REAL", common::basil_bin()),
        ("BASIL_ARGV_LOG", argv_log.to_str().expect("utf-8")),
        (
            "ASPECT_CREDENTIALS_FILE",
            credentials.to_str().expect("utf-8"),
        ),
        ("TOKEN", "tok-s3cr3t-1"),
        ("RANDOM", "from-env"),
    ];
    let run = |s: &mut Session, keys: &str| {
        s.keys(keys);
        wait_ended_ok(s);
        s.keys("\x1b");
        wait_for_prompt(s, "", 30);
    };
    let mut s = Session::start(dir.path(), &[], &env);
    s.wait_for("│ ⬢ aspect", 30);
    run(&mut s, &format!("{line}\r"));
    s.keys("\x1b[A");
    wait_for_prompt(&s, line, 5);
    run(&mut s, "\r");
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{line}: {written}");

    let mut s = Session::start(dir.path(), &[], &env);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("\x1b[A");
    wait_for_prompt(&s, line, 5);
    run(&mut s, "\r");
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{line}: {written}");

    let flag = |w: &str, name: &str| {
        w.strip_prefix(&format!("--action_env={name}="))
            .map(str::to_owned)
    };
    let given: Vec<String> = std::fs::read_to_string(&argv_log)
        .expect("Bazel's command lines")
        .lines()
        .filter(|l| l.split(' ').any(|w| w == "build"))
        .map(str::to_owned)
        .collect();
    let of = |name: &str| -> Vec<String> {
        given
            .iter()
            .filter_map(|l| l.split(' ').find_map(|w| flag(w, name)))
            .collect()
    };
    let (numbers, times) = (of("CACHEBUST"), of("AT"));
    assert_eq!((numbers.len(), times.len()), (3, 3), "{line}: {given:?}");
    assert!(
        numbers
            .iter()
            .all(|n| n.parse::<u16>().is_ok_and(|n| n <= 32767)),
        "{line}: {numbers:?}"
    );
    let times: Vec<f64> = times.iter().map(|t| t.parse().expect("a time")).collect();
    assert!(
        times.windows(2).all(|w| w[0] < w[1]),
        "{line}: each run expanded anew: {times:?}"
    );
    let mut kept = vec![];
    for (_, record) in records(dir.path()) {
        let words =
            |key: &str| -> Vec<String> { serde_json::from_value(record[key].clone()).expect(key) };
        let (argv, typed) = (words("argv"), words("typed_argv"));
        assert!(
            typed.iter().any(|w| w == "--action_env=CACHEBUST=$RANDOM"),
            "{line}: {record}"
        );
        assert_eq!(
            argv.iter().any(|w| w == "--action_env=T=<REDACTED>"),
            line.contains("$TOKEN"),
            "{line}: {record}"
        );
        kept.extend(argv.iter().filter_map(|w| flag(w, "CACHEBUST")));
    }
    kept.sort();
    let mut sorted = numbers.clone();
    sorted.sort();
    assert_eq!(
        kept, sorted,
        "{line}: each record keeps the number Bazel was given"
    );
}

/// What a typed run writes past the CLI (a program it hands a variable's
/// value to, writing to the stdout it inherits, then `exec()`'s) reaches
/// the pane redacted of the value, as the TUI read it from the run's own
/// streams: the run was spawned with it, its own secret. The next run,
/// typed with the value itself, is not: the value was the first run's
/// secret alone.
#[test]
fn a_typed_value_written_past_the_cli_is_redacted_live() {
    let dir = with_task(
        r#"def _raw(ctx):
    ctx.std.process.command("/bin/sh").args(["-c", "echo raw-child " + ctx.args.define]).stdout("inherit").spawn().wait()
    ctx.std.process.command("/bin/sh").args(["-c", "echo raw-exec " + ctx.args.define]).exec()
    return 0

raw = task(implementation = _raw, summary = "x", args = {"define": args.string(default = "")})
"#,
    );
    let mut s = Session::start(dir.path(), &[], &[("PLAIN", "pl4inRawVal")]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("raw --define=$PLAIN\r");
    s.wait_for("raw-exec <REDACTED>", 30);
    s.wait_for("raw-child <REDACTED>", 5);
    wait_for_prompt(&s, "", 30);
    assert!(!s.screen().contains("pl4inRawVal"), "{}", s.screen());
    s.keys("raw --define=pl4inRawVal\r");
    s.wait_for("raw-exec pl4inRawVal", 30);
    s.wait_for("raw-child pl4inRawVal", 5);
    wait_for_prompt(&s, "", 30);
    // The first run's block still shows its output redacted.
    assert!(s.screen().contains("raw-exec <REDACTED>"), "{}", s.screen());
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
    let after = recap(&written);
    assert!(
        after.contains("raw --define=$PLAIN"),
        "the recap as typed: {after:?}"
    );
}

/// A command typed at the prompt that the CLI refuses before its task starts
/// leaves how it ended: its command as typed (no echo came) and its line;
/// `aspect` typed alone says so and runs nothing; a command typed with
/// `--tui` runs in the pane as any other, no run view.
#[test]
fn typed_commands_say_how_they_ended_and_run_in_the_pane() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("lines --bogus\r");
    s.wait_for("⬢ aspect lines …", 30);
    s.wait_for("└ ✗ exit 2", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("aspect\r");
    s.wait_for("aspect is open here", 5);
    s.keys("\x15");
    wait_for_prompt(&s, "", 5);
    s.keys("lines --tui\r");
    s.wait_for("line 2 of the run", 30);
    s.wait_for("Passed lines task", 30);
    wait_for_prompt(&s, "", 30);
    let screen = s.screen();
    assert!(
        screen.contains("│ ⬢ aspect") && !screen.contains("─ Output"),
        "in the pane: {screen}"
    );
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// A stop forced (Ctrl+C twice, as the prompt's foot invites) ends the run
/// before its record says how; it reads cancelled all the same, in the pane and
/// in History, for the session.
#[test]
fn a_forced_stop_reads_cancelled() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("slow-stop\r");
    s.wait_for("waiting for a stop", 30);
    s.keys("\x03");
    s.wait_for("^C again forces it", 5);
    s.keys("\x03");
    s.wait_for("└ ■ cancelled", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("\x1b[D");
    s.wait_for("f shows the 1 run", 10);
    s.keys("f");
    s.wait_for("■ cancelled", 10);
    s.keys("q");
    s.wait_for("│ ⬢ aspect", 10);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// The pane's first row, under the title bar.
fn pane_top(s: &Session) -> String {
    s.screen().lines().nth(1).unwrap_or("").to_owned()
}

/// The pane's last row, over the prompt's four (a rule, the line, a rule,
/// the foot).
fn pane_bottom(s: &Session) -> String {
    let screen = s.screen();
    let rows: Vec<&str> = screen.lines().collect();
    rows[rows.len().saturating_sub(5)].to_owned()
}

/// Wait up to `secs` for `dir`'s history to keep `n` runs, none still
/// running.
fn wait_ended(dir: &std::path::Path, n: usize, secs: u64) {
    let deadline = Instant::now() + Duration::from_secs(secs * SLOW);
    loop {
        let all = outcomes(dir);
        if all.len() == n && !all.iter().any(|o| o == "running") {
            return;
        }
        assert!(Instant::now() < deadline, "never {n} runs ended: {all:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The pane's first row once it has held still for 300 ms, within 10s;
/// the spinner of a run going changes the prompt's row meanwhile.
fn steady_top(s: &Session) -> String {
    let deadline = Instant::now() + Duration::from_secs(10 * SLOW);
    let mut last = pane_top(s);
    let mut since = Instant::now();
    while since.elapsed() < Duration::from_millis(300) {
        assert!(
            Instant::now() < deadline,
            "never held still:\n{}",
            s.screen()
        );
        std::thread::sleep(Duration::from_millis(50));
        let now = pane_top(s);
        if now != last {
            last = now;
            since = Instant::now();
        }
    }
    last
}

/// The pane keeps its place across a screen change: scrolled up, the same
/// line is at its top when it comes back, however much the run going
/// appended meanwhile; following, it still follows, the newest line shown.
/// Through History (← and q) and through the run going's view (Enter on
/// the empty prompt, and Esc once the run ended there) alike. The run,
/// `gated`, goes on once the test opens its gate, the pane out of sight.
#[test]
fn the_pane_keeps_its_place_across_screens() {
    for (leave, back) in [("\x1b[D", "q"), ("\r", "\x1b")] {
        let dir = with_task(DRIVEN);
        let gate = dir.path().join("gate");
        let mut s = Session::start(dir.path(), &[], &[]);
        s.wait_for("│ ⬢ aspect", 30);
        s.keys("many\r");
        s.wait_for("row 59 of many", 30);
        wait_for_prompt(&s, "", 30);
        s.keys("gated\r");
        s.wait_for("waiting for the gate", 30);
        // Scrolled up (a page, then a turn of the wheel back down): its
        // top line, kept while the run appends.
        s.keys("\x1b[5~");
        s.keys("\x1b[<65;5;5M");
        let top = steady_top(&s);
        assert!(top.contains("of many"), "scrolled up: {top:?}");
        s.keys(leave);
        s.wait_gone("│ ⬢ aspect", 10);
        std::fs::write(&gate, "").expect("gate");
        wait_ended(dir.path(), 2, 30);
        s.keys(back);
        s.wait_for("│ ⬢ aspect", 10);
        wait_for_prompt(&s, "", 30);
        assert_eq!(steady_top(&s), top, "leave {leave:?}: the same top line");
        // Following: still following once back, the newest line shown.
        s.keys("\x1b[1;5F");
        s.keys("gated\r");
        let deadline = Instant::now() + Duration::from_secs(30 * SLOW);
        while prompt_line(&s.screen()).is_some() {
            assert!(Instant::now() < deadline, "never ran:\n{}", s.screen());
            std::thread::sleep(Duration::from_millis(50));
        }
        s.keys(leave);
        s.wait_gone("│ ⬢ aspect", 10);
        std::fs::write(&gate, "").expect("gate");
        wait_ended(dir.path(), 3, 30);
        s.keys(back);
        wait_for_prompt(&s, "", 30);
        let _ = s.settled(10);
        assert!(
            pane_bottom(&s).contains("Passed gated task"),
            "leave {leave:?}: the newest line: {}",
            s.screen()
        );
        s.keys("\x04");
        let (code, written) = s.exit(30);
        assert_eq!(code, Some(0), "{written}");
    }
}

/// The first of the screen's rows (from 0, the title bar's) that `is` picks,
/// and its text.
fn row_where(s: &Session, is: impl Fn(&str) -> bool) -> (usize, String) {
    s.screen()
        .lines()
        .enumerate()
        .find(|(_, l)| is(l))
        .map(|(n, l)| (n, l.to_owned()))
        .unwrap_or_else(|| panic!("no such row:\n{}", s.screen()))
}

/// Alt+↑ gives the pane the keys, its newest block selected (its last row
/// says `Enter view`), Alt+↑ and ↑ the one before it, ↓ the one after;
/// Enter opens its view (an ended run's, from its record), Esc back to the
/// pane keeps it selected, Esc there gives the keys back to the prompt,
/// and so does typing, the key typed on the line. A single click on a
/// block's input line opens its view, selecting nothing; the second half
/// of a double-click there is let go, never landing on the view.
#[test]
fn a_selected_block_opens_its_view_and_stays_selected() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("lines --code=3\r");
    s.wait_for("Failed lines task (exit 3)", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("lines\r");
    s.wait_for("Passed lines task", 30);
    wait_for_prompt(&s, "", 30);

    // Alt+↑ the newest block, again the one before it.
    s.keys("\x1b[1;3A");
    s.wait_for("Enter view", 5);
    s.wait_for("↑↓ runs · Enter view · Esc prompt", 5);
    assert!(
        row_where(&s, |l| l.contains("Enter view"))
            .1
            .contains("Passed lines task"),
        "{}",
        s.screen()
    );
    s.keys("\x1b[1;3A");
    let selected = |s: &Session| row_where(s, |l| l.contains("Enter view")).1;
    let deadline = Instant::now() + Duration::from_secs(5 * SLOW);
    while !selected(&s).contains("(exit 3)") {
        assert!(Instant::now() < deadline, "{}", s.screen());
        std::thread::sleep(Duration::from_millis(50));
    }
    s.keys("\r");
    s.wait_for("─ Output", 10);
    s.wait_for("lines --code=3 · exit 3", 10);
    s.keys("\x1b");
    s.wait_for("│ ⬢ aspect", 10);
    s.wait_for("Enter view", 5);
    assert!(selected(&s).contains("(exit 3)"), "{}", s.screen());
    s.keys("\x1b[B");
    let deadline = Instant::now() + Duration::from_secs(5 * SLOW);
    while !selected(&s).contains("Passed lines task") {
        assert!(Instant::now() < deadline, "↓: {}", s.screen());
        std::thread::sleep(Duration::from_millis(50));
    }
    s.keys("\x1b[A");
    while !selected(&s).contains("(exit 3)") {
        assert!(Instant::now() < deadline, "↑: {}", s.screen());
        std::thread::sleep(Duration::from_millis(50));
    }
    s.keys("\x1b");
    s.wait_gone("Enter view", 5);
    wait_for_prompt(&s, "", 5);
    // Typing gives the keys back too, the key typed there.
    s.keys("\x1b[1;3A");
    s.wait_for("Enter view", 5);
    s.keys("x");
    wait_for_prompt(&s, "x", 5);
    s.wait_gone("Enter view", 5);
    s.keys("\x15");
    wait_for_prompt(&s, "", 5);

    // A single click on the newest block's input line opens its view,
    // selecting nothing; a double-click's second half is let go.
    let (row, _) = row_where(&s, |l| l.trim_end().ends_with("⬢ aspect lines"));
    let click = format!("\x1b[<0;3;{}M\x1b[<0;3;{}m", row + 1, row + 1);
    s.keys(&click);
    s.wait_for("─ Output", 10);
    s.keys("\x1b");
    s.wait_for("│ ⬢ aspect", 10);
    assert!(!s.screen().contains("Enter view"), "{}", s.screen());
    s.keys(&format!("{click}{click}"));
    s.wait_for("─ Output", 10);
    let _ = s.settled(5);
    assert!(
        !s.screen().contains("copied"),
        "no word selected: {}",
        s.screen()
    );
    s.keys("\x1b");
    s.wait_for("│ ⬢ aspect", 10);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// Leaving gives the main screen back and prints to its scrollback each
/// command typed this session, its input line and its line, and nothing
/// of their output nor of the earlier runs the pane opened with.
#[test]
fn leaving_prints_the_sessions_commands_to_the_scrollback() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("lines --code=3\r");
    s.wait_for("Failed lines task (exit 3)", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");

    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("⬢ aspect lines --code=3", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("lines\r");
    s.wait_for("Passed lines task", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("lines --bogus\r");
    s.wait_for("└ ✗ exit 2", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
    let left = recap(&written);
    let rows: Vec<&str> = left
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(rows.len(), 4, "{left:?}");
    assert_eq!(rows[0], "aspect lines", "{rows:?}");
    assert!(rows[1].starts_with("└ ✓ ok · "), "{rows:?}");
    assert_eq!(rows[2], "aspect lines …", "{rows:?}");
    assert!(rows[3].starts_with("└ ✗ exit 2 · "), "{rows:?}");
}

/// A run opened from History goes back to it: in a fresh session, Esc and
/// `q` on a past run return to History, never to the pane or out of the TUI; and
/// with another run going, `q` there never quits, nor does that run's end.
#[test]
fn a_run_opened_from_history_goes_back_to_it() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("lines --code=3\r");
    s.wait_for("Failed lines task (exit 3)", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("\x04");
    let _ = s.exit(30);

    // A fresh session: ← History, f every run, Enter the past run.
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("\x1b[D");
    s.wait_for("f shows the 1 run", 10);
    s.keys("f");
    s.wait_for("All tasks · 1 ─", 10);
    for leave in ["\x1b", "q"] {
        s.keys("\r");
        s.wait_for("line 2 of the run", 10);
        s.keys(leave);
        s.wait_for("All tasks · 1 ─", 10);
    }

    // With a run going: the pane, start one, ← History, open the past run, q.
    s.keys("q");
    wait_for_prompt(&s, "", 10);
    s.keys("waits\r");
    s.wait_for("waiting for a stop", 30);
    s.keys("\x1b[D");
    s.wait_for("All tasks ·", 10);
    s.keys("j");
    s.keys("\r");
    s.wait_for("line 2 of the run", 10);
    s.keys("q");
    s.wait_for("All tasks ·", 10);
    // Its end quits nothing either.
    let pid: i32 = std::fs::read_to_string(dir.path().join("waits.pid"))
        .expect("waits.pid")
        .trim()
        .parse()
        .expect("pid");
    // SAFETY: a signal to a process this test's TUI started.
    unsafe { libc::kill(pid, libc::SIGINT) };
    gone_within(pid, 10, "the run's shell");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(s.screen().contains("All tasks ·"), "{}", s.screen());
    s.keys("q");
    wait_for_prompt(&s, "", 10);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// While a run goes in the pane the prompt is disabled: a key typed says so;
/// Ctrl+C stops the run, and a Ctrl+C just after it never counts toward
/// leaving; once it has ended, Ctrl+C twice leaves, the first saying so.
#[test]
fn the_prompt_is_disabled_while_a_run_goes() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("waits\r");
    s.wait_for("waiting for a stop", 30);
    s.keys("x");
    s.wait_for("run in progress · ^C to stop", 5);
    assert_eq!(prompt_line(&s.screen()), None, "disabled: {}", s.screen());
    s.keys("\x03");
    s.keys("\x03");
    let deadline = Instant::now() + Duration::from_secs(30 * SLOW);
    while outcomes(dir.path()) != ["cancelled"] && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(outcomes(dir.path()), ["cancelled"]);
    wait_for_prompt(&s, "", 30);
    assert!(!s.screen().contains("again to exit"), "{}", s.screen());
    std::thread::sleep(Duration::from_millis(1200));
    s.ctrl_c_twice(30);
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// The TUI takes the mouse from the start and gives it back on leaving;
/// `ASPECT_TUI_MOUSE=0` leaves it to the terminal. A drag in the pane
/// selects and its release copies (by OSC 52; over SSH, as here, not to
/// this machine's clipboard), the foot saying how much at its right end,
/// hedged, as OSC 52 alone carried it, and the keys kept. A key lets the
/// selection go, so Ctrl+C then clears the line as ever; a double-click
/// copies a word and a triple-click a line.
#[test]
fn tui_takes_the_mouse_unless_told_not_to() {
    let dir = with_task(DRIVEN);
    for (env, taken) in [
        (&[("SSH_CONNECTION", "1 2 3 4")][..], true),
        (&[("ASPECT_TUI_MOUSE", "0")][..], false),
    ] {
        let mut s = Session::start(dir.path(), &["lines", "--tui"], env);
        s.wait_for("Passed lines task", 30);
        wait_for_prompt(&s, "", 30);
        if taken {
            let (row, _) = row_where(&s, |l| l.trim_end() == "line 1 of the run");
            s.keys(&format!(
                "\x1b[<0;1;{r}M\x1b[<32;4;{r}M\x1b[<32;8;{r}M\x1b[<0;8;{r}m",
                r = row + 1
            ));
            s.wait_for("8 characters copied", 5);
            let foot = s.screen().lines().last().unwrap_or("").to_owned();
            assert!(
                foot.trim_end()
                    .ends_with("8 characters copied (if the terminal allows OSC 52)")
                    && foot.contains("← history"),
                "the note at the foot's end, the keys kept: {foot:?}"
            );
            s.keys("abc");
            wait_for_prompt(&s, "abc", 5);
            s.keys("\x03");
            wait_for_prompt(&s, "", 5);
            // A double-click on `run`, a triple-click on the whole line.
            let word = format!("\x1b[<0;16;{r}M\x1b[<0;16;{r}m", r = row + 1);
            s.keys(&format!("{word}{word}"));
            s.wait_for("3 characters copied", 5);
            s.keys("y");
            wait_for_prompt(&s, "y", 5);
            s.keys("\x15");
            // Apart from the double-click, so this is a click of its own.
            std::thread::sleep(Duration::from_millis(600));
            s.keys(&format!("{word}{word}{word}"));
            s.wait_for("17 characters copied", 5);
        }
        s.keys("\x04");
        let (code, written) = s.exit(30);
        assert_eq!(code, Some(0), "{written}");
        assert_eq!(
            written.contains("\x1b[?1000h"),
            taken,
            "{env:?}: {written:?}"
        );
        if taken {
            // `line 1 ` and its 8th character, base64 (`bGluZSAxIG8=` is
            // "line 1 o"), then `run`, then the line.
            for copied in ["bGluZSAxIG8=", "cnVu", "bGluZSAxIG9mIHRoZSBydW4="] {
                assert!(
                    written.contains(&format!("\x1b]52;c;{copied}\x07")),
                    "{copied}: {written:?}"
                );
            }
        }
        if taken {
            let on = written.rfind("\x1b[?1000h").expect("on");
            let off = written.rfind("\x1b[?1000l").expect("off");
            assert!(off > on, "given back");
        }
    }
}

/// The pane keeps its place when nothing changes the prompt's line: `?`
/// opening and closing the keys, a key refused while a run goes, Backspace
/// on an empty line; a resize, taller or shorter, even one tall enough to
/// show the pane's foot, gives back the same first line once the window
/// is as it was. A drag on the keys' list copies its text alone (by OSC
/// 52; over SSH, as here, not to this machine's clipboard).
#[test]
fn the_pane_keeps_its_place_across_keys_and_resizes() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[("SSH_CONNECTION", "1 2 3 4")]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("many\r");
    s.wait_for("row 59 of many", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("\x1b[<64;5;5M\x1b[<64;5;5M");
    let top = steady_top(&s);
    assert!(top.contains("of many"), "scrolled up: {top:?}");
    s.keys("?");
    s.wait_for("─ Keys ─", 5);
    s.wait_for("any other key closes", 5);
    // ↓ and PgDn scroll the list, which stays open; a click on it opens
    // nothing under it; any other key closes it.
    s.keys("\x1b[B\x1b[6~");
    s.wait_for("any other key closes", 5);
    s.keys("\x1b[<0;3;2M\x1b[<0;3;2m");
    let _ = s.settled(2);
    assert!(
        s.screen().contains("any other key closes") && !s.screen().contains("─ Output"),
        "a click on the list: {}",
        s.screen()
    );
    // A drag on it, from the box's side to column 40, copies its text
    // from the key on: no `│`, no indent, the row's trailing spaces
    // dropped.
    let (row, line) = row_where(&s, |l| {
        l.starts_with("│  ") && l.chars().nth(3).is_some_and(|c| c != ' ')
    });
    let copied: String = line.chars().skip(3).take(37).collect();
    let copied = copied.trim_end();
    s.keys(&format!(
        "\x1b[<0;1;{r}M\x1b[<32;40;{r}M\x1b[<0;40;{r}m",
        r = row + 1
    ));
    let note = format!("{} characters copied", copied.chars().count());
    s.wait_for(&note, 5);
    assert!(
        s.screen().contains("any other key closes"),
        "a drag on the list: {}",
        s.screen()
    );
    s.keys("x");
    s.wait_gone("any other key closes", 5);
    s.keys("\x7f");
    wait_for_prompt(&s, "", 5);
    assert_eq!(steady_top(&s), top, "? and Backspace: the same top line");
    for (cols, rows) in [(120, 40), (120, 24), (120, 70), (100, 30), (120, 30)] {
        s.resize(cols, rows);
        let _ = s.settled(10);
    }
    assert_eq!(steady_top(&s), top, "resized and back: the same top line");
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
    assert!(
        written.contains(&format!("\x1b]52;c;{}\x07", base64(copied))),
        "{copied:?}: {written:?}"
    );
}

/// `text` in standard base64, as OSC 52 carries a copy.
fn base64(text: &str) -> String {
    const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in text.as_bytes().chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                ABC[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

/// A task that needs the terminal, back from it: the pane still follows,
/// its block at the foot; its line from the record the run wrote, with
/// its ID, and the block opens that record's view.
#[test]
fn a_terminal_task_comes_back_to_the_pane_following() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start_job(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("many\r");
    s.wait_for("row 59 of many", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("term --note=x\r");
    s.wait_for("└ ✗ exit 4", 30);
    wait_for_prompt(&s, "", 30);
    let _ = s.settled(10);
    let bottom = pane_bottom(&s);
    let id = records(dir.path())
        .into_iter()
        .filter_map(|(_, r)| r["task"]["id"].as_str().map(str::to_owned))
        .find(|id| bottom.contains(&id[..8]))
        .unwrap_or_else(|| panic!("its record's ID on its line: {}", s.screen()));
    assert!(bottom.contains("└ ✗ exit 4"), "{}", s.screen());
    assert!(
        s.screen().contains("⬢ aspect term --note=x"),
        "its words from its record: {}",
        s.screen()
    );
    s.keys("\x1b[1;3A");
    s.wait_for("Enter view", 5);
    s.keys("\r");
    s.wait_for("─ Output", 10);
    s.keys("\x1b");
    s.wait_for("│ ⬢ aspect", 10);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
    assert!(recap(&written).contains(&id[..8]), "{written:?}");
}

/// A switch into another workspace after a past run was opened from
/// History and left (Esc) still happens: showing that run left the TUI's
/// own state alone.
#[test]
fn a_workspace_switch_after_a_past_run_was_opened() {
    let here = with_task(DRIVEN);
    let other = with_task(DRIVEN);
    let shared = [
        ("ASPECT_HISTORY_DIR", here.path().join("history")),
        ("HOME", here.path().join("home")),
    ];
    let env: Vec<(&str, &str)> = shared
        .iter()
        .map(|(k, v)| (*k, v.to_str().expect("utf-8 path")))
        .collect();
    for dir in [other.path(), here.path()] {
        let mut s = Session::start(dir, &["lines", "--tui"], &env);
        s.wait_for("Passed lines task", 30);
        wait_for_prompt(&s, "", 30);
        s.keys("\x04");
        let _ = s.exit(30);
    }
    let mut s = Session::start(here.path(), &[], &env);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("\x1b[D");
    s.wait_for("f shows the 1 run", 10);
    s.keys("f");
    s.wait_for("All tasks", 10);
    s.keys("\r");
    s.wait_for("line 2 of the run", 10);
    s.keys("\x1b");
    s.wait_for("All tasks", 10);
    s.keys("\x1b[D");
    s.wait_for("Workspaces · 2", 10);
    let name = other
        .path()
        .file_name()
        .and_then(|n| n.to_str())
        .expect("its name")
        .to_owned();
    s.keys("/");
    s.keys(&name);
    s.keys("\r");
    s.keys("\r");
    s.wait_for("commands run here now", 10);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// A task that keeps no history, whose build failed before it handed over
/// to a program (`exec()`), reads `↪ replaced` in its block, the failed
/// build's raw log named under it: the program's `exit` after its
/// `replaced` keeps it replaced.
#[test]
fn a_task_without_history_that_execs_reads_replaced() {
    let dir = with_task(
        r#"def _impl(ctx):
    ctx.bazel.build("//pkg:all", flags = ["--scenario=nonzero_exit"]).wait()
    ctx.std.process.command("sh").args(["-c", "echo HANDED-OVER"]).exec()
    return 1

nhexec = task(implementation = _impl, summary = "x", keep_history = False)
"#,
    );
    std::fs::write(dir.path().join("MODULE.bazel"), "").expect("MODULE.bazel");
    let credentials = dir.path().join("credentials.json");
    let env = [
        ("BAZEL_REAL", common::basil_bin()),
        (
            "ASPECT_CREDENTIALS_FILE",
            credentials.to_str().expect("utf-8"),
        ),
    ];
    let mut s = Session::start(dir.path(), &["nhexec", "--tui"], &env);
    s.wait_for("replaced", 30);
    s.keys("q");
    s.wait_for("└ ↪ replaced", 30);
    s.wait_for(
        "a build failed before it handed over · Bazel's raw log:",
        10,
    );
    wait_for_prompt(&s, "", 30);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// A switch into another workspace (← History, ← Workspaces, Enter) shows
/// that workspace's pane, whatever this one was scrolled to: its earlier
/// runs under the line naming it, this workspace's blocks hidden.
#[test]
fn a_workspace_switch_shows_the_pane_following() {
    let here = with_task(DRIVEN);
    let other = with_task(DRIVEN);
    let shared = [
        ("ASPECT_HISTORY_DIR", here.path().join("history")),
        ("HOME", here.path().join("home")),
    ];
    let env: Vec<(&str, &str)> = shared
        .iter()
        .map(|(k, v)| (*k, v.to_str().expect("utf-8 path")))
        .collect();
    let mut s = Session::start(other.path(), &["lines", "--tui"], &env);
    s.wait_for("Passed lines task", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("\x04");
    let _ = s.exit(30);

    let mut s = Session::start(here.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("many\r");
    s.wait_for("row 59 of many", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("\x1b[5~");
    s.keys("\x1b[1;3A");
    s.keys("\x1b[D");
    s.wait_for("f shows the 1 run", 10);
    s.keys("\x1b[D");
    s.wait_for("Workspaces · 2", 10);
    let name = other
        .path()
        .file_name()
        .and_then(|n| n.to_str())
        .expect("its name")
        .to_owned();
    s.keys("/");
    s.keys(&name);
    s.keys("\r");
    s.keys("\r");
    s.wait_for("commands run here now", 10);
    wait_for_prompt(&s, "", 10);
    let _ = s.settled(10);
    let screen = s.screen();
    assert!(
        screen.contains("Passed lines task") && !screen.contains("row 59 of many"),
        "the other workspace's pane: its run, this one's blocks hidden: {screen}"
    );
    assert!(!s.screen().contains("Enter view"), "{}", s.screen());
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// The screens sit on a strip, Workspaces ‹ History ‹ the pane: ← goes
/// left and → right, stopping at the ends (no wrap), → never opening a
/// run; each keys row names its neighbours. Esc closes the innermost
/// first: the `?` list, a filter or search kept, the run's view, then
/// History or Workspaces back to the pane; `q` is Esc there. A toggle
/// says what it left in its label or the title, never a note; a row under
/// the pointer asks for a hand (OSC 22).
#[test]
fn the_screens_sit_on_a_strip_and_esc_closes_the_innermost() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("lines --code=3\r");
    s.wait_for("Failed lines task (exit 3)", 30);
    wait_for_prompt(&s, "", 30);

    // → at the pane, the strip's right end: nothing.
    s.keys("\x1b[C");
    let _ = s.settled(5);
    assert!(s.screen().contains("│ ⬢ aspect"), "{}", s.screen());
    s.keys("\x1b[D");
    s.wait_for("← workspaces · → pane", 10);
    s.keys("\x1b[D");
    s.wait_for("→ history", 10);
    s.wait_for("Workspaces · 1", 10);
    // ← at Workspaces, the left end: nothing, no wrap to the pane.
    s.keys("\x1b[D");
    let _ = s.settled(5);
    assert!(s.screen().contains("Workspaces · 1"), "{}", s.screen());
    s.keys("\x1b[C");
    s.wait_for("← workspaces · → pane", 10);
    s.keys("\x1b[C");
    s.wait_for("│ ⬢ aspect", 10);
    wait_for_prompt(&s, "", 10);

    // History: the `?` list, then a filter kept, then back to the pane.
    s.keys("\x1b[D");
    s.wait_for("Main tasks · 0", 10);
    s.keys("f");
    s.wait_for("All tasks · 1 ─", 10);
    s.wait_for("f main tasks", 10);
    s.keys("/zz\r");
    s.wait_for("No runs matching", 10);
    s.keys("?");
    s.wait_for("─ Keys ─", 10);
    s.keys("\x1b");
    s.wait_gone("─ Keys ─", 10);
    s.wait_for("No runs matching", 10);
    s.keys("\x1b");
    s.wait_for("All tasks · 1 ─", 10);
    // The row under the pointer: a hand.
    let (row, _) = row_where(&s, |l| l.contains("lines --code=3") && l.contains('│'));
    s.keys(&format!("\x1b[<35;10;{}M", row + 1));

    // A run's view: a search kept, then the view, back to History.
    s.keys("\r");
    s.wait_for("─ Output", 10);
    s.keys("w");
    s.wait_for("w wrap", 5);
    s.keys("z");
    s.wait_for("z unzoom", 5);
    s.keys("z");
    s.wait_for("z zoom", 5);
    s.keys("e");
    s.wait_for("e errors only", 5);
    s.wait_for("(errors and warnings)", 5);
    s.keys("e");
    s.keys("e");
    s.wait_for("e errors+warnings", 5);
    s.keys("/line\r");
    s.wait_for("Esc clear search", 10);
    s.keys("?");
    s.wait_for("Keys", 10);
    s.keys("\x1b");
    s.wait_for("Esc clear search", 10);
    s.keys("\x1b");
    s.wait_for("Esc back", 10);
    s.keys("\x1b");
    s.wait_for("All tasks · 1 ─", 10);
    s.keys("q");
    s.wait_for("│ ⬢ aspect", 10);
    wait_for_prompt(&s, "", 10);

    // Workspaces: q as Esc, to the pane.
    s.keys("\x1b[D");
    s.wait_for("← workspaces · → pane", 10);
    s.keys("\x1b[D");
    s.wait_for("Workspaces · 1", 10);
    s.keys("q");
    s.wait_for("│ ⬢ aspect", 10);
    wait_for_prompt(&s, "", 10);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
    assert!(
        written.contains("\x1b]22;pointer\x1b\\"),
        "a hand over a row"
    );
}

/// The pane's keyboard scrolling. At the prompt: PgUp and PgDn (Fn+↑↓ on
/// a Mac) half a window, Ctrl+Home the top (the welcome card under its
/// blank row), Ctrl+End the foot, following again, the foot saying `↓ newer ·
/// ^End` while it is scrolled up; Home and End (Fn+←→) are the line's.
/// With the pane's keys (⌥↑): ⇧↑⇧↓ a line, PgUp and PgDn half a window,
/// Home and End the top and the foot; `g` is typed, the keys back at the
/// prompt.
#[test]
fn the_pane_scrolls_from_the_keyboard() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    for n in 1..=2 {
        s.keys("many\r");
        wait_ended(dir.path(), n, 30);
        wait_for_prompt(&s, "", 30);
    }
    let _ = s.settled(10);
    let rows = |s: &Session| -> Vec<String> { s.screen().lines().map(str::to_owned).collect() };
    // The pane's window: 30 rows, less the title bar and the prompt's four.
    let half = (30 - 1 - 4) / 2;
    let at_foot = rows(&s);
    assert!(!at_foot.last().unwrap().contains("↓ newer"), "{at_foot:?}");

    // At the prompt.
    s.keys("\x1b[5~");
    s.wait_for("↓ newer · ^End", 5);
    let up = rows(&s);
    assert_eq!(up[1 + half], at_foot[1], "PgUp: half a window");
    s.keys("\x1b[6~");
    s.wait_gone("↓ newer · ^End", 5);
    assert_eq!(rows(&s)[1], at_foot[1], "PgDn: back to the foot");
    s.keys("\x1b[1;5H");
    s.wait_for("↓ newer · ^End", 5);
    let top = rows(&s);
    assert!(top[2].contains("Aspect CLI"), "Ctrl+Home: the top: {top:?}");
    s.keys("\x1b[1;5F");
    s.wait_gone("↓ newer · ^End", 5);
    assert_eq!(rows(&s)[1], at_foot[1], "Ctrl+End: the foot");
    s.keys("ab");
    s.keys("\x1b[H");
    s.keys("X");
    s.keys("\x1b[F");
    s.keys("Y");
    wait_for_prompt(&s, "XabY", 5);
    assert_eq!(rows(&s)[1], at_foot[1], "Home and End: the line's");
    s.keys("\x15");
    wait_for_prompt(&s, "", 5);

    // With the pane's keys: the newest run selected, its input line
    // scrolled into sight (a line above it).
    s.keys("\x1b[1;3A");
    s.wait_for("↑↓ runs · Enter view · Esc prompt", 5);
    s.wait_for("↓ newer · ^End", 5);
    let _ = s.settled(5);
    let focused = rows(&s);
    assert!(focused[2].contains("⬢ aspect many"), "{focused:?}");
    s.keys("\x1b[1;2A");
    let _ = s.settled(5);
    assert_eq!(rows(&s)[2], focused[1], "⇧↑: a line");
    s.keys("\x1b[1;2B");
    let _ = s.settled(5);
    assert_eq!(rows(&s)[1], focused[1], "⇧↓: a line back");
    s.keys("\x1b[5~");
    let _ = s.settled(5);
    assert_eq!(rows(&s)[1 + half], focused[1], "PgUp: half a window");
    s.keys("\x1b[6~");
    let _ = s.settled(5);
    assert_eq!(rows(&s)[1], focused[1], "PgDn: half a window back");
    s.keys("\x1b[H");
    s.wait_for("↓ newer · ^End", 5);
    let _ = s.settled(5);
    assert!(rows(&s)[2].contains("Aspect CLI"), "Home: {:?}", rows(&s));
    s.keys("\x1b[F");
    s.wait_gone("↓ newer · ^End", 5);
    assert_eq!(rows(&s)[1], at_foot[1], "End: the foot");
    s.keys("g");
    wait_for_prompt(&s, "g", 5);
    s.wait_gone("Enter view", 5);
    s.keys("\x15");
    wait_for_prompt(&s, "", 5);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// ↑ recalls the pane's blocks one to one, newest first: a command run
/// twice in a row once, `history` and a refused line (a quote left open)
/// each with a block of
/// its own; Ctrl+R searches the same list. With a recalled line shown the
/// foot says what Enter and ⌥↑ do, and ⌥↑ gives the pane the keys with
/// that command's run selected, Enter opening it.
#[test]
fn recall_walks_the_pane_and_alt_up_finds_its_run() {
    let dir = with_task(DRIVEN);
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("lines --code=3\r");
    s.wait_for("Failed lines task (exit 3)", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("lines --code=0\r");
    s.wait_for("Passed lines task", 30);
    wait_for_prompt(&s, "", 30);
    s.keys("lines --code=0\r");
    s.wait_for_count("Passed lines task", 2, 30);
    wait_for_prompt(&s, "", 30);
    s.keys("history\r");
    s.wait_for("← workspaces · → pane", 10);
    s.keys("\x1b");
    s.wait_for("└ History opened", 10);
    wait_for_prompt(&s, "", 10);
    s.keys("build 'open\r");
    s.wait_for("└ a single quote is not closed", 10);
    wait_for_prompt(&s, "", 10);

    let mut seen = Vec::new();
    for _ in 0..5 {
        s.keys("\x1b[A");
        let _ = s.settled(5);
        seen.push(prompt_line(&s.screen()).unwrap_or_default());
    }
    assert_eq!(
        seen,
        [
            "build 'open",
            "history",
            "lines --code=0",
            "lines --code=3",
            "lines --code=3"
        ],
        "one to one with the pane, the repeat once"
    );
    s.wait_for("Enter run · ⌥↑ its run · ↑↓ older/newer", 5);
    assert!(
        !s.screen().contains("older/newer · ? keys"),
        "no `? keys` where `?` types: {}",
        s.screen()
    );
    // ⌥↑: that command's run selected; Enter opens it.
    s.keys("\x1b[1;3A");
    s.wait_for("Enter view", 5);
    assert!(
        row_where(&s, |l| l.contains("Enter view"))
            .1
            .contains("(exit 3)"),
        "{}",
        s.screen()
    );
    s.keys("\r");
    s.wait_for("─ Output", 10);
    s.wait_for("lines --code=3 · exit 3", 10);
    s.keys("\x1b");
    s.wait_for("│ ⬢ aspect", 10);
    s.keys("\x1b");
    s.wait_gone("Enter view", 5);

    // Ctrl+R over the same list: `history`'s block found.
    s.keys("\x15");
    s.keys("\x12");
    s.keys("hist");
    s.wait_for("(search) 'hist': history", 5);
    s.keys("\x1b");
    wait_for_prompt(&s, "", 5);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// Workspaces lists the one the TUI is in first, then the one it left,
/// chosen, so ← ← Enter from the pane goes back, as `cd -` does; the
/// notice names the one left, and the prompt box's border says where it
/// came from (`· from`, where there is room), until it is back in the
/// one it started in, where neither says anything.
#[test]
fn workspaces_put_the_one_left_next_and_choose_it() {
    let here = with_task(DRIVEN);
    let other = with_task(DRIVEN);
    let shared = [
        ("ASPECT_HISTORY_DIR", here.path().join("history")),
        ("HOME", here.path().join("home")),
    ];
    let env: Vec<(&str, &str)> = shared
        .iter()
        .map(|(k, v)| (*k, v.to_str().expect("utf-8 path")))
        .collect();
    for dir in [here.path(), other.path()] {
        let mut s = Session::start(dir, &["lines", "--tui"], &env);
        s.wait_for("Passed lines task", 30);
        wait_for_prompt(&s, "", 30);
        s.keys("\x04");
        let _ = s.exit(30);
    }
    let name = |dir: &tempfile::TempDir| {
        dir.path()
            .file_name()
            .and_then(|n| n.to_str())
            .expect("its name")
            .to_owned()
    };
    let (here_name, other_name) = (name(&here), name(&other));
    let mut s = Session::start(here.path(), &[], &env);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("\x1b[D");
    s.wait_for("← workspaces · → pane", 10);
    s.keys("\x1b[D");
    s.wait_for("Workspaces · 2", 10);
    let order = |s: &Session| -> Vec<String> {
        s.screen()
            .lines()
            .filter(|l| l.contains('│') && (l.contains(&here_name) || l.contains(&other_name)))
            .map(|l| {
                if l.contains(&here_name) {
                    "here"
                } else {
                    "other"
                }
                .to_owned()
            })
            .collect()
    };
    assert_eq!(
        order(&s)[0],
        "here",
        "the one the TUI is in first: {}",
        s.screen()
    );
    s.keys("/");
    s.keys(&other_name);
    s.keys("\r");
    s.keys("\r");
    s.wait_for("commands run here now", 10);
    // The notice names the one left (its end, a long path cut from the
    // left; the border may drop its `from` for the room).
    s.wait_for(&format!("{here_name} · ← ← Enter goes back"), 10);
    wait_for_prompt(&s, "", 10);
    s.keys("\x1b[D");
    s.wait_for("← workspaces · → pane", 10);
    s.keys("\x1b[D");
    s.wait_for("Workspaces · 2", 10);
    assert_eq!(order(&s), ["other", "here"], "{}", s.screen());
    s.keys("\r");
    s.wait_for("commands run here now", 10);
    wait_for_prompt(&s, "", 10);
    // Back where it started: no notice, and the border names no workspace
    // it came from.
    s.wait_gone("switched from", 10);
    assert!(!s.screen().contains("· from "), "{}", s.screen());
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}

/// The run going's view comes back from History exactly as it was left:
/// scrolled up, on the same lines, though another run was opened from
/// History meanwhile; following, still following. A file opened reads its
/// place, never `following`.
#[test]
fn the_run_view_comes_back_from_history_as_it_was_left() {
    let dir = with_task(
        r#"load("@std//time.axl", "sleep")

def _lines(ctx):
    print("done lines")
    return 0

lines = task(implementation = _lines, summary = "x")

def _spills(ctx):
    here = ctx.std.env.current_dir()
    for i in range(100):
        print("spill %d" % i)
    for _ in range(1200):
        if ctx.std.fs.exists(here + "/gate"):
            break
        sleep(50)
    return 0

spills = task(implementation = _spills, summary = "x")
"#,
    );
    let mut s = Session::start(dir.path(), &[], &[]);
    s.wait_for("│ ⬢ aspect", 30);
    s.keys("lines\r");
    s.wait_for("done lines", 30);
    wait_ended(dir.path(), 1, 30);
    wait_for_prompt(&s, "", 30);
    s.keys("spills\r");
    s.wait_for("spill 99", 30);
    let output = |s: &Session| -> Vec<String> {
        s.screen()
            .lines()
            .filter(|l| l.contains("spill "))
            .map(str::to_owned)
            .collect()
    };
    // The Output's rows once they hold still for 300 ms (the header's
    // clock ticks on).
    let steady = |s: &Session| -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(10 * SLOW);
        let (mut last, mut since) = (output(s), Instant::now());
        while since.elapsed() < Duration::from_millis(300) {
            assert!(
                Instant::now() < deadline,
                "never held still:\n{}",
                s.screen()
            );
            std::thread::sleep(Duration::from_millis(50));
            let now = output(s);
            if now != last {
                (last, since) = (now, Instant::now());
            }
        }
        last
    };
    for scrolled in [true, false] {
        // The run going's view, Enter on the prompt that it disables.
        s.keys("\r");
        s.wait_for("─ Output", 10);
        if scrolled {
            s.keys("\x1b[5~");
            s.wait_for("lines up", 5);
        } else {
            // Back to following (its place was kept from the first round).
            s.keys("G");
            s.wait_for("following", 5);
        }
        let before = steady(&s);
        // Back to the pane, History, the ended run opened and left, then
        // the run going opened again from its row.
        s.keys("\x1b");
        s.wait_for("│ ⬢ aspect", 10);
        s.keys("\x1b[D");
        s.wait_for("← workspaces · → pane", 10);
        if s.screen().contains("Main tasks ·") {
            s.keys("f");
        }
        s.wait_for("All tasks · 2", 10);
        s.keys("j");
        s.keys("\r");
        s.wait_for("done lines", 10);
        s.keys("\x1b");
        s.wait_for("All tasks · 2", 10);
        s.keys("k");
        s.keys("\r");
        s.wait_for("─ Output", 10);
        s.wait_for(if scrolled { "lines up" } else { "following" }, 10);
        assert_eq!(steady(&s), before, "scrolled {scrolled}: the same lines");
        s.keys("\x1b");
        s.wait_for("All tasks · 2", 10);
        s.keys("q");
        s.wait_for("│ ⬢ aspect", 10);
    }
    std::fs::write(dir.path().join("gate"), "").expect("gate");
    wait_ended(dir.path(), 2, 30);
    wait_for_prompt(&s, "", 30);
    s.keys("\x04");
    let (code, written) = s.exit(30);
    assert_eq!(code, Some(0), "{written}");
}
