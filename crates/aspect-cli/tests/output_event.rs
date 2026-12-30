//! The `build` task's console processing, for real, against basil.
//!
//! * The `Console` feature's default stages collapse and shorten, its tip
//!   rules emit tips, and Bazel's raw log is kept in a file the summary
//!   names; disabled, the console is Bazel's own.
//! * `output_intercept` hooks answer the lines an `intercept` stage holds. Its
//!   timeout is far longer than a line takes to be answered, so a line nothing
//!   answered would show up unchanged and late: the rewritten output, and how
//!   long each held line took from basil's write to the CLI's output, say the
//!   drain happened.
//! * A cancelled build still forwards what Bazel prints while it winds down.
//! * A console nothing shows gives Bazel a PTY only where there is a size
//!   for it.
//! * A test that finds no test target (Bazel's exit 4) closes on a line that
//!   says so, under every preset, and its history says so too; a command
//!   line Bazel refuses after its stream started (exit 2) names the
//!   command line.
//! * What a build exports to telemetry holds none of the secrets an rc file
//!   gives Bazel.
//! * On the macOS Terminal's pty, each file link's URL is written beside it
//!   and a tip says how to open one, unless `console.write_link_urls` is `never`.

#![cfg(unix)]

mod common;
mod pty;

use common::{base_env, basil_bin};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The `intercept` stage's `timeout_ms`. A held line answered by a hook is
/// out in well under half of it; one nothing answered, only after all of it.
const INTERCEPT_TIMEOUT: Duration = Duration::from_secs(60);

/// The config a case runs under. `no_bes` clears the trait's `build_event`
/// hooks, so the task has no event iterator and no drain loop: every line is
/// answered by `run_output_hooks(until_ended = True)`, which runs for the
/// whole build.
fn config(report: &str, no_bes: bool) -> String {
    let clear = if no_bes {
        "    t.build_start.append(lambda _ctx: t.build_event.clear())\n"
    } else {
        ""
    };
    format!(
        r#"load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    seen = []
    after = []

    def _report():
        ctx.std.fs.create("{report}").write(",".join(seen) + ";" + ",".join(after) + "\n")

    def _note(task_ctx, event):
        seen.append(event.id)
        _report()

    def _after(task_ctx, event):
        after.append(event.id)
        _report()

    def _answer(task_ctx, event):
        if event.id == "secret":
            event.replace("(password elided)")
        elif event.id == "warn":
            event.drop()

    t = ctx.traits[BazelTrait]
    t.output_stages.append(bazel.output.intercept(
        {{"secret": "password", "warn": "^WARNING:", "info": "^INFO: Build"}},
        timeout_ms = {timeout},
    ))
    t.output_intercept.append(_note)
    t.output_intercept.append(_answer)
    t.output_intercept.append(_after)
{clear}    t.extra_flags.append("--scenario=stderr_chatter")
"#,
        timeout = INTERCEPT_TIMEOUT.as_millis(),
    )
}

/// A scratch workspace whose `.aspect/<file>` holds `source(root)`.
fn workspace(file: &str, source: impl FnOnce(&Path) -> String) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    std::fs::write(root.join("MODULE.bazel"), "").unwrap();
    std::fs::write(root.join("MODULE.aspect"), "").unwrap();
    std::fs::create_dir(root.join(".aspect")).unwrap();
    std::fs::write(root.join(".aspect").join(file), source(root)).unwrap();
    dir
}

/// `aspect <task>` in `root`, with basil as Bazel.
fn aspect(root: &Path, task: &str) -> Command {
    let mut cmd = common::aspect_command();
    cmd.arg(task)
        .current_dir(root)
        .env_clear()
        .envs(base_env())
        .env("BAZEL_REAL", basil_bin())
        .env("ASPECT_CREDENTIALS_FILE", root.join("credentials.json"))
        // The task history, where Bazel's raw logs go, of its own.
        .env("ASPECT_HISTORY_DIR", root.join("history"))
        // Not `root` itself, whose `.aspect/` would then load as user config.
        .env("HOME", root.join("home"))
        .stdin(Stdio::null());
    cmd
}

fn epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Run `aspect build` in a fresh workspace; return its stderr and the hooks'
/// report: the ids the first hook saw, `;`, then those the last one saw.
///
/// Each line an intercept holds (`password=…`, answered; `INFO: Build…`,
/// kept) is timed from basil's write of it (`BASIL_STDERR_STAMPS`) to when
/// the CLI's stderr has it: the hold alone, never the CLI's start-up or
/// exit, or anything else the run waits on.
fn run(no_bes: bool) -> (String, String) {
    let dir = workspace("config.axl", |root| {
        config(&root.join("report.txt").display().to_string(), no_bes)
    });
    let report = dir.path().join("report.txt");
    let stamps = dir.path().join("basil-stderr.txt");

    let mut child = aspect(dir.path(), "build")
        .env("BASIL_STDERR_STAMPS", &stamps)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("running aspect build");
    let mut arrived: Vec<(u128, String)> = Vec::new();
    for line in BufReader::new(child.stderr.take().unwrap()).lines() {
        arrived.push((epoch_ms(), line.unwrap_or_default()));
    }
    let status = child.wait().expect("waiting for aspect build");
    let stderr: String = arrived.iter().map(|(_, l)| format!("{l}\n")).collect();
    assert!(status.success(), "aspect build failed:\n{stderr}");

    let written = std::fs::read_to_string(&stamps).unwrap_or_default();
    for (held, shown) in [
        ("password=hunter2 leaked", "(password elided)"),
        (
            "INFO: Build completed successfully",
            "INFO: Build completed successfully",
        ),
    ] {
        let at: u128 = written
            .lines()
            .find_map(|l| l.split_once('\t').filter(|(_, line)| *line == held))
            .and_then(|(ms, _)| ms.parse().ok())
            .unwrap_or_else(|| panic!("basil never wrote {held:?}: {written}"));
        let out = arrived
            .iter()
            .find(|(_, l)| l.contains(shown))
            .map(|(ms, _)| *ms)
            .unwrap_or_else(|| panic!("{shown:?} never came out:\n{stderr}"));
        let held_for = Duration::from_millis(out.saturating_sub(at) as u64);
        assert!(
            held_for < INTERCEPT_TIMEOUT / 2,
            "{held:?} was held {held_for:?}, waiting out its timeout:\n{stderr}"
        );
    }
    let seen = std::fs::read_to_string(&report).unwrap_or_default();
    (stderr, seen.trim().to_string())
}

fn assert_answered(stderr: &str, seen: &str) {
    assert_eq!(
        seen, "warn,warn,secret,info;info",
        "every hook up to the one that answers, and no further: {stderr}"
    );
    assert!(stderr.contains("(password elided)"), "{stderr}");
    assert!(!stderr.contains("hunter2"), "{stderr}");
    assert!(
        !stderr.contains("WARNING: deprecated flag used"),
        "{stderr}"
    );
    assert!(stderr.contains("INFO: Analyzed 1 target"), "{stderr}");
    assert!(
        stderr.contains("INFO: Build completed successfully"),
        "a line no hook answers is kept: {stderr}"
    );
}

#[test]
fn the_build_task_answers_held_lines_through_the_hooks() {
    let (stderr, seen) = run(false);
    assert_answered(&stderr, &seen);
}

#[test]
fn an_intercepting_processor_drains_without_a_build_event_consumer() {
    let (stderr, seen) = run(true);
    assert_answered(&stderr, &seen);
}

/// An `intercept` stage with no hook to answer it is a config mistake: the
/// task ends on its message, with no traceback through the builtin AXL that
/// started Bazel.
#[test]
fn an_intercept_with_no_hook_fails_without_a_traceback() {
    let dir = workspace("config.axl", |_| {
        r#"load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    ctx.traits[BazelTrait].output_stages.append(bazel.output.intercept({"x": "password"}))
"#
        .to_string()
    });
    let out = aspect(dir.path(), "build")
        .output()
        .expect("running aspect build");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "an `intercept` stage holds lines for the `BazelTrait.output_intercept` hooks"
        ),
        "{stderr}"
    );
    for absent in ["error: error:", "Traceback", "invocation.axl"] {
        assert!(!stderr.contains(absent), "{absent:?} in:\n{stderr}");
    }
}

/// `aspect build` in a fresh workspace with basil's `console_noise`
/// scenario, `args` and `env`; its stderr.
fn noisy_build(args: &[&str], env: &[(&str, &str)]) -> (tempfile::TempDir, String) {
    let dir = workspace("config.axl", |_| {
        r#"load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    ctx.traits[BazelTrait].extra_flags.append("--scenario=console_noise")
"#
        .to_string()
    });
    // One file for both streams, as a terminal or `2>&1` gives: only then
    // does a pipe capture ask bazel for the colour its messages are told by.
    let log = dir.path().join("console.txt");
    let file = std::fs::File::create(&log).unwrap();
    let status = aspect(dir.path(), "build")
        .args(args)
        .envs(env.iter().copied())
        .stdout(file.try_clone().unwrap())
        .stderr(file)
        .status()
        .expect("running aspect build");
    let console = std::fs::read_to_string(&log).unwrap();
    assert!(status.success(), "aspect build failed:\n{console}");
    (dir, console)
}

/// A `--color=no` the user's rc sets decides what is shown: the console comes
/// out plain. Bazel is still asked for colour, after it, so the stages still
/// tell its messages apart and collapse them.
#[test]
fn the_users_own_color_choice_stands() {
    let dir = workspace("config.axl", |root| {
        std::fs::write(root.join(".bazelrc"), "common --color=no\n").unwrap();
        r#"load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    ctx.traits[BazelTrait].extra_flags.append("--scenario=console_noise")
"#
        .to_string()
    });
    let log = dir.path().join("console.txt");
    let file = std::fs::File::create(&log).unwrap();
    let status = aspect(dir.path(), "build")
        .stdout(file.try_clone().unwrap())
        .stderr(file)
        .status()
        .expect("running aspect build");
    let console = std::fs::read_to_string(&log).unwrap();
    assert!(status.success(), "{console}");
    assert!(!console.contains('\x1b'), "{console}");
    assert!(console.contains("Aspect hid"), "{console}");
}

/// A `--bazel-flag=--color=…` decides as an rc's does.
#[test]
fn a_color_flag_of_the_users_own_stands() {
    let (_dir, console) = noisy_build(&["--bazel-flag=--color=no"], &[]);
    assert!(console.contains("Aspect hid"), "{console}");
    assert!(!console.contains('\x1b'), "{console}");
}

/// With stdout a pipe of its own, the capture takes it too and strips the
/// colour it asked for from both: the console is processed, and plain.
#[test]
fn a_separate_stdout_is_captured_and_plain() {
    let dir = workspace("config.axl", |_| {
        r#"load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    ctx.traits[BazelTrait].extra_flags.append("--scenario=console_noise")
"#
        .to_string()
    });
    let out = aspect(dir.path(), "build")
        .output()
        .expect("running aspect build");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("Aspect hid"), "{stderr}");
    assert!(!stderr.contains('\x1b'), "{stderr}");
    assert!(!stdout.contains('\x1b'), "{stdout}");
}

#[test]
fn the_console_feature_makes_the_build_console_easier_to_read() {
    let (dir, stderr) = noisy_build(&[], &[]);
    let count = |needle: &str| stderr.matches(needle).count();
    assert_eq!(
        count("errors encountered while analyzing target"),
        2,
        "one shown, one quoted in the summary:\n{stderr}"
    );
    assert_eq!(
        count("Analysis failed"),
        2,
        "a pipe marks no body, so an unindented line under a hidden warning stays, \
         and the two in a row fold: {stderr}"
    );
    assert!(
        stderr.contains("Analysis failed\n(last line repeated 1 more time)\n"),
        "{stderr}"
    );
    for advice in [
        "canonical reproducible form",
        "defined by rule",
        "instantiated at:",
        "Repository rule",
    ] {
        assert!(
            stderr.contains(advice),
            "nothing is dropped by default, {advice:?} included:\n{stderr}"
        );
    }
    assert!(
        stderr.contains("src/a.ts:3:4 from src/a.ts:3:4"),
        "{stderr}"
    );
    assert!(
        stderr.contains("TIP[server-crash] warning: The Bazel server crashed"),
        "{stderr}"
    );
    assert!(
        stderr.contains(
            "TIP[tips-hint] note: Silence tip `server-crash` for yourself with `aspect settings add tips.silence server-crash`, or for everyone with `aspect settings add --repo tips.silence server-crash`; see https://aspect.build/go/cli-tips-silence"
        ),
        "the hint, naming the tip shown:\n{stderr}"
    );
    assert_eq!(
        stderr.matches("TIP[tips-hint]").count(),
        1,
        "the hint once:\n{stderr}"
    );
    assert!(
        stderr.find("TIP[tips-hint]") > stderr.find("TIP[server-crash]"),
        "the hint after the tips:\n{stderr}"
    );
    assert!(
        !stderr.contains("[1 / 2] Compiling"),
        "plain lines show no status line before 5s: {stderr}"
    );
    assert!(
        stderr
            .lines()
            .any(|l| l == "INFO: Aspect hid 2 console lines"),
        "what was hidden, the raw log named by the failure summary:\n{stderr}"
    );
    let summary = stderr
        .lines()
        .find(|l| l.contains(" · Bazel's raw log: "))
        .unwrap_or_else(|| panic!("no summary:\n{stderr}"));
    let pointer = "INFO: Full logs and results: aspect history info ";
    assert_eq!(
        stderr.matches(pointer).count(),
        1,
        "where the whole run is kept, once:\n{stderr}"
    );
    assert!(
        stderr.find(pointer) > stderr.find(summary),
        "after the summary:\n{stderr}"
    );
    assert!(
        stderr
            .contains("  2 more like: WARNING: errors encountered while analyzing target '//:g0'"),
        "{stderr}"
    );
    let log = summary.rsplit(" · Bazel's raw log: ").next().unwrap();
    let history = std::fs::canonicalize(dir.path().join("history")).expect("the history");
    assert!(
        std::fs::canonicalize(log).unwrap().starts_with(&history)
            && log.ends_with("/bazel/1/console.log"),
        "the raw log is the build's own, in the task invocation's history: {log}"
    );
    let group = stderr
        .lines()
        .find_map(|l| l.trim_start().strip_prefix("all 3 in "))
        .unwrap_or_else(|| panic!("no group file named:\n{stderr}"));
    assert_eq!(group, log.replace(".log", ".collapsed-1.log"), "{stderr}");
    let messages = std::fs::read_to_string(group).expect("the group file the summary names");
    assert_eq!(
        messages
            .matches("WARNING: errors encountered while analyzing target")
            .count(),
        3,
        "{messages}"
    );
    let raw = std::fs::read_to_string(log).expect("the raw log the summary names");
    assert_eq!(raw.matches("Analysis failed").count(), 3, "{raw}");
    assert!(raw.contains("/execroot/_main/src/a.ts"), "{raw}");
}

/// The user's own `--curses` decides what is shown, under any profile:
/// `yes` keeps the curses redraws in the output, `no` gives plain lines.
#[test]
fn the_users_own_curses_choice_decides_the_output() {
    let (_dir, stderr) = noisy_build(&["--bazel-flag=--curses=yes"], &[("CLAUDECODE", "1")]);
    assert!(
        stderr.contains("\x1b[1A"),
        "curses kept for an agent that asked:\n{stderr}"
    );
    let (_dir, stderr) = noisy_build(
        &["--bazel-flag=--curses=no", "--console:bazel-view=human"],
        &[],
    );
    assert!(!stderr.contains("\x1b[1A"), "{stderr}");
    assert!(stderr.contains("Aspect hid"), "{stderr}");
}

/// A coding agent gets the `agent` profile: plain lines without Bazel's
/// progress, every test's output kept.
#[test]
fn an_agent_gets_the_agent_profile() {
    let (_dir, stderr) = noisy_build(&[], &[("CLAUDECODE", "1")]);
    assert!(!stderr.contains("[1 / 2] Compiling"), "{stderr}");
    assert!(stderr.contains("assertion a failed"), "{stderr}");
    assert!(stderr.contains("assertion b failed"), "{stderr}");
    assert!(
        stderr.contains("INFO: Aspect hid 2 console lines"),
        "{stderr}"
    );
}

/// The feature runs for every task, so a bad setting warns and the rest of
/// the defaults still apply.
#[test]
fn a_bad_console_setting_warns_instead_of_failing() {
    let (_dir, stderr) = noisy_build(
        &["--console:disable-stage=bogus", "--console:drop-matches=("],
        &[],
    );
    assert!(
        stderr.contains("unknown console stage \"bogus\" is ignored"),
        "{stderr}"
    );
    assert!(
        stderr.contains("console pattern ignored: invalid regex for '('"),
        "{stderr}"
    );
    assert!(
        stderr.contains("INFO: Aspect hid 2 console lines"),
        "{stderr}"
    );
}

/// A rule of the repository's own aggregates its matches over the whole
/// console, and shows one tip at the end from the totals.
#[test]
fn a_tip_rule_aggregates_its_matches() {
    let dir = workspace("config.axl", |_| {
        r#"load("@aspect//traits.axl", "BazelTrait")
load("@aspect//tips.axl", "TIP_SHOW_END", "TIP_SUGGESTION", "TipsTrait", "agg", "on_console_line", "tip_rule")

def config(ctx: ConfigContext):
    ctx.traits[BazelTrait].extra_flags.append("--scenario=console_noise")
    ctx.traits[TipsTrait].rules.append(tip_rule(
        id = "analysis",
        when = on_console_line(r"errors encountered while analyzing target '(?P<target>[^']+)'"),
        aggregate = {"targets": agg.unique("target")},
        show = TIP_SHOW_END,
        severity = TIP_SUGGESTION,
        title = "{{ count }} targets failed analysis",
        body = "{{ targets | join(', ') }}",
    ))
"#
        .to_string()
    });
    let log = dir.path().join("console.txt");
    let file = std::fs::File::create(&log).unwrap();
    let status = aspect(dir.path(), "build")
        .stdout(file.try_clone().unwrap())
        .stderr(file)
        .status()
        .expect("running aspect build");
    let stderr = std::fs::read_to_string(&log).unwrap();
    assert!(status.success(), "{stderr}");
    assert!(
        stderr
            .contains("TIP[analysis] suggestion: 3 targets failed analysis\n  //:g0, //:g1, //:g2"),
        "{stderr}"
    );
    assert_eq!(stderr.matches("TIP[analysis]").count(), 1, "{stderr}");
}

/// A built-in tip silenced by id is not shown; a user's drop applies.
#[test]
fn tips_and_drops_follow_their_settings() {
    let (_dir, stderr) = noisy_build(
        &[
            "--tips:silence=server-crash",
            "--console:drop-matches=indicated that a canonical",
        ],
        &[],
    );
    assert!(!stderr.contains("The Bazel server crashed"), "{stderr}");
    assert!(!stderr.contains("canonical reproducible form"), "{stderr}");
    assert!(
        stderr.contains("INFO: Aspect hid 4 console lines"),
        "{stderr}"
    );
}

/// In Terminal.app each file link's URL is written beside it, in Bazel's
/// lines and the CLI's own, and a tip at the end says how to open one and
/// how to leave these URLs out. `console.write_link_urls` set to `never`, by the
/// command line, `ASPECT_WRITE_LINK_URLS` or the repository's setting,
/// leaves them out, so the tip does not print, and keeps every link and
/// what it opens: a terminal that shows links still gets `editor`'s. A
/// typed `auto` beats the environment, and the user's setting the
/// repository's. A path the `config.axl` prints before the console resolves
/// does not decide for the CLI's lines after it: each follows the setting
/// as it is when written. Its URL counts toward the tip, which prints when
/// it is the only one written out, unless the setting resolves to `never`.
#[test]
fn terminal_app_writes_link_urls_and_the_tip_unless_set_to_never() {
    let dir = workspace("config.axl", |root| {
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.ts"), "").unwrap();
        std::fs::write(
            root.join(".aspect/config.json"),
            r#"{"settings": {"console": {"editor": "vscode"}}}"#,
        )
        .unwrap();
        r#"load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    print("CONFIG-LINE src/a.ts")
    ctx.traits[BazelTrait].extra_flags.append("--scenario=console_noise")
"#
        .to_string()
    });
    let build = |terminal_app: bool, args: &[&str], env: &[(&str, &str)]| {
        let mut cmd = aspect(dir.path(), "build");
        cmd.args(args)
            .env("NO_COLOR", "1")
            .envs(env.iter().copied());
        if terminal_app {
            cmd.env("TERM_PROGRAM", "Apple_Terminal");
        }
        let (status, shown) = pty::run(cmd, (120, 40));
        assert!(status.success(), "{args:?} {env:?}: {status:?}\n{shown}");
        shown
    };
    let settings = |args: &[&str]| {
        let output = aspect(dir.path(), "settings")
            .args(args)
            .output()
            .expect("running aspect settings");
        assert!(output.status.success(), "settings {args:?}: {output:?}");
    };
    let written = |how: &str, shown: &str| {
        assert!(
            shown.contains("src/a.ts\x1b]8;;\x1b\\:3:4 <vscode://file/"),
            "{how}: Bazel's console writes the URL out: {shown}"
        );
        assert!(
            shown.contains("console.log\x1b]8;;\x1b\\ <vscode://file/"),
            "{how}: so does the CLI's own line: {shown}"
        );
        assert!(shown.contains("TIP[terminal-app-links]"), "{how}: {shown}");
        assert!(
            shown.contains(
                "  To leave these URLs out, run `aspect settings set console.write_link_urls never` \
                 (or with `--repo` for everyone in this repository)."
            ),
            "{how}: {shown}"
        );
    };
    let left_out = |how: &str, shown: &str| {
        // The config.axl's own line is written before the console resolves
        // a typed flag; everything after it follows the setting.
        let after = shown
            .split_once("CONFIG-LINE")
            .and_then(|(_, rest)| rest.split_once('\n'))
            .map(|(_, rest)| rest)
            .unwrap_or_else(|| panic!("{how}: no config.axl line: {shown}"));
        assert!(
            after.contains("\x1b]8;;vscode://file/")
                && after.contains("src/a.ts\x1b]8;;\x1b\\:3:4 from")
                && after.contains("console.log\x1b]8;;\x1b\\\r"),
            "{how}: linked to vscode, no URL beside: {shown}"
        );
        assert!(!after.contains(" <vscode://"), "{how}: no URL: {shown}");
        assert!(
            !shown.contains("terminal-app-links"),
            "{how}: no tip: {shown}"
        );
    };
    let never = [("ASPECT_WRITE_LINK_URLS", "never")];

    written("auto", &build(true, &[], &[]));
    left_out(
        "the flag",
        &build(true, &["--console:write-link-urls=never"], &[]),
    );
    left_out("the environment", &build(true, &[], &never));
    written(
        "a typed auto over the environment",
        &build(true, &["--console:write-link-urls=auto"], &never),
    );
    settings(&["set", "--repo", "console.write_link_urls", "never"]);
    left_out("the repository's setting", &build(true, &[], &[]));
    left_out("a terminal that shows links", &build(false, &[], &[]));
    settings(&["set", "console.write_link_urls", "auto"]);
    written(
        "the user's auto over the repository's never",
        &build(true, &[], &[]),
    );

    // A task that links nothing of its own: the config.axl's line is the
    // only one written out.
    std::fs::write(
        dir.path().join(".aspect/config.axl"),
        "def config(ctx: ConfigContext):\n    print(\"CONFIG-LINE src/a.ts\")\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join(".aspect/quiet.axl"),
        "def _impl(ctx):\n    return 0\n\nquiet = task(implementation = _impl, summary = \"x\")\n",
    )
    .unwrap();
    let quiet = |args: &[&str]| {
        let mut cmd = aspect(dir.path(), "quiet");
        cmd.args(args)
            .env("NO_COLOR", "1")
            .env("TERM_PROGRAM", "Apple_Terminal");
        let (status, shown) = pty::run(cmd, (120, 40));
        assert!(status.success(), "{args:?}: {status:?}\n{shown}");
        shown
    };
    let shown = quiet(&[]);
    assert_eq!(
        shown.matches(" <vscode://").count(),
        1,
        "the config.axl's URL alone: {shown}"
    );
    assert!(
        shown.contains("CONFIG-LINE \x1b]8;;vscode://file/")
            && shown.contains("src/a.ts\x1b]8;;\x1b\\ <vscode://file/"),
        "{shown}"
    );
    assert!(
        shown.contains("TIP[terminal-app-links]"),
        "it counts: {shown}"
    );
    let shown = quiet(&["--console:write-link-urls=never"]);
    assert!(
        shown.contains("CONFIG-LINE \x1b]8;;vscode://file/")
            && shown.contains("src/a.ts\x1b]8;;\x1b\\ <vscode://file/"),
        "written before the console resolves the flag: {shown}"
    );
    assert!(
        !shown.contains("terminal-app-links"),
        "never: no tip: {shown}"
    );
}

/// A layout that leaves out Aspect's own lines still shows the end of Bazel's
/// console: the summary and the tips are Bazel's console, not Aspect's lines.
#[test]
fn a_bare_layout_keeps_the_end_of_bazels_console() {
    let (_dir, stderr) = noisy_build(&["--console:template-preset=bare"], &[]);
    assert!(!stderr.contains("Running"), "no header: {stderr}");
    assert!(!stderr.contains("Passed"), "no verdict: {stderr}");
    assert!(
        stderr.contains("INFO: Aspect hid 2 console lines"),
        "{stderr}"
    );
    assert!(
        stderr.contains("TIP[server-crash] 🟡 warning: The Bazel server crashed"),
        "{stderr}"
    );
}

/// Turning the feature off sets aside a chosen layout, too.
#[test]
fn a_disabled_console_feature_takes_the_full_layout() {
    let (_dir, stderr) = noisy_build(
        &["--console:enabled=false", "--console:template-preset=bare"],
        &[],
    );
    assert!(stderr.contains("Running"), "the full header: {stderr}");
    assert!(stderr.contains("Passed"), "the full verdict: {stderr}");
    assert!(!stderr.contains("Aspect hid"), "{stderr}");
}

#[test]
fn a_disabled_console_feature_leaves_the_console_alone() {
    let (_dir, stderr) = noisy_build(&["--console:enabled=false"], &[]);
    assert_eq!(stderr.matches("Analysis failed").count(), 3, "{stderr}");
    assert!(stderr.contains("canonical reproducible form"), "{stderr}");
    assert!(!stderr.contains("Aspect hid"), "{stderr}");
    assert!(!stderr.contains("The Bazel server crashed"), "{stderr}");
}

/// Bazel writes a test's output to stdout and the header above it to
/// stderr. Merged into one file (`2>&1`), they must stay in that order, so
/// the capture takes stdout too.
#[test]
fn merged_output_keeps_bazels_order() {
    let dir = workspace("config.axl", |_| {
        r#"load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    ctx.traits[BazelTrait].extra_flags.append("--scenario=merged_console")
"#
        .to_string()
    });
    let log = dir.path().join("merged.txt");
    let file = std::fs::File::create(&log).unwrap();
    let status = aspect(dir.path(), "build")
        .stdout(file.try_clone().unwrap())
        .stderr(file)
        .status()
        .expect("running aspect build");
    let merged = std::fs::read_to_string(&log).unwrap();
    assert!(status.success(), "{merged}");
    let at = |needle: &str| {
        merged
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} missing from:\n{merged}"))
    };
    let order = [
        at("INFO: From Testing //pkg:t:"),
        at("==== Test output for //pkg:t:"),
        at("failing output"),
        at("FAIL: //pkg:t"),
    ];
    assert!(order.is_sorted(), "out of order:\n{merged}");
}

/// A graceful cancel waits for the client, and the console with it: the
/// cleanup line basil prints after the interrupt is forwarded, under CI's stop
/// sequence, which sends two SIGINTs and leaves the client to finish on its
/// own. The task calls `ctx.bazel.build` itself, the shape most exposed to
/// that.
#[test]
fn a_cancelled_build_forwards_what_bazel_prints_while_it_winds_down() {
    cancel_a_build(false);
}

/// The same behind a wrapper script that runs Bazel as its child rather than
/// `exec` it (as bazelisk, or a `tools/bazel` that does not `exec`): the
/// real client, a grandchild holding the console's PTY, still gets the
/// interrupt and its last line still reaches the console.
#[test]
fn a_cancelled_build_behind_a_wrapper_still_forwards_the_clients_last_line() {
    cancel_a_build(true);
}

/// Cancel a build at basil's prompt and check its wind-down line was
/// forwarded; `wrapped` runs basil behind a shell wrapper.
fn cancel_a_build(wrapped: bool) {
    let dir = workspace("fixture.axl", |_| {
        r#"def _impl(ctx):
    processor = bazel.output.processor(display = "lines")
    build = ctx.bazel.build(
        flags = ["--scenario=stderr_after_interrupt"] + processor.flags,
        output = processor,
    )
    build.wait()
    return 0

cancelled = task(implementation = _impl)
"#
        .to_string()
    });
    let mut cmd = aspect(dir.path(), "cancelled");
    if wrapped {
        let wrapper = dir.path().join("bazel-wrapper.sh");
        // `; status=$?`, so the shell waits on basil rather than exec it.
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\n\"{}\" \"$@\"; status=$?; exit $status\n",
                basil_bin()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        cmd.env("BAZEL_REAL", &wrapper);
    }
    let mut child = cmd
        .env("CI", "true")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawning aspect");
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut seen = String::new();
    while !seen.contains("basil: waiting for interrupt") {
        let mut line = String::new();
        if stderr.read_line(&mut line).expect("reading stderr") == 0 {
            panic!("aspect ended before basil waited:\n{seen}");
        }
        seen.push_str(&line);
    }
    // From the interrupt, not start-up, which a loaded machine slows.
    let interrupted = Instant::now();
    // SAFETY: signalling a child this test spawned and has not reaped.
    assert_eq!(
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) },
        0
    );
    stderr.read_to_string(&mut seen).expect("draining stderr");
    child.wait().expect("waiting for aspect");
    assert!(
        seen.contains("INFO: cleaned up after the interrupt"),
        "the interrupted client's last line was lost:\n{seen}"
    );
    // Well inside the console's linger cap: the stream ended with the client.
    assert!(
        interrupted.elapsed() < Duration::from_secs(30),
        "took {:?}:\n{seen}",
        interrupted.elapsed()
    );
}

/// The temp console folders a run left in `tmp`.
fn temp_consoles(tmp: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(tmp)
        .expect("tmp")
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("aspect-console-")
        })
        .collect()
}

/// `aspect <task> <args>` in a fresh workspace holding `source`, its temp dir
/// a scratch `tmp` of its own: the output, and the temp console folders left.
fn run_in_scratch_tmp(
    source: &str,
    task: &str,
    args: &[&str],
) -> (std::process::Output, Vec<PathBuf>, tempfile::TempDir) {
    let dir = workspace("fixture.axl", |_| source.to_string());
    let tmp = dir.path().join("tmp");
    std::fs::create_dir(&tmp).expect("tmp");
    let out = aspect(dir.path(), task)
        .args(args)
        .env("TMPDIR", &tmp)
        .output()
        .expect("running aspect");
    let left = temp_consoles(&tmp);
    (out, left, dir)
}

/// A task that keeps no history has its build's raw console log in a temp
/// folder it reads while it runs, a post-task hook included. A build that
/// passed with nothing hidden has it removed when the task ends, however the
/// task ends (passing, failing, with an error), and named nowhere; one that
/// failed, or whose console hid lines, keeps it and names it as a kept log is.
#[test]
fn a_task_without_history_keeps_a_temp_console_only_when_it_is_needed() {
    const PLAIN: &str = r#"
def _impl(ctx):
    build = ctx.bazel.build(flags = ["--scenario=" + ctx.args.scenario])
    build.wait()
    log = build.output_log
    if log == None or "/aspect-console-" not in log or not ctx.std.fs.exists(log):
        return 9

    def _read(ctx, outcome):
        ctx.std.fs.read_to_string(log)
        print("HOOK READ %s" % ctx.std.fs.exists(log))

    ctx.hooks.post_task(_read)
    if ctx.args.ending == "error":
        fail("boom")
    return 3 if ctx.args.ending == "failure" else 0

plain = task(implementation = _impl, summary = "x", keep_history = False, args = {
    "scenario": args.string(default = "success"),
    "ending": args.string(default = "ok"),
})
"#;
    for (scenario, ending, kept) in [
        ("success", "ok", false),
        ("success", "failure", false),
        ("success", "error", false),
        ("nonzero_exit", "ok", true),
        ("stderr_chatter", "ok", true),
    ] {
        let case = format!("{scenario}/{ending}");
        let (out, left, _dir) = run_in_scratch_tmp(
            PLAIN,
            "plain",
            &[
                &format!("--scenario={scenario}"),
                &format!("--ending={ending}"),
            ],
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        let want = match ending {
            "ok" => Some(0),
            "failure" => Some(3),
            _ => None,
        };
        match want {
            Some(code) => assert_eq!(out.status.code(), Some(code), "{case}: {stderr}"),
            None => assert!(
                !out.status.success() && stderr.contains("boom"),
                "{case}: {stderr}"
            ),
        }
        assert!(
            stderr.contains("HOOK READ True"),
            "{case}: a post-task hook reads the log: {stderr}"
        );
        if kept {
            assert_eq!(left.len(), 1, "{case}: {stderr}");
            let named = format!("Bazel's raw log: {}", left[0].join("console.log").display());
            assert!(stderr.contains(&named), "{case}: names {named}: {stderr}");
        } else {
            assert_eq!(left, Vec::<PathBuf>::new(), "{case}: {stderr}");
            assert!(!stderr.contains("raw log"), "{case}: {stderr}");
        }
    }
}

/// A build never waited for is never decided on: at the end of the task its
/// temp console folder goes unless its console named the log or hid lines,
/// as nothing else pointed at it.
#[test]
fn a_build_never_waited_for_leaves_no_temp_console() {
    const UNWAITED: &str = r#"
def _impl(ctx):
    ctx.bazel.build(flags = ["--scenario=success"])
    return 0

unwaited = task(implementation = _impl, summary = "x", keep_history = False)
"#;
    let (out, left, _dir) = run_in_scratch_tmp(UNWAITED, "unwaited", &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(left, Vec::<PathBuf>::new(), "{stderr}");
}

/// A task that keeps a history whose build folder cannot be made (a file
/// where the history's `bazel` folder goes) writes its raw log to a temp
/// folder, says so, names it, and leaves it there, with its record's
/// `aspect history info`.
#[test]
fn an_unwritable_history_keeps_and_names_its_temp_console() {
    const BLOCKED: &str = r#"
def _impl(ctx):
    ctx.std.fs.write(ctx.std.history.entry() + "/bazel", "in the way")
    build = ctx.bazel.build(flags = ["--scenario=nonzero_exit"])
    build.wait()
    if not build.output_log_kept: return 9
    return 0

blocked = task(implementation = _impl, summary = "x")
"#;
    let (out, left, _dir) = run_in_scratch_tmp(BLOCKED, "blocked", &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stderr.contains("could not create a history folder"),
        "{stderr}"
    );
    assert_eq!(left.len(), 1, "kept: {stderr}");
    let named = format!("Bazel's raw log: {}", left[0].join("console.log").display());
    assert!(stderr.contains(&named), "names {named}: {stderr}");
    assert!(stderr.contains("aspect history info "), "{stderr}");
}

/// One build both captures its console and keeps its logs: the console's
/// raw log and the kept logs' indexes share its history folder.
#[test]
fn a_build_keeps_its_console_and_its_logs_in_one_folder() {
    let scratch = tempfile::tempdir().expect("temp dir");
    let dir = workspace("fixture.axl", |_| {
        format!(
            r#"def _impl(ctx):
    # A stage that can drop a line, so Bazel's raw log is kept.
    processor = bazel.output.processor(display = "lines", stages = [bazel.output.drop(["^never matches$"])])
    build = ctx.bazel.build(
        flags = ["--scenario=action_and_test_logs", "--basil-scratch={scratch}"] + processor.flags,
        output = processor,
        keep_action_logs = "failed",
        keep_test_logs = "all",
    )
    build.wait()
    return 0

both = task(implementation = _impl)
"#,
            scratch = scratch.path().display()
        )
    });
    let out = aspect(dir.path(), "both")
        .env("CI", "true")
        .output()
        .expect("running aspect");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let entries: Vec<_> = common::history_entries(&dir.path().join("history"))
        .into_iter()
        .filter(|p| p.join("bazel/1").is_dir())
        .collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    let invocation = entries[0].join("bazel/1");
    for name in ["console.log", "actions.json", "testlogs.json"] {
        assert!(
            invocation.join(name).is_file(),
            "{name} missing from {}",
            invocation.display()
        );
    }
    assert!(
        invocation
            .join("actions/pkg/broken/Genrule-1.stderr")
            .is_file()
    );
}

/// On GitHub Actions with `github_groups` a failed build's output, its
/// failure summary included, is in view: the Build phase runs Bazel, so it
/// shows expanded and opens no group, and the Setup group before it ends
/// first.
#[test]
fn a_failed_builds_output_is_in_view_on_github() {
    let dir = workspace("config.axl", |_| {
        r#"load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    ctx.traits[BazelTrait].extra_flags.append("--scenario=nonzero_exit")
"#
        .to_string()
    });
    let out = aspect(dir.path(), "build")
        .arg("--console:github-groups")
        .env("GITHUB_ACTIONS", "true")
        .output()
        .expect("running aspect build");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    // GitHub Actions renders colour, so the lines carry SGR sequences.
    let mut plain = String::with_capacity(stderr.len());
    let mut rest = &*stderr;
    while let Some(at) = rest.find("\x1b[") {
        plain.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        rest = &after[after.find('m').map_or(after.len(), |m| m + 1)..];
    }
    plain.push_str(rest);
    let stderr = plain;
    let lines: Vec<&str> = stderr.lines().collect();
    let at = |line: &str| {
        lines
            .iter()
            .position(|l| l.starts_with(line))
            .unwrap_or_else(|| panic!("{line:?} in:\n{stderr}"))
    };
    let setup = at("::group::Setup");
    let end = lines.iter().rposition(|l| *l == "::endgroup::").unwrap();
    assert!(setup < end, "{stderr}");
    assert!(at("▸ Build") > end, "{stderr}");
    assert!(at("── Failures (1) ──") > end, "{stderr}");
    assert!(
        !lines
            .iter()
            .any(|l| l.starts_with("::group::") && l.ends_with("Build")),
        "{stderr}"
    );
    assert_eq!(
        stderr.matches("::group::").count(),
        stderr.matches("::endgroup::").count(),
        "every group ends: {stderr}"
    );
}

/// A console nothing shows (`display = "none"`) with no terminal anywhere
/// and no `COLUMNS` and `LINES`, as on CI, gives Bazel a pipe, not a PTY
/// with no size; with `COLUMNS` and `LINES` (a full screen running the task
/// as its child), a PTY of that size.
#[test]
fn a_hidden_console_with_no_terminal_is_piped() {
    use std::os::unix::process::CommandExt;
    let dir = workspace("hidden.axl", |root| {
        let report = root.join("feed.txt");
        format!(
            r#"load("@aspect//traits.axl", "BazelTrait")

def _impl(ctx):
    t = ctx.traits[BazelTrait]
    t.output_display = "none"
    seen = []
    t.output_frame.append(lambda ctx, build: seen.extend(build.output_feed()["lines"]))
    build = ctx.bazel.build(flags = ["--scenario=stderr_kind"])
    build.wait()
    ctx.std.fs.write("{report}", "\n".join(seen))
    return 0

hidden = task(implementation = _impl, summary = "x")
"#,
            report = report.display()
        )
    });
    let feed = |sized: bool| {
        let mut cmd = aspect(dir.path(), "hidden");
        if sized {
            cmd.env("COLUMNS", "91").env("LINES", "17");
        }
        // SAFETY: setsid in the child before exec: a session of its own,
        // with no controlling terminal.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let out = cmd.output().expect("aspect hidden");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{stderr}");
        std::fs::read_to_string(dir.path().join("feed.txt")).unwrap_or_default()
    };
    let plain = feed(false);
    assert!(plain.contains("stderr: not a terminal"), "{plain}");
    let sized = feed(true);
    assert!(sized.contains("stderr: a terminal of 91x17"), "{sized}");
}

/// `aspect build` in a fresh workspace as the TUI's bridged child would run
/// it, basil playing `scenario`, the TUI's screen 91x17: its stdout and
/// stderr, what it sent on the bridge, and its `output.ansi`.
fn bridged_build(scenario: &str) -> (String, String, String) {
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    let dir = workspace("config.axl", |_| {
        format!(
            r#"load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    ctx.traits[BazelTrait].extra_flags.append("--scenario={scenario}")
"#
        )
    });
    let (mut read, write) = std::io::pipe().expect("pipe");
    let fd = write.as_raw_fd();
    let mut cmd = common::aspect_command();
    cmd.args(["build", "//..."])
        .current_dir(dir.path())
        .env_clear()
        .envs(base_env())
        .env("BAZEL_REAL", basil_bin())
        .env(
            "ASPECT_CREDENTIALS_FILE",
            dir.path().join("credentials.json"),
        )
        .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
        .env("HOME", dir.path().join("home"))
        .env(
            "ASPECT_BRIDGE",
            format!(
                r#"{{"pid": {}, "fd": 3, "cols": 91, "rows": 17}}"#,
                std::process::id()
            ),
        )
        .stdin(Stdio::null())
        .process_group(0);
    // SAFETY: only dup2 and fcntl, async-signal-safe, between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if fd == 3 {
                libc::fcntl(3, libc::F_SETFD, 0);
            } else {
                libc::dup2(fd, 3);
            }
            Ok(())
        });
    }
    let child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("aspect build");
    drop(cmd);
    drop(write);
    let messages = std::thread::spawn(move || {
        let mut got = String::new();
        let _ = std::io::Read::read_to_string(&mut read, &mut got);
        got
    });
    let output = child.wait_with_output().expect("wait");
    let messages = messages.join().expect("bridge reader");
    let out = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "{out}\n{messages}");
    let ansi = common::history_entries(&dir.path().join("history"))
        .into_iter()
        .map(|e| e.join("output.ansi"))
        .find(|p| p.exists())
        .map(|p| std::fs::read_to_string(p).unwrap())
        .expect("output.ansi");
    (out, messages, ansi)
}

/// A build run as the TUI's bridged child keeps the same record as any run:
/// its `output.ansi` has Bazel's console lines, and none of the bridge's
/// messages, which go to the TUI alone, on the bridge, never its stdout.
#[test]
fn a_bridged_runs_record_has_its_console_and_no_bridge_messages() {
    let (out, messages, ansi) = bridged_build("stderr_chatter");
    let exit = messages
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .next_back()
        .map(|mut m| {
            // When it was sent, which no two runs share.
            assert!(m["ms"].is_u64() && m["epoch_ms"].is_u64(), "{m}");
            let fields = m.as_object_mut().expect("an object");
            fields.remove("ms");
            fields.remove("epoch_ms");
            m
        });
    assert_eq!(
        exit,
        Some(
            serde_json::json!({"t": "exit", "code": 0, "cancelled": false, "closing_line_printed": true})
        ),
        "{messages}"
    );
    assert!(!out.contains(r#""t":"#), "{out}");
    assert!(ansi.contains("Analyzed 1 target"), "{ansi}");
    assert!(!ansi.contains(r#""t":"#), "{ansi}");
}

/// A bridged child's Bazel has a PTY of the size its bridge names.
#[test]
fn a_bridged_childs_bazel_has_the_screens_size() {
    let (_, _, ansi) = bridged_build("stderr_kind");
    assert!(ansi.contains("stderr: a terminal of 91x17"), "{ansi}");
}

/// A fresh workspace whose Bazel, basil, plays `scenario`.
fn scenario_workspace(scenario: &str) -> tempfile::TempDir {
    workspace("config.axl", |_| {
        format!(
            r#"load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    ctx.traits[BazelTrait].extra_flags.append("--scenario={scenario}")
"#
        )
    })
}

/// `aspect test` of patterns that hold no test: Bazel exits 4 having built
/// them, and the task exits 4 too. Its closing line under each preset, and
/// its history (`list` and `info`), say no test target was found, never
/// that it failed to build, and its summary counts what it built.
#[test]
fn a_test_with_no_test_targets_says_so() {
    let dir = scenario_workspace("no_test_targets");
    for (preset, closing) in [
        ("full", "✗ Failed test task (exit 4) in "),
        ("emoji", "✗ Failed test task (exit 4) in "),
        ("compact", "→ ✗ Failed test task (exit 4) in "),
        ("agent", "→ Failed test task (exit 4) in "),
    ] {
        let out = aspect(dir.path(), "test")
            .args(["//pkg:lib", &format!("--console:template-preset={preset}")])
            .output()
            .expect("running aspect test");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(4), "{preset}: {stderr}");
        let line = stderr
            .lines()
            .find(|l| l.starts_with(closing))
            .unwrap_or_else(|| panic!("{preset}: no closing line in\n{stderr}"));
        assert!(
            line.ends_with(" · No test targets found"),
            "{preset}: {line:?}"
        );
        assert!(!stderr.contains("Failed to build"), "{preset}: {stderr}");
        if preset == "full" {
            assert!(
                stderr.contains("\n1 built, 0 failed · 0 tests passed, 0 failed · "),
                "{stderr}"
            );
        }
    }

    let history = |args: &[&str]| {
        let out = aspect(dir.path(), "history")
            .args(args)
            .output()
            .expect("running aspect history");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{args:?}: {stdout}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        stdout
    };
    let listed = history(&["list"]);
    let rows: Vec<&str> = listed
        .lines()
        .filter(|l| l.contains("aspect test //pkg:lib"))
        .collect();
    assert_eq!(rows.len(), 4, "{listed}");
    assert!(
        rows.iter().all(|r| r.contains("  no tests · exit 4  ")),
        "{listed}"
    );
    let id = rows[0].split_whitespace().next().expect("an ID");
    let shown = history(&["info", id]);
    assert!(
        shown.contains(" · no tests · exit 4 · ")
            && shown.contains("test //pkg:lib · no tests · exit 4\n")
            && shown.contains("targets 1 built, 0 failed")
            && !shown.contains("No test targets found"),
        "{shown}"
    );
}

/// Bazel 9 starts the event stream of a command line with an unknown flag,
/// then refuses it and exits 2 with no BuildFinished: the closing line
/// names the command line, not a disconnect.
#[test]
fn a_refused_command_line_says_so() {
    let dir = scenario_workspace("unrecognized_option");
    let out = aspect(dir.path(), "build")
        .arg("//pkg:lib")
        .output()
        .expect("running aspect build");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    let line = stderr
        .lines()
        .find(|l| l.starts_with("✗ Failed build task (exit 2) in "))
        .unwrap_or_else(|| panic!("no closing line in\n{stderr}"));
    assert!(line.ends_with(" · Command line error"), "{line:?}");
}

/// What a Bazel command's flags and rc files hide (a secret header's value)
/// is the run's secret once the command starts: what the task redacts after
/// it (`ctx.std.io.redact`, as its uploads and failure snippets are) and its
/// `output.log` hide it, though neither did before. Whether the CLI renders
/// the rc (`aspect build`) or Bazel reads it itself (a task's own
/// `ctx.bazel.build`, `test`, `query`, `info` or `health_check`, which
/// basil does not, so only the CLI's reading of it can find the rc's
/// value, a file it try-imports that is not UTF-8 included), that of the
/// workspace the command runs in (`directory =`); and an rc set with
/// `use_rc`, its startup flags from then on.
#[test]
fn a_bazel_commands_hidden_values_are_the_runs_secrets() {
    let own = |call: &str| {
        format!(
            r#"
FLAGS = ["--scenario=success", "--remote_header=x-api-key=flagHdr1234567"]

def _impl(ctx):
    print("BEFORE=%s" % ctx.std.io.redact(SEEN))
    {call}
    print("AFTER=%s" % ctx.std.io.redact(SEEN))
    print("raw %s" % SEEN)
    return 0

own = task(implementation = _impl, summary = "A Bazel command of its own")
"#
        )
    };
    let all = "f <REDACTED> r <REDACTED> s subHdr9876543";
    for (task, config, after) in [
        (
            "build",
            r#"load("@aspect//traits.axl", "BazelTrait")

def _after(ctx, code):
    print("AFTER=%s" % ctx.std.io.redact(SEEN))
    print("raw %s" % SEEN)

def config(ctx: ConfigContext):
    t = ctx.traits[BazelTrait]
    t.extra_flags.append("--scenario=success")
    t.extra_flags.append("--remote_header=x-api-key=flagHdr1234567")
    t.build_end.append(_after)
"#
            .to_string(),
            all,
        ),
        (
            "own",
            own("ctx.bazel.build(\"//x\", flags = FLAGS).wait()"),
            all,
        ),
        (
            "own",
            own("ctx.bazel.test(\"//x\", flags = FLAGS).wait()"),
            all,
        ),
        (
            "own",
            own("list(ctx.bazel.query(\"//x\", flags = FLAGS))"),
            all,
        ),
        (
            "own",
            own("ctx.bazel.info(keys = [\"output_base\"])"),
            "f flagHdr1234567 r <REDACTED> s subHdr9876543",
        ),
        (
            "own",
            own("ctx.bazel.health_check()"),
            "f flagHdr1234567 r <REDACTED> s subHdr9876543",
        ),
        (
            "own",
            own(
                "ctx.bazel.use_rc(ctx.bazel.new_rc(startup_flags = [\"--host_jvm_args=-Dapi_token=flagHdr1234567\"]))",
            ),
            "f <REDACTED> r rcHdr7654321 s subHdr9876543",
        ),
        (
            "own",
            own(
                "ctx.bazel.use_rc(ctx.bazel.new_rc(startup_flags = [\"--host_jvm_args=-Dapi_token=flagHdr1234567\"]))\n    ctx.bazel.health_check()",
            ),
            "f <REDACTED> r rcHdr7654321 s subHdr9876543",
        ),
        (
            "own",
            own("ctx.bazel.build(\"//x\", flags = FLAGS, directory = \"sub\").wait()"),
            "f <REDACTED> r rcHdr7654321 s <REDACTED>",
        ),
    ] {
        let file = if task == "build" {
            "config.axl"
        } else {
            "tasks.axl"
        };
        let ws = workspace(file, |_| {
            format!("SEEN = \"f flagHdr1234567 r rcHdr7654321 s subHdr9876543\"\n{config}")
        });
        let root = ws.path();
        // The root `.bazelrc` a task's own commands have Bazel read first
        // try-imports a file that is not UTF-8, which Bazel reads and the
        // CLI renders no rc from: the rc's value after it still counts.
        let rc = "build --remote_header=x-api-key=rcHdr7654321\n";
        let import = "try-import %workspace%/latin1.bazelrc\n";
        let rc = if task == "own" {
            format!("{import}{rc}")
        } else {
            rc.to_string()
        };
        std::fs::write(root.join(".bazelrc"), rc).unwrap();
        std::fs::write(root.join("latin1.bazelrc"), b"# caf\xe9\n").unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/MODULE.bazel"), "").unwrap();
        std::fs::write(
            root.join("sub/.bazelrc"),
            "build --remote_header=x-api-key=subHdr9876543\n",
        )
        .unwrap();
        let mut run = aspect(root, task);
        if task == "build" {
            run.arg("//x");
        }
        let out = run
            .env("BASIL_OUTPUT_BASE", root.join("base"))
            .env("TMPDIR", root)
            .output()
            .expect("aspect");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{task}: {stderr}");
        if task == "own" {
            assert!(
                stderr.contains("BEFORE=f flagHdr1234567 r rcHdr7654321 s subHdr9876543\n"),
                "no secret before the build: {stderr}"
            );
        }
        assert!(
            stderr.contains(&format!("AFTER={after}\n")),
            "{task}: {stderr}"
        );
        let logs: Vec<_> = walk(&root.join("history"))
            .into_iter()
            .filter(|p| p.file_name().is_some_and(|n| n == "output.log"))
            .collect();
        assert_eq!(logs.len(), 1, "{task}: {logs:?}");
        let log = std::fs::read_to_string(&logs[0]).unwrap();
        assert!(
            log.contains(&format!("raw {after}\n")),
            "{task} output.log: {log}"
        );
    }
}

/// Every file under `dir`.
fn walk(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = vec![];
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(walk(&path));
        } else {
            out.push(path);
        }
    }
    out
}

/// What a build exports to telemetry (spans, span events and log records,
/// through the console exporters) holds none of the secrets an rc file
/// gives Bazel: the build's span, the `bazel.flags` event and the spawn's
/// log line show its flags redacted.
#[test]
fn rc_secrets_reach_no_telemetry_exporter() {
    const SECRETS: [&str; 3] = ["otTok1234567", "otHdr7654321", "otUrl1234567"];
    let ws = scenario_workspace("success");
    let root = ws.path();
    std::fs::write(
        root.join(".bazelrc"),
        "build --define=API_TOKEN=otTok1234567\n\
         build --remote_header=x-api-key=otHdr7654321\n\
         build --bes_results_url=https://r.example/i?token=otUrl1234567\n",
    )
    .unwrap();
    let output = aspect(root, "build")
        .args(["//x", "--telemetry:build-events=always"])
        .env("BASIL_COMMAND_LINE", "1")
        .env("BASIL_OUTPUT_BASE", root.join("base"))
        .env("TMPDIR", root)
        .env("ASPECT_DEBUG", "1")
        .env("OTEL_TRACES_EXPORTER", "console")
        .env("OTEL_LOGS_EXPORTER", "console")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("aspect build");
    let exported = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(0), "{exported}");
    for shown in ["span ctx.bazel.build", "API_TOKEN=<REDACTED>", "exec: "] {
        assert!(exported.contains(shown), "{shown} in {exported}");
    }
    for secret in SECRETS {
        assert!(!exported.contains(secret), "{secret} exported: {exported}");
    }
}
