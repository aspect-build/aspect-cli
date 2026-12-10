//! The `Console` feature's presets and templates change only the lines Aspect
//! prints around a task: task output, diagnostics, exit codes and the lifecycle
//! events CI surfaces consume are the same under every layout.
//!
//! The exceptions are `detail()` lines, which the preset (or `verbose`) shows
//! or hides, and `debug()` lines, which only the `debug` verbose level shows;
//! `info()` lines print under every layout.
//!
//! Spawns the real CLI so the feature's args, `config.axl` overrides, the
//! runtime-rendered header and verdict, and the AXL-rendered phase and progress
//! lines are exercised together. That includes where `file_hyperlink_format`
//! comes from: the command line, `ASPECT_FILE_HYPERLINK_FORMAT`, the `editor`
//! in the user's `~/.aspect/config.json` (a temp `$HOME`), the one in the
//! repository's `.aspect/config.json`, or `config.axl`.
//!
//! A task's own preset (`task(console_template_preset = ...)`) takes its place in the
//! precedence below a typed `template_preset`, the task's `task_presets`
//! entry and a `config.axl`'s `template_preset`, unless the task pins it;
//! `answer` prints a passing run's own lines alone and ends any other on its
//! verdict and end-of-run tips, on every CI host, with no log groups.

mod common;
#[cfg(unix)]
mod pty;

use axl_runtime::console::PRESETS;
use common::base_env;
use std::process::Output;

const TASKS: &str = r#"
load("@aspect//private/lib/environment.axl", "debug", "detail", "info", "log_section", "warn")
load("@aspect//private/lib/lifecycle.axl", "Phase", "phases")
load("@aspect//tips.axl", "TIP_SHOW_END", "TIP_SUGGESTION", "add_tip")
load("@aspect//feature/console.axl", "CONSOLE_TEMPLATE_PRESETS")
load("@aspect//gazelle.axl", "up_to_date_line")
load("@aspect//lint.axl", "severity_mark")
load("@aspect//private/lib/failure_records.axl", "failure_records")
load("@aspect//private/lib/failures.axl", "failures")
load("@aspect//private/lib/term_text.axl", "term_text")
load("@std//theme.axl", "theme")

def _impl(ctx):
    ctx.std.io.stdout.write("preset=%s\n" % ctx.console.template_preset)
    warn(ctx.std, "task warning")
    detail(ctx.std, "task detail")
    debug(ctx.std, "task debug")
    info(ctx.std, "task info")
    ph = phases.new(ctx, {})
    ph.update("running", "phase progress", phase = Phase(name = "work"))
    ph.update("running", "heartbeat progress")
    return ph.update(
        "warning" if ctx.args.flag else ("failed" if ctx.args.code else "passed"),
        "final progress",
        phase = Phase(name = "finish"),
        final = True,
        conclusion = "task conclusion",
        exit_code = ctx.args.code,
    )

check = task(
    implementation = _impl,
    summary = "Exercise the console surface.",
    args = {"code": args.int(default = 0), "flag": args.boolean(default = False)},
)

# The same kind in a group, so only the command path tells the two apart.
grouped_check = task(
    implementation = _impl,
    summary = "Exercise the console surface in a group.",
    group = ["fx"],
    kind = "check",
    args = {"code": args.int(default = 0), "flag": args.boolean(default = False)},
)

strict_check = check.alias(defaults = {"flag": True}, summary = "Check, warning on a flag.")

def _section(ctx):
    log_section(ctx, "🚀", "Runner metadata")
    return 0

section = task(implementation = _section, summary = "Open a task-owned Buildkite section.")

def _titled(ctx):
    log_section(ctx, "🚀", "Runner metadata")
    ph = phases.new(ctx, {})
    ph.update("running", "phase progress", phase = Phase(name = "work", emoji = "🔨"))
    return ph.update(
        "failed" if ctx.args.code else "passed",
        "final progress",
        phase = Phase(name = "finish"),
        final = True,
        exit_code = ctx.args.code,
    )

def _twice(ctx):
    ph = phases.new(ctx, {})
    ph.update("running", "phase progress", phase = Phase(name = "work"))
    ph.update("running", "more progress", phase = Phase(name = "work"))
    return 0

twice = task(implementation = _twice, summary = "Send a phase two updates.")

def _marks(ctx):
    for name in ["lint", "release", "dependency", "fix", "reproduce"]:
        print("icon:" + ctx.console.icon(name) + name)
    for severity in ["error", "warning", "info", "other"]:
        print("finding " + severity_mark(ctx, severity) + " " + severity)
    print(up_to_date_line(ctx))
    if ctx.args.unknown:
        ctx.console.icon(ctx.args.unknown)
    return 0

_MARKS_ARGS = {"unknown": args.string(default = "")}

def _answer_marks(ctx):
    print("theme.mark:" + theme.mark("failed"))
    print("console.mark:" + ctx.console.mark("failed"))
    log = "ERROR: build failed\n"
    state = failure_records.new_state(lambda path, n: (log, 0) if path == "/log" else None, None, ctx.std.re.compile(term_text.ANSI))
    state["inv"]["build_finished"] = struct(exit_code = struct(name = "BUILD_FAILURE", code = 8))
    state.update(building = False, bazel_exit = 8, log_path = "/log")
    for line in failures.failure_summary(state, "t-1", False, log_path = "/log", bazel_exit = 8):
        print("summary:" + line)
    return 1

answer_marks = task(
    implementation = _answer_marks,
    summary = "Print the failed mark every way, and a failure summary, then fail, declaring answer.",
    console_template_preset = "answer",
)

marks = task(implementation = _marks, summary = "Print lines led by each named icon and mark.", args = _MARKS_ARGS)

emoji_marks = task(
    implementation = _marks,
    summary = "Print the marks, declaring the emoji preset.",
    console_template_preset = "emoji",
    args = _MARKS_ARGS,
)

pinned_emoji_marks = task(
    implementation = _marks,
    summary = "Print the marks, pinning the emoji preset.",
    console_template_preset = pinned("emoji"),
    args = _MARKS_ARGS,
)

def _presets(ctx):
    ctx.std.io.stdout.write(json.encode(CONSOLE_TEMPLATE_PRESETS))

presets = task(implementation = _presets, summary = "Print the built-in presets' templates.")

def _showcase(ctx):
    log_section(ctx, "🚀", "Runner metadata")
    ph = phases.new(ctx, {})
    ph.update("running", "phase progress", phase = Phase(name = "work", emoji = "🔨"))
    add_tip(ctx, id = "showcase-mid", severity = TIP_SUGGESTION, title = "a tip mid-run", body = "its body")
    add_tip(ctx, id = "showcase-end", severity = TIP_SUGGESTION, title = "a tip at the end", body = "its body", show = TIP_SHOW_END)
    print(ctx.console.icon("lint") + "Linters (1): ruff")
    return ph.update(
        "failed" if ctx.args.code else "passed",
        "final progress",
        phase = Phase(name = "finish"),
        final = True,
        exit_code = ctx.args.code,
    )

showcase = task(
    implementation = _showcase,
    summary = "A section, a phase with an emoji and one without, tips mid-run and at the end, and an icon line.",
    args = {"code": args.int(default = 0)},
)

titled = task(
    implementation = _titled,
    summary = "Open a section of its own, then a phase with an emoji and one without.",
    args = {"code": args.int(default = 0)},
)

def _conclude(ctx):
    return TaskConclusion(exit_code = 0, message = "nothing to do")

def _groups(ctx):
    if ctx.args.hook_group:
        ctx.hooks.post_task(lambda c, _o: c.console.open_group("phase", title = "Late"))
    ph = phases.new(ctx, {})
    ph.open_setup_group()
    info(ctx.std, "before setup")
    if ctx.args.end_early:
        ctx.console.open_group("phase", folded = False, title = "Between")
    ph.update("running", "Running setup", phase = Phase(name = "setup", display_name = "Prepare" if ctx.args.prepare else ""))
    ph.update("running", "bazel progress", phase = Phase(name = "bazel", expanded = True))
    ph.update(
        "running",
        phases.ProgressStyles(body = "Working...", stream = "50% of work"),
        phase = Phase(name = "work"),
    )
    ph.update("running", "heartbeat progress")
    if ctx.args.partial:
        ctx.std.io.stderr.write("partial")
    if ctx.args.child_partial:
        ctx.std.process.command("sh").args(["-c", "printf child-partial >&2"]).stderr("inherit").spawn().wait()
    if ctx.args.early:
        return TaskConclusion(exit_code = ctx.args.code, message = "the reason it stopped") if ctx.args.code else ctx.args.code
    ph.update("running", "wrap progress", phase = Phase(name = "wrap", display_name = "Wrap up", expanded = True))
    if ctx.args.boom:
        fail("boom")
    if ctx.args.cancel:
        ctx.cancellation.root.cancel()
    return ph.update(
        "failed" if ctx.args.code else ("warning" if ctx.args.flag else "passed"),
        "final progress",
        final = True,
        exit_code = ctx.args.code,
    )

def _report(ctx):
    ph = phases.new(ctx, {})
    info(ctx.std, "working")
    return ph.update("passed", "done", final = True)

report = task(implementation = _report, summary = "Report through a handle, with no phases.")

groups = task(
    implementation = _groups,
    summary = "Exercise GitHub Actions groups.",
    keep_history = True,
    args = {
        "code": args.int(default = 0),
        "early": args.boolean(default = False),
        "flag": args.boolean(default = False),
        "partial": args.boolean(default = False),
        "child_partial": args.boolean(default = False),
        "hook_group": args.boolean(default = False),
        "end_early": args.boolean(default = False),
        "prepare": args.boolean(default = False),
        "boom": args.boolean(default = False),
        "cancel": args.boolean(default = False),
    },
)

conclude = task(implementation = _conclude, summary = "End with an exit message.")

def _twins(ctx):
    ph = phases.new(ctx, {})
    ph.update("running", "working", phase = Phase(name = "a", display_name = "Same"))
    ph.update("running", "working", phase = Phase(name = "b", display_name = "Same"))
    return 0

twins = task(implementation = _twins, summary = "Two phases titled alike.")

def _late_tip(ctx):
    add_tip(ctx, id = "reply-late", severity = TIP_SUGGESTION, title = "a tip after the end", body = "its body")

def _late_end_tip(ctx):
    add_tip(ctx, id = "reply-late-end", severity = TIP_SUGGESTION, title = "an end-of-run tip after the end", body = "its body", show = TIP_SHOW_END)

def _reply(ctx):
    if ctx.args.phase:
        ph = phases.new(ctx, {})
        ph.update("running", "phase progress", phase = Phase(name = "work"))
    if ctx.args.tip:
        add_tip(ctx, id = "reply-tip", severity = TIP_SUGGESTION, title = "a tip at the end", body = "its body", show = TIP_SHOW_END)
    if ctx.args.mid_tip:
        add_tip(ctx, id = "reply-mid", severity = TIP_SUGGESTION, title = "a tip mid-run", body = "its body")
    if ctx.args.late_tip:
        ctx.defer(_late_tip, ctx)
    if ctx.args.late_end_tip:
        ctx.defer(_late_end_tip, ctx)
    ctx.std.io.stdout.write("preset=%s\n" % ctx.console.template_preset)
    print("the answer")
    if ctx.args.boom:
        fail("boom")
    if ctx.args.cancel:
        ctx.cancellation.root.cancel()
    if ctx.args.flag:
        return TaskConclusion(exit_code = 0, flagged = True)
    return ctx.args.code

_REPLY_ARGS = {
    "code": args.int(default = 0),
    "phase": args.boolean(default = False),
    "tip": args.boolean(default = False),
    "mid_tip": args.boolean(default = False),
    "late_tip": args.boolean(default = False),
    "late_end_tip": args.boolean(default = False),
    "boom": args.boolean(default = False),
    "cancel": args.boolean(default = False),
    "flag": args.boolean(default = False),
}

reply = task(implementation = _reply, summary = "Print an answer.", console_template_preset = "answer", args = _REPLY_ARGS)

split_reply = task(
    implementation = _reply,
    summary = "Print an answer, per audience.",
    console_template_preset = {"human": "answer", "agent": "bare"},
    args = _REPLY_ARGS,
)

pinned_reply = task(
    implementation = _reply,
    summary = "Print an answer, pinned bare.",
    console_template_preset = pinned("bare"),
    args = _REPLY_ARGS,
)

plain_reply = task(implementation = _reply, summary = "Print an answer, framed.", args = _REPLY_ARGS)

passthrough_conclude = task(
    implementation = _conclude,
    summary = "End with an exit message, leaving its passthrough flags unclaimed.",
    args = {"rest": args.passthrough(position = "post_command")},
)
"#;

/// Writes every lifecycle event to stdout, so a layout that hid one would show.
const OBSERVE: &str = r#"
load("@aspect//feature/buildkite_annotations.axl", "BuildkiteAnnotations")
load("@aspect//private/lib/lifecycle.axl", "Phases")

def _observe(ctx, update):
    ctx.std.io.stdout.write("event:%s:%s\n" % (update.status, update.final))

def config(ctx):
    ctx.features[BuildkiteAnnotations].args.enabled = False
    ctx.traits[Phases].task_update.append(_observe)
"#;

const EVENTS: &str = "event:running:False\nevent:running:False\n";

/// Run `aspect <args>` in a scratch workspace with `tasks.axl` and a
/// `config.axl` of `OBSERVE` followed by `config_body` (statements run inside
/// `config(ctx)`), under an empty `$HOME` so no user-level `config.axl`
/// applies.
fn run(config_body: &str, args: &[&str], buildkite: bool) -> Output {
    run_with_env(config_body, args, buildkite, &[])
}

/// [`run`] with `env` added to the CLI's environment.
fn run_with_env(config_body: &str, args: &[&str], buildkite: bool, env: &[(&str, &str)]) -> Output {
    run_with_files(config_body, args, buildkite, env, &[])
}

/// [`run_with_env`] with `files` written first, each at its path relative to
/// the workspace (`home/` is `$HOME`).
fn run_with_files(
    config_body: &str,
    args: &[&str],
    buildkite: bool,
    env: &[(&str, &str)],
    files: &[(&str, &str)],
) -> Output {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut cmd = command_in(dir.path(), config_body, args, buildkite, env, files);
    let output = cmd
        .output()
        .unwrap_or_else(|e| panic!("running `aspect {}`: {e}", args.join(" ")));
    dir.close().expect("removing temp dir");
    output
}

/// The command [`run_with_files`] runs, its scratch workspace `dir`.
fn command_in(
    dir: &std::path::Path,
    config_body: &str,
    args: &[&str],
    buildkite: bool,
    env: &[(&str, &str)],
    files: &[(&str, &str)],
) -> std::process::Command {
    std::fs::write(dir.join("MODULE.aspect"), "").expect("MODULE.aspect");
    let aspect = dir.join(".aspect");
    std::fs::create_dir(&aspect).expect(".aspect");
    for (path, content) in files {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("parent dir");
        std::fs::write(&path, content).expect("file");
    }
    std::fs::write(aspect.join("tasks.axl"), TASKS).expect("tasks.axl");
    let config = format!(
        "load(\"@aspect//feature/console.axl\", \"Console\", \"CONSOLE_TEMPLATE_PRESETS\")\n{OBSERVE}{}",
        config_body
            .lines()
            .map(|l| format!("    {l}\n"))
            .collect::<String>()
    );
    std::fs::write(aspect.join("config.axl"), config).expect("config.axl");
    let mut cmd = common::aspect_command();
    cmd.args(args)
        .current_dir(dir)
        .env_clear()
        .envs(base_env())
        .env("ASPECT_CLI_CACHE", dir.join("cache"))
        .env("HOME", dir.join("home"));
    if buildkite {
        cmd.env("BUILDKITE", "true");
    }
    cmd.envs(env.iter().copied());
    cmd
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// The task's own output, its `info` line and the lifecycle events, which no
/// layout touches, and its `detail` line, which only the layouts that show
/// detail lines print.
fn assert_task_behaviour(output: &Output, preset: &str, code: i32) {
    let err = stderr(output);
    assert_eq!(output.status.code(), Some(code), "{err}");
    let status = if code == 0 { "passed" } else { "failed" };
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("preset={preset}\n{EVENTS}event:{status}:True\n"),
        "{err}"
    );
    assert!(err.contains("task warning"), "{err}");
    assert!(err.contains(": task info"), "{preset}: {err}");
    assert_eq!(
        err.contains(": task detail"),
        matches!(preset, "full" | "emoji"),
        "{preset}: {err}"
    );
}

/// `text` without its SGR sequences.
fn without_colour(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("\x1b[") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 2..];
        let end = after.find('m').map_or(after.len(), |m| m + 1);
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// `full`, the default, gives each phase a heading and its updates `▹` lines
/// under it, with no emoji, and opens no log groups: an empty
/// `GITHUB_ACTIONS` is not GitHub Actions, and on GitHub Actions groups are
/// off until asked for.
#[test]
fn full_lays_out_headings_and_updates_in_a_plain_log() {
    for env in [
        &[][..],
        &[("GITHUB_ACTIONS", "")][..],
        &[("GITHUB_ACTIONS", "true")][..],
    ] {
        let output = run_with_env("", &["check", "--code", "3"], false, env);
        assert_task_behaviour(&output, "full", 3);
        let err = without_colour(&stderr(&output));
        assert!(
            err.lines().any(|l| l.starts_with("▸ Running check")),
            "{env:?}: {err}"
        );
        for block in [
            "\n\n▸ Work\n▹ phase progress\n▹ heartbeat progress\n",
            "\n\n▸ Finish\n▹ final progress\n",
            "\n\n✗ Failed check",
            " (exit 3) in ",
        ] {
            assert!(err.contains(block), "{env:?}: {block:?} in\n{err}");
        }
        assert!(err.contains(" · task conclusion"), "{env:?}: {err}");
        for gone in [
            "→",
            "🎬",
            "❌",
            "✅",
            ":aspect:",
            "::group::",
            "::endgroup::",
        ] {
            assert!(!err.contains(gone), "{env:?}: {gone} in\n{err}");
        }
    }
}

/// The console lines of a `groups` run with `env`: its group commands,
/// headings, updates and verdict, the verdict cut before its timing and the
/// task's generated label (`groups-<words> [groups]`) left out.
fn github_groups(args: &[&str], env: &[(&str, &str)]) -> (i32, Vec<String>) {
    let output = run_with_env("", args, false, env);
    let err = without_colour(&stderr(&output));
    let lines = err
        .lines()
        .filter(|l| {
            ["::", "▸ ", "▹ ", "✓ ", "✗ ", "■ "]
                .iter()
                .any(|p| l.starts_with(p))
        })
        .map(|l| {
            let l = l.split(" in ").next().unwrap_or(l);
            if l.starts_with("▹ ") {
                return l.to_owned();
            }
            l.split(' ')
                .filter(|w| !w.starts_with("groups") && *w != "[groups]")
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect();
    (output.status.code().expect("an exit code"), lines)
}

/// On GitHub Actions with `github_groups` each phase that shows collapsed
/// opens a log group, titled by its phase's title and escaped as a workflow
/// command value, its first update a line in it; a phase that
/// shows expanded (`Phase.expanded`) ends the open group and prints in view,
/// as Buildkite's `+++` section is. The Setup group opens as the task asks
/// (`ph.open_setup_group()`), so what prints before the `setup` phase lands
/// in it. The runtime ends the last group as the task ends (passed, flagged,
/// failed or cancelled, with a final update or without one), so nothing the
/// step runs next lands in it.
#[test]
fn full_on_github_actions_groups_the_phases_that_show_collapsed() {
    let github = &[("GITHUB_ACTIONS", "true")][..];
    let output = run_with_env("", &["groups", "--console:github-groups"], false, github);
    let err = without_colour(&stderr(&output));
    let setup = err.find("::group::Setup").expect("a Setup group");
    assert!(err[setup..].contains(": before setup"), "{err}");
    let lead = [
        "▸ Running",
        "::group::Setup",
        "▹ Running setup",
        "::endgroup::",
        "▸ Bazel",
        "▹ bazel progress",
        "::group::Work",
        "▹ 50% of work",
        "▹ heartbeat progress",
    ];
    let finished = [
        "::endgroup::",
        "▸ Wrap up",
        "▹ wrap progress",
        "▹ final progress",
    ];
    let cases: &[(&[&str], i32, &[&str], &[&str])] = &[
        (&[], 0, &finished, &["✓ Passed"]),
        (&["--code", "3"], 3, &finished, &["✗ Failed (exit 3)"]),
        (&["--flag"], 0, &finished, &["✓ Flagged"]),
        (
            &["--code", "3", "--cancel"],
            3,
            &finished,
            &["■ Cancelled (exit 3)"],
        ),
        (&["--early"], 0, &["::endgroup::"], &["✓ Passed"]),
        (
            &["--early", "--code", "3"],
            3,
            &["::endgroup::"],
            &["✗ Failed (exit 3)"],
        ),
    ];
    for (args, code, middle, verdict) in cases {
        let args = [&["groups", "--console:github-groups"][..], args].concat();
        let want: Vec<String> = lead
            .iter()
            .chain(middle.iter())
            .chain(verdict.iter())
            .map(|l| l.to_string())
            .collect();
        assert_eq!(github_groups(&args, github), (*code, want), "{args:?}");
    }
}

/// `expand_groups` and `collapse_groups` override a phase's own
/// `Phase.expanded` by id, on both hosts, `collapse_groups` winning: an
/// expanded or collapsed Buildkite section, no group or a group on GitHub.
#[test]
fn expand_and_collapse_groups_override_a_phases_own_choice() {
    let flags = [
        "--console:expand-group=work",
        "--console:collapse-group=bazel",
    ];
    let output = run("", &[&["groups"][..], &flags].concat(), true);
    let err = without_colour(&stderr(&output));
    assert!(err.lines().any(|l| l == "--- ▸ Bazel"), "{err}");
    assert!(err.lines().any(|l| l == "+++ ▸ Work"), "{err}");
    let args = [&["groups", "--console:github-groups"][..], &flags].concat();
    let (_, lines) = github_groups(&args, &[("GITHUB_ACTIONS", "true")]);
    assert!(lines.iter().any(|l| l == "::group::Bazel"), "{lines:?}");
    assert!(lines.iter().any(|l| l == "▸ Work"), "{lines:?}");
    assert!(
        !lines
            .iter()
            .any(|l| l.starts_with("::group::") && l.ends_with("Work")),
        "{lines:?}"
    );
    let both = run(
        "",
        &[
            "groups",
            "--console:expand-group=bazel",
            "--console:collapse-group=bazel",
        ],
        true,
    );
    let err = without_colour(&stderr(&both));
    assert!(err.lines().any(|l| l == "--- ▸ Bazel"), "{err}");
}

/// GitHub draws its own triangle before every log group, so on GitHub
/// Actions with `github_groups` no preset leads a group's title with `▸`: a
/// collapsed phase's group is titled by the phase alone (`::group::Setup`),
/// under `emoji` led by its emoji (`::group::🔧 Setup`, `::group::🔨 Work`). What GitHub shows in
/// view keeps the glyph: a phase shown expanded (`▸ Bazel`), and every
/// phase without `github_groups` (`▸ Setup`).
#[test]
fn github_actions_group_titles_leave_the_glyph_to_github() {
    let github = &[("GITHUB_ACTIONS", "true")][..];
    for preset in ["full", "emoji", "compact", "agent"] {
        let flag = format!("--console:template-preset={preset}");
        let (_, lines) = github_groups(&["groups", "--console:github-groups", &flag], github);
        let setup = if preset == "emoji" {
            "::group::🔧 Setup"
        } else {
            "::group::Setup"
        };
        for title in [setup, "::group::Work"] {
            assert!(lines.iter().any(|l| l == title), "{preset}: {lines:?}");
        }
        assert!(
            !lines.iter().any(|l| l.starts_with("::group::▸")),
            "{preset}: {lines:?}"
        );
        if matches!(preset, "full" | "emoji") {
            assert!(lines.iter().any(|l| l == "▸ Bazel"), "{preset}: {lines:?}");
        }
    }
    let emoji = raw_group_lines(&without_colour(&stderr(&run_with_env(
        "",
        &[
            "titled",
            "--console:template-preset=emoji",
            "--console:github-groups",
        ],
        false,
        github,
    ))));
    assert!(emoji.iter().any(|l| l == "::group::🔨 Work"), "{emoji:?}");
    assert!(
        !emoji.iter().any(|l| l.starts_with("::group::▸")),
        "{emoji:?}"
    );
    let (_, in_view) = github_groups(&["groups"], github);
    for line in ["▸ Setup", "▸ Bazel", "▸ Work"] {
        assert!(in_view.iter().any(|l| l == line), "{line}: {in_view:?}");
    }
    assert!(
        !in_view.iter().any(|l| l.starts_with("::")),
        "no groups without github_groups: {in_view:?}"
    );
}

/// A failed task (a hard error or a non-zero exit) shows its last phase's
/// group expanded where `expand_last_phase_group_on_failure` asks, by default
/// on Buildkite only: `^^^ +++` re-opens a collapsed Buildkite section before
/// the outcome's opens, and GitHub Actions' last group is left unclosed, which
/// GitHub shows expanded as the step fails, with what prints after the task's
/// code in it (no post-task hook opens a group of its own). A flagged or
/// passing task ends its group as ever, so nothing the step runs next lands in
/// it.
#[test]
fn a_failed_task_expands_its_last_group_where_asked() {
    let collapse = "--console:collapse-group=wrap";
    let buildkite = |args: &[&str]| {
        let output = run("", &[&["groups", collapse][..], args].concat(), true);
        without_colour(&stderr(&output))
    };
    // `^^^ +++` re-opens the collapsed Wrap up section: the marker is the
    // next section line after it.
    let reopened = |err: &str| {
        let sections: Vec<&str> = err
            .lines()
            .filter(|l| l.starts_with("--- ") || l.starts_with("+++ ") || *l == "^^^ +++")
            .collect();
        let wrap = sections.iter().position(|l| l.starts_with("--- ▸ Wrap up"));
        wrap.is_some_and(|i| sections.get(i + 1) == Some(&"^^^ +++"))
    };
    let marked = |err: &str| err.lines().any(|l| l == "^^^ +++");
    let err = buildkite(&["--code", "3"]);
    assert!(reopened(&err), "on by default on Buildkite: {err}");
    assert!(
        err.contains("\n^^^ +++\n+++ ✗ Failed\n"),
        "the outcome's section opens after the marker: {err}"
    );
    let err = buildkite(&["--code", "3", "--cancel"]);
    assert!(
        err.contains("\n^^^ +++\n+++ ■ Cancelled\n"),
        "a cancelled run's outcome reads as the TUI does: {err}"
    );
    let err = buildkite(&["--boom"]);
    assert!(reopened(&err), "a hard error is a failure too: {err}");
    let marker = err.find("^^^ +++").unwrap();
    assert!(
        err[marker..].contains("boom"),
        "the error prints in view: {err}"
    );
    let err = buildkite(&[
        "--code",
        "3",
        "--console:expand-last-phase-group-on-failure=false",
    ]);
    assert!(!marked(&err), "{err}");
    let err = buildkite(&["--flag"]);
    assert!(!marked(&err), "a flagged task did not fail: {err}");
    assert!(err.contains("\n+++ ✓ Flagged\n"), "{err}");
    let err = buildkite(&[]);
    assert!(!marked(&err));
    assert!(err.contains("\n+++ ✓ Passed\n"), "{err}");
    let err = buildkite(&["--code", "3", "--console:buildkite-groups=false"]);
    assert!(
        !marked(&err) && !err.contains("--- "),
        "no groups, no marker: {err}"
    );

    // The group a run leaves open, if any: the last group command's.
    let github = &[("GITHUB_ACTIONS", "true")][..];
    let left_open = |args: &[&str]| -> Option<String> {
        let args = [&["groups", "--console:github-groups", collapse][..], args].concat();
        let (_, lines) = github_groups(&args, github);
        let last = lines
            .iter()
            .rev()
            .find(|l| l.starts_with("::group::") || *l == "::endgroup::")
            .unwrap_or_else(|| panic!("a group command: {lines:?}"));
        last.strip_prefix("::group::")
            .map(|t| t.split(" · ").next().unwrap().to_owned())
    };
    let on = "--console:expand-last-phase-group-on-failure";
    assert_eq!(left_open(&["--code", "3", on]).as_deref(), Some("Wrap up"));
    assert_eq!(left_open(&["--boom", on]).as_deref(), Some("Wrap up"));
    assert_eq!(
        left_open(&["--early", "--code", "3", on]).as_deref(),
        Some("Work"),
        "an exit message prints in the group it exited in"
    );
    assert_eq!(
        left_open(&["--code", "3"]),
        None,
        "off by default on GitHub Actions"
    );
    assert_eq!(
        left_open(&["--flag", on]),
        None,
        "a flagged task's step passes"
    );
    assert_eq!(left_open(&[on]), None);
    assert_eq!(
        left_open(&["--hook-group", "--code", "3", on]).as_deref(),
        Some("Wrap up"),
        "a post-task hook opens no group after the kept one"
    );
}

/// Phase expansion is the Console feature's (`expand_groups`): the
/// BuildkiteAnnotations feature takes no expand-phase flag, and the command
/// line refuses one.
#[test]
fn buildkite_annotations_takes_no_expand_phase_flag() {
    let output = run(
        "",
        &["check", "--buildkite-annotations:expand-phase=work"],
        true,
    );
    assert!(!output.status.success(), "{}", stderr(&output));
}

/// A task without phases opens no groups, whether it makes a handle or not,
/// so a caller can wrap it in a group of its own.
#[test]
fn a_task_without_phases_opens_no_github_groups() {
    for task in ["conclude", "report"] {
        let output = run_with_env(
            "",
            &[task, "--console:github-groups"],
            false,
            &[("GITHUB_ACTIONS", "true")],
        );
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        assert!(
            !stderr(&output).contains("::"),
            "{task}: {}",
            stderr(&output)
        );
    }
}

/// A setup phase titled otherwise than the early Setup group reopens it with
/// its own title, so a task's `display_name` shows, its first update in it.
#[test]
fn a_setup_phase_of_its_own_title_reopens_the_early_group() {
    let output = run_with_env(
        "",
        &["groups", "--prepare", "--console:github-groups"],
        false,
        &[("GITHUB_ACTIONS", "true")],
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let err = without_colour(&stderr(&output));
    assert!(
        err.contains("::endgroup::\n::group::Prepare\n▹ Running setup\n"),
        "{err}"
    );
    let early = err.find("::group::Setup\n").expect("the early group");
    let own = err.find("::group::Prepare\n").expect("its own group");
    assert!(early < own, "{err}");
}

/// A group command goes to the CI log only: the task's recorded output keeps
/// the task's lines, and a group's title as a plain line for the heading it
/// stands in for, but no `::group::` or `::endgroup::`, so a history replayed
/// in a later step (`aspect history info`) does not fold its log.
#[test]
fn group_commands_stay_out_of_the_tasks_history() {
    let history = tempfile::tempdir().expect("history dir");
    let dir = history.path().to_str().expect("a UTF-8 path");
    let env = [("GITHUB_ACTIONS", "true"), ("ASPECT_HISTORY_DIR", dir)];
    let output = run_with_env("", &["groups", "--console:github-groups"], false, &env);
    assert!(
        stderr(&output).contains("::group::Work"),
        "{}",
        stderr(&output)
    );
    let mut recorded = String::new();
    let mut read = 0;
    for run in common::history_entries(history.path()) {
        for name in ["output.log", "output.ansi"] {
            if let Ok(text) = std::fs::read_to_string(run.join(name)) {
                recorded.push_str(&text);
                read += 1;
            }
        }
    }
    assert_eq!(read, 2, "the run's output.log and output.ansi");
    assert!(recorded.contains("heartbeat progress"), "{recorded}");
    assert!(
        recorded.contains("\n▸ Work\n"),
        "a group's title stands in for its heading: {recorded}"
    );
    assert!(recorded.contains("50% of work\n"), "{recorded}");
    assert!(!recorded.contains("::group::"), "{recorded}");
    assert!(!recorded.contains("::endgroup::"), "{recorded}");
}

/// A workflow command starts a line of its own, as GitHub reads one only at
/// a line's start: a group a task, or a child given stderr itself, leaves
/// mid-line still ends.
#[test]
fn a_group_ends_on_a_line_of_its_own() {
    let output = run_with_env(
        "",
        &["groups", "--early", "--partial", "--console:github-groups"],
        false,
        &[("GITHUB_ACTIONS", "true")],
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let err = without_colour(&stderr(&output));
    assert!(err.contains("partial\n::endgroup::\n"), "{err}");

    // A child given stderr itself leaves its line where the CLI cannot see.
    let output = run_with_env(
        "",
        &[
            "groups",
            "--early",
            "--child-partial",
            "--console:github-groups",
        ],
        false,
        &[("GITHUB_ACTIONS", "true")],
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let err = without_colour(&stderr(&output));
    assert!(err.contains("child-partial\n::endgroup::\n"), "{err}");
}

/// The `setup` phase continues the Setup group opened for it ahead of time,
/// or, where something ended that group meanwhile, opens it again.
#[test]
fn the_setup_phase_reopens_an_early_group_something_ended() {
    let github = &[("GITHUB_ACTIONS", "true")][..];
    let (_, kept) = github_groups(&["groups", "--console:github-groups"], github);
    assert_eq!(
        kept[1..4],
        ["::group::Setup", "▹ Running setup", "::endgroup::"],
        "{kept:?}"
    );
    let args = ["groups", "--end-early", "--console:github-groups"];
    let (_, reopened) = github_groups(&args, github);
    assert_eq!(
        reopened[1..5],
        [
            "::group::Setup",
            "::endgroup::",
            "::group::Setup",
            "▹ Running setup"
        ],
        "{reopened:?}"
    );
}

/// No group opens once the task's own code has returned: a post-task hook's
/// lines print with the outcome, after every phase's group, on GitHub Actions
/// and on Buildkite alike.
#[test]
fn a_post_task_hook_opens_no_group() {
    let args = ["groups", "--hook-group", "--console:github-groups"];
    let (code, lines) = github_groups(&args, &[("GITHUB_ACTIONS", "true")]);
    assert_eq!(code, 0);
    assert_eq!(
        lines.last().map(String::as_str),
        Some("✓ Passed"),
        "{lines:?}"
    );
    assert!(!lines.iter().any(|l| l.contains("Late")), "{lines:?}");
    let err = without_colour(&stderr(&run("", &["groups", "--hook-group"], true)));
    assert!(!err.contains("Late"), "{err}");
}

/// A task that exits while a group is open has its exit message printed
/// after the runtime ends that group, where GitHub shows it.
#[test]
fn an_exit_message_prints_outside_the_github_group() {
    let output = run_with_env(
        "",
        &[
            "groups",
            "--early",
            "--code",
            "3",
            "--console:github-groups",
        ],
        false,
        &[("GITHUB_ACTIONS", "true")],
    );
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let err = without_colour(&stderr(&output));
    let end = err.rfind("::endgroup::").expect("the last group ends");
    let message = err.find("the reason it stopped").expect("the exit message");
    assert!(end < message, "{err}");
}

/// GitHub's groups off (the default, or false on the command line or in
/// `config.axl`) and `buildkite_groups` set to false lay the task out as in a
/// plain log, headings and all.
#[test]
fn log_groups_turn_off_on_either_host() {
    let github = &[("GITHUB_ACTIONS", "true")][..];
    for (config, flag) in [
        ("", ""),
        ("", "--console:github-groups=false"),
        ("ctx.features[Console].args.github_groups = False", ""),
    ] {
        let args: Vec<&str> = ["groups", flag]
            .into_iter()
            .filter(|a| !a.is_empty())
            .collect();
        let output = run_with_env(config, &args, false, github);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        let err = without_colour(&stderr(&output));
        assert!(!err.contains("::group::"), "{config}{flag}: {err}");
        assert!(
            err.contains("\n\n▸ Work\n▹ 50% of work\n"),
            "{config}{flag}: {err}"
        );
    }
    for (config, flag) in [
        ("", "--console:buildkite-groups=false"),
        ("ctx.features[Console].args.buildkite_groups = False", ""),
    ] {
        let args: Vec<&str> = ["check", flag]
            .into_iter()
            .filter(|a| !a.is_empty())
            .collect();
        let output = run(config, &args, true);
        assert_task_behaviour(&output, "full", 0);
        let err = without_colour(&stderr(&output));
        assert!(
            !err.lines()
                .any(|l| l.starts_with("--- ") || l.starts_with("+++ ")),
            "{config}{flag}: {err}"
        );
        assert!(
            err.contains("\n\n▸ Work\n▹ phase progress\n"),
            "{config}{flag}: {err}"
        );
    }
}

/// On Buildkite `full` opens a section per phase, titled by its heading,
/// `▸ <title>`; its updates, the first included, are `▹` lines inside it. The
/// outcome opens the last section expanded, the verdict line under it.
#[test]
fn full_on_buildkite_opens_a_section_per_phase() {
    let output = run("", &["check"], true);
    assert_task_behaviour(&output, "full", 0);
    let err = without_colour(&stderr(&output));
    let sections: Vec<&str> = err
        .lines()
        .filter(|l| l.starts_with("--- ") || l.starts_with("+++ ") || l.starts_with("^^^"))
        .collect();
    assert_eq!(sections.len(), 4, "{err}");
    assert!(sections[0].starts_with("--- ▸ Running check"), "{err}");
    assert_eq!(sections[1], "--- ▸ Work", "{err}");
    assert_eq!(sections[2], "--- ▸ Finish", "{err}");
    assert!(err.contains("--- ▸ Work\n▹ phase progress\n"), "{err}");
    assert_eq!(sections[3], "+++ ✓ Passed", "{err}");
    let outcome = &err[err.find("+++ ✓ Passed").unwrap()..];
    assert!(
        outcome.contains("\n✓ Passed check-") && outcome.contains("· task conclusion"),
        "the verdict line follows the outcome's heading: {err}"
    );
    assert!(err.lines().any(|l| l == "▹ heartbeat progress"), "{err}");
    assert!(
        !err.contains("::group::"),
        "no GitHub Actions groups: {err}"
    );
    let task =
        &err[err.find(sections[0]).expect("the task's section")..err.find(sections[3]).unwrap()];
    assert!(!task.contains("\n\n"), "no blank lines: {task:?}");
}

/// `emoji` on a terminal: `full`'s lines with an emoji on the header
/// (`▸ 🎬 Running`) and on a phase that has one (`▸ Work` has none),
/// `full`'s `▹` updates under each heading, its first included, and
/// `full`'s verdict (`✗ Failed`).
#[test]
fn emoji_lays_out_a_terminal_with_emojis() {
    let output = run(
        "",
        &["check", "--console:template-preset=emoji", "--code", "3"],
        false,
    );
    assert_task_behaviour(&output, "emoji", 3);
    let err = stderr(&output);
    assert!(err.starts_with("▸ 🎬 Running check task\n"), "{err}");
    for line in [
        "\n\n▸ Work\n▹ phase progress\n▹ heartbeat progress\n",
        "\n\n▸ Finish\n▹ final progress\n",
        "\n\n✗ Failed check task (exit 3) in ",
    ] {
        assert!(err.contains(line), "{line:?} in\n{err}");
    }
}

/// `plain` is gone, on the command line and in `config.axl` alike, and the
/// error says what took its place.
#[test]
fn plain_is_refused_naming_full_and_emoji() {
    const REMOVED_PLAIN: &str = r#"template preset "plain" was removed: "full" is the layout without emojis, and "emoji" the one with them"#;
    for (config, args) in [
        ("", &["check", "--console:template-preset=plain"][..]),
        (
            r#"ctx.features[Console].args.template_preset = "plain""#,
            &["check"][..],
        ),
        (
            r#"ctx.features[Console].args.task_presets = {"check": "plain"}"#,
            &["check"][..],
        ),
    ] {
        let output = run(config, args, false);
        let err = stderr(&output);
        assert_ne!(output.status.code(), Some(0), "{config} {args:?}: {err}");
        assert!(err.contains(REMOVED_PLAIN), "{config} {args:?}: {err}");
        if !config.is_empty() {
            assert!(
                !err.contains("--console:template-preset"),
                "a config.axl setting names no flag: {err}"
            );
        }
        assert!(
            output.stdout.is_empty(),
            "the task must not have run: {err}"
        );
    }
}

/// The runtime checks the preset's name, so the flag lists no values of its
/// own; its help names each preset, in the runtime's order, and no other.
#[test]
fn the_feature_offers_exactly_the_runtimes_presets() {
    let output = common::aspect_command()
        .args(["feature", "console"])
        .env_clear()
        .envs(base_env())
        .output()
        .expect("running `aspect feature console`");
    let help = String::from_utf8_lossy(&output.stdout);
    let mut lines = help
        .lines()
        .skip_while(|l| !l.contains("--console:template-preset"));
    let flag: String = lines
        .next()
        .into_iter()
        .chain(lines.take_while(|l| !l.contains("--console:")))
        .collect::<Vec<_>>()
        .join(" ");
    let at = |name: &str| flag.find(&format!("'{name}'"));
    let mut last = 0;
    for preset in PRESETS.map(|p| p.name) {
        let here = at(preset).unwrap_or_else(|| panic!("{preset} not in:\n{flag}"));
        assert!(here >= last, "{preset} out of order in:\n{flag}");
        last = here;
    }
    assert_eq!(at("plain"), None, "{flag}");
    assert!(!flag.contains("[possible values"), "{flag}");
}

/// On Buildkite every preset that renders an outcome opens it expanded, so
/// it stays open after a phase that ran Bazel opened its own group
/// expanded; `answer` and `bare`, which leave a passing run's outcome
/// blank, open no section at all.
#[test]
fn every_preset_opens_the_verdict_expanded_on_buildkite() {
    for preset in ["full", "emoji", "compact", "agent", "answer", "bare"] {
        let flag = format!("--console:template-preset={preset}");
        let output = run("", &["check", &flag], true);
        assert_task_behaviour(&output, preset, 0);
        let err = stderr(&output);
        let last = err
            .lines()
            .filter(|l| l.starts_with("--- ") || l.starts_with("+++ "))
            .last();
        match preset {
            "answer" | "bare" => assert_eq!(last, None, "{preset}: {err}"),
            _ => assert!(
                last.is_some_and(|l| l.starts_with("+++ ")),
                "{preset}: {err}"
            ),
        }
    }
}

#[test]
fn every_preset_keeps_task_output_events_and_exit_codes() {
    for preset in PRESETS.map(|p| p.name) {
        for code in ["0", "3"] {
            let flag = format!("--console:template-preset={preset}");
            let output = run("", &["check", &flag, "--code", code], false);
            assert_task_behaviour(&output, preset, code.parse().unwrap());
        }
    }
}

#[test]
fn a_recap_max_under_one_is_refused() {
    for value in ["0", "-3"] {
        let flag = format!("--console:recap-max={value}");
        let output = run("", &["check", &flag], false);
        let err = stderr(&output);
        assert_eq!(output.status.code(), Some(1), "{value}: {err}");
        assert!(
            err.contains(&format!(
                "{flag}: the most failures the summary lists must be 1 or more"
            )),
            "{value}: {err}"
        );
    }
}

#[test]
fn compact_prints_the_verdict_alone() {
    let output = run(
        "",
        &["check", "--console:template-preset=compact", "--code", "3"],
        false,
    );
    let err = stderr(&output);
    for gone in ["Running", "phase progress", "heartbeat progress", "Work"] {
        assert!(!err.contains(gone), "{gone}: {err}");
    }
    let verdict: Vec<&str> = err.lines().filter(|l| l.contains("Failed")).collect();
    assert_eq!(verdict.len(), 1, "{err}");
    assert!(
        verdict[0].starts_with("→ ✗ Failed check task (exit 3) in "),
        "{err}"
    );
    assert!(verdict[0].ends_with(" · task conclusion"), "{err}");
}

#[test]
fn bare_prints_nothing_of_aspects_own() {
    let output = run(
        "",
        &["check", "--console:template-preset=bare", "--code", "3"],
        false,
    );
    let err = stderr(&output);
    assert_eq!(
        err.trim(),
        "WARNING: task warning\nINFO: task info",
        "{err}"
    );
}

/// On Buildkite `agent` and `compact` title their header and phases as
/// `full` does, so a failure re-opens the last and heads the outcome's;
/// `bare`, every line blank, opens none but still re-opens whatever
/// section is open.
#[test]
fn buildkite_sections_open_only_where_a_preset_renders_them() {
    for (preset, want) in [
        (
            "compact",
            &["--- ▸ Running ", "--- ▸ ", "--- ▸ ", "^^^ +++", "+++ "][..],
        ),
        ("bare", &["^^^ +++"][..]),
        (
            "agent",
            &["--- ▸ Running ", "--- ▸ ", "--- ▸ ", "^^^ +++", "+++ "][..],
        ),
    ] {
        let flag = format!("--console:template-preset={preset}");
        let output = run("", &["check", &flag, "--code", "3"], true);
        assert_task_behaviour(&output, preset, 3);
        let err = without_colour(&stderr(&output));
        let sections: Vec<&str> = err
            .lines()
            .filter(|l| l.starts_with("--- ") || l.starts_with("+++ ") || *l == "^^^ +++")
            .collect();
        assert_eq!(sections.len(), want.len(), "{preset}: {err}");
        for (line, start) in sections.iter().zip(want) {
            assert!(line.starts_with(start), "{preset}: {line:?} in {err}");
        }
        assert!(!err.contains("heartbeat progress"), "{preset}: {err}");
    }
}

#[test]
fn config_templates_override_the_preset_then_task_templates() {
    let output = run(
        r#"ctx.features[Console].args.template_preset = "bare"
ctx.features[Console].args.templates = {
    "header": "start {{ task.path }}",
    "progress": "· {{ text }}",
}
ctx.features[Console].args.task_templates = {
    "check": {"verdict": "{{ verdict }} {{ exit_code }} {{ phases | map(attribute='name') | join(',') }}"},
}"#,
        &["check", "--code", "3"],
        false,
    );
    assert_task_behaviour(&output, "bare", 3);
    let err = stderr(&output);
    let lines: Vec<&str> = err.lines().collect();
    assert_eq!(
        lines,
        [
            "start check",
            "WARNING: task warning",
            "INFO: task info",
            "· heartbeat progress",
            "failed 3 init,work,finish"
        ],
        "{err}"
    );
}

#[test]
fn a_cli_preset_beats_the_config_preset() {
    let output = run(
        r#"ctx.features[Console].args.template_preset = "bare""#,
        &["check", "--console:template-preset=compact"],
        false,
    );
    assert_task_behaviour(&output, "compact", 0);
    assert!(
        stderr(&output).contains("→ ✓ Passed check task"),
        "{}",
        stderr(&output)
    );
}

/// A preset typed for one run is what the user asked to see, so it beats a
/// task's `task_presets` entry too.
#[test]
fn a_cli_preset_beats_task_presets() {
    let output = run(
        r#"ctx.features[Console].args.task_presets = {"check": "bare"}"#,
        &["check", "--console:template-preset=full"],
        false,
    );
    assert_task_behaviour(&output, "full", 0);
    assert!(
        stderr(&output).contains("▹ heartbeat progress"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn a_template_that_cannot_compile_fails_before_the_task_runs() {
    let output = run(
        r#"ctx.features[Console].args.task_templates = {"check": {"verdict": "{% if %}"}}"#,
        &["check"],
        false,
    );
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(
        err.contains(r#"task_templates["check"]["verdict"] does not compile"#),
        "{err}"
    );
    assert!(
        output.stdout.is_empty(),
        "the task must not have run: {err}"
    );
}

#[test]
fn a_misnamed_slot_is_refused() {
    let output = run(
        r#"ctx.features[Console].args.task_templates = {"check": {"verdcit": "x"}}"#,
        &["check"],
        false,
    );
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(1), "{err}");
    assert!(
        err.contains(r#"task_templates["check"]: "verdcit" is not a slot; did you mean "verdict"? Expected one of banner, header, phase, progress, verdict, outcome, section, tip"#),
        "{err}"
    );
}

/// A user-level `config.axl` reaches every repo, so naming a task only some of
/// them define must not break the others.
#[test]
fn an_entry_for_a_task_this_repo_lacks_is_ignored() {
    let output = run(
        r#"ctx.features[Console].args.task_templates = {"deploy": {"verdict": "deployed"}}
ctx.features[Console].args.task_presets = {"deploy": "bare"}"#,
        &["check"],
        false,
    );
    assert_task_behaviour(&output, "full", 0);
    let err = stderr(&output);
    assert!(err.contains("✓ Passed check task"), "{err}");
    assert!(!err.contains("deployed"), "{err}");
    assert!(!err.contains("names no task here"), "{err}");
}

/// A key a slip away from a task here is most likely a typo, so it is named
/// once, whichever args carry it, on `Console` and on a CI surface alike, and
/// under the header, so on Buildkite it lands in the task's section.
#[test]
fn a_near_miss_task_key_is_warned_about_once() {
    let output = run(
        r#"ctx.features[Console].args.task_templates = {"chek": {"verdict": "x"}, "fx chek": {"verdict": "y"}}
ctx.features[Console].args.task_presets = {"chek": "bare", "strict-chek": "bare"}
ctx.features[BuildkiteAnnotations].args.enabled = True
ctx.features[BuildkiteAnnotations].args.task_presets = {"fx chekc": "full"}"#,
        &["check"],
        false,
    );
    assert_task_behaviour(&output, "full", 0);
    let err = stderr(&output);
    let header = err
        .find("Running check")
        .unwrap_or_else(|| panic!("no header in:\n{err}"));
    for warning in [
        r#"Console task_presets["chek"] and task_templates["chek"] name no task here; did you mean "check"?"#,
        r#"Console task_templates["fx chek"] names no task here; did you mean "fx check"?"#,
        r#"Console task_presets["strict-chek"] names no task here; did you mean "strict-check"?"#,
        r#"BuildkiteAnnotations task_presets["fx chekc"] names no task here; did you mean "fx check"?"#,
    ] {
        assert_eq!(err.matches(warning).count(), 1, "{warning}\n{err}");
        assert!(err.find(warning) > Some(header), "{warning}\n{err}");
    }
}

/// A preset with a blank header still prints the warning, first thing, on
/// Buildkite too, where the blank header opens no section.
#[test]
fn a_near_miss_warning_prints_under_a_blank_header() {
    for buildkite in [false, true] {
        let output = run(
            r#"ctx.features[Console].args.task_presets = {"chek": "bare"}"#,
            &["check", "--console:template-preset=bare"],
            buildkite,
        );
        assert_task_behaviour(&output, "bare", 0);
        let err = stderr(&output);
        let lines: Vec<&str> = err.lines().collect();
        let at = lines
            .iter()
            .position(|l| {
                l.ends_with(
                    r#"Console task_presets["chek"] names no task here; did you mean "check"?"#,
                )
            })
            .unwrap_or_else(|| panic!("no warning in:\n{err}"));
        assert_eq!(at, 0, "{buildkite}: {err}");
        assert!(!err.contains("--- "), "{buildkite}: {err}");
    }
}

#[test]
fn a_template_that_fails_to_render_falls_back_to_its_preset_with_one_warning() {
    let output = run(
        r#"ctx.features[Console].args.templates = {"phase": "{{ text.missing.deeper }}"}"#,
        &["check"],
        false,
    );
    assert_task_behaviour(&output, "full", 0);
    let err = stderr(&output);
    assert_eq!(
        err.matches("Console template for \"phase\" failed to render")
            .count(),
        1,
        "{err}"
    );
    assert!(err.contains("▸ Work\n▹ phase progress"), "{err}");
    assert!(err.contains("▸ Finish\n▹ final progress"), "{err}");
}

#[test]
fn a_flagged_task_renders_as_flagged() {
    let output = run(
        r#"ctx.features[Console].args.templates = {"verdict": "{{ verdict }} {{ glyph }} {{ verb }}"}"#,
        &["check", "--flag"],
        false,
    );
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert_eq!(err.lines().last(), Some("flagged ✓ Flagged"), "{err}");
}

#[test]
fn a_phase_template_titles_its_buildkite_section() {
    let output = run(
        r#"ctx.features[Console].args.templates = {"phase": "P {{ title }}"}"#,
        &["check"],
        true,
    );
    assert_task_behaviour(&output, "full", 0);
    let err = stderr(&output);
    assert!(err.lines().any(|l| l == "--- P Work"), "{err}");
    assert!(err.lines().any(|l| l == "--- P Finish"), "{err}");
}

#[test]
fn disabling_the_feature_keeps_the_full_layout() {
    let output = run(
        r#"ctx.features[Console].enabled = False
ctx.features[Console].args.template_preset = "bare""#,
        &["check"],
        false,
    );
    let err = stderr(&output);
    assert!(err.contains("▸ Running check task"), "{err}");
    assert!(err.contains("▹ heartbeat progress"), "{err}");
}

/// The Workflows runner sections open through `log_section`: a folded group on
/// Buildkite, and on GitHub Actions with groups on, titled alike under `full`
/// and `compact` and with its icon where the console shows icons, under
/// `emoji` or a `show_icons` theme; elsewhere, or with groups off, they print
/// nothing, as their callers head them already.
#[test]
fn a_task_owned_log_section_follows_the_preset() {
    for (preset, title) in [
        ("emoji", "--- 🚀 Runner metadata"),
        ("full", "--- Runner metadata"),
        ("compact", "--- Runner metadata"),
    ] {
        let flag = format!("--console:template-preset={preset}");
        let output = run("", &["section", &flag], true);
        let err = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{err}");
        assert!(err.lines().any(|l| l == title), "{preset}: {err}");
    }

    let output = run("", &["section"], false);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(!err.contains("Runner metadata"), "off Buildkite: {err}");

    let output = run("", &["section", "--console:buildkite-groups=false"], true);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(!err.contains("Runner metadata"), "sections off: {err}");

    let github = &[("GITHUB_ACTIONS", "true")][..];
    let (_, lines) = github_groups(&["section", "--console:github-groups"], github);
    assert!(
        lines.iter().any(|l| l == "::group::Runner metadata"),
        "{lines:?}"
    );
    let (_, lines) = github_groups(
        &[
            "section",
            "--console:github-groups",
            "--console:template-preset=emoji",
        ],
        github,
    );
    assert!(
        lines.iter().any(|l| l == "::group::🚀 Runner metadata"),
        "{lines:?}"
    );
    let output = run_with_env("", &["section"], false, github);
    assert!(!stderr(&output).contains("Runner metadata"), "groups off");

    let theme = r#"{"settings": {"theme": "lit", "themes": {"lit": {"extends": "aspect-dark", "show_icons": true}}}}"#;
    let files = [(USER_CONFIG_JSON, theme)];
    let colour = ("CLICOLOR_FORCE", "1");
    let bk = run_with_files("", &["section"], true, &[colour], &files);
    let bk = without_colour(&stderr(&bk));
    assert!(bk.lines().any(|l| l == "--- 🚀 Runner metadata"), "{bk}");
    let gh = run_with_files(
        "",
        &["section", "--console:github-groups"],
        false,
        &[colour, github[0]],
        &files,
    );
    let gh = without_colour(&stderr(&gh));
    assert!(
        gh.lines().any(|l| l == "::group::🚀 Runner metadata"),
        "{gh}"
    );
}

/// `emoji`'s verdict is `full`'s, its timings with the phases' emoji:
/// `✓ Passed … · 🔨 Work 0ms · Finish 0ms` where `full` prints
/// `· Work 0ms · Finish 0ms`.
#[test]
fn emojis_verdict_is_fulls_with_the_phases_emoji() {
    let verdict = |preset: &str| {
        let flag = format!("--console:template-preset={preset}");
        let err = without_colour(&stderr(&run(
            "",
            &["titled", &flag, "--task:timing-summary=short"],
            false,
        )));
        err.lines()
            .find(|l| l.starts_with("✓ Passed titled task"))
            .unwrap_or_else(|| panic!("{preset}: no verdict in\n{err}"))
            .to_owned()
    };
    let emoji = verdict("emoji");
    let full = verdict("full");
    assert!(emoji.contains(" · 🔨 Work "), "{emoji}");
    assert!(emoji.contains(" · Finish "), "{emoji}");
    assert!(!emoji.contains(" — "), "{emoji}");
    let strip = |l: &str| {
        l.split(' ')
            .filter(|w| !is_duration(w))
            .collect::<Vec<_>>()
            .join(" ")
    };
    assert_eq!(strip(&emoji).replace("🔨 ", ""), strip(&full));
}

/// A phase continues the group opened for it ahead of time by its id, plain
/// title and first update, whatever the layout draws around them: under
/// `emoji` the early Setup section is the only one, the `setup` phase's update
/// in it. A layout that titles every phase alike, or another phase of the same
/// title, still opens a group of its own.
#[test]
fn buildkite_groups_follow_phases_not_rendered_titles() {
    let output = run("", &["groups", "--console:template-preset=emoji"], true);
    let err = without_colour(&stderr(&output));
    let setup: Vec<&str> = err
        .lines()
        .filter(|l| (l.starts_with("--- ") || l.starts_with("+++ ")) && l.contains("Setup"))
        .collect();
    assert_eq!(setup.len(), 1, "{err}");
    assert!(setup[0].starts_with("--- "), "{err}");
    let before = err.find("before setup").expect("pre-setup output");
    assert!(err.find(setup[0]).unwrap() < before, "{err}");

    let config = r#"ctx.features[Console].args.templates = {"phase": "Step"}"#;
    let err = without_colour(&stderr(&run(config, &["groups"], true)));
    let steps: Vec<&str> = err.lines().filter(|l| l.ends_with(" Step")).collect();
    assert_eq!(
        steps,
        ["--- Step", "+++ Step", "--- Step", "+++ Step"],
        "{err}"
    );

    // Two phases titled alike are two groups.
    let err = without_colour(&stderr(&run("", &["twins"], true)));
    let twins = err.lines().filter(|l| *l == "--- ▸ Same").count();
    assert_eq!(twins, 2, "{err}");
    let github = &[("GITHUB_ACTIONS", "true")][..];
    let (_, lines) = github_groups(&["twins", "--console:github-groups"], github);
    let twins = lines.iter().filter(|l| *l == "::group::Same").count();
    assert_eq!(twins, 2, "{lines:?}");
}

/// Flags a task leaves unclaimed fail an otherwise passing run, reported after
/// its exit message, which keeps the severity of the code the task ended on:
/// on Buildkite both print under the outcome's heading.
#[test]
fn unclaimed_flags_fail_a_run_after_its_own_message() {
    let output = run("", &["passthrough-conclude", "--jobs=8"], true);
    let err = without_colour(&stderr(&output));
    assert_eq!(output.status.code(), Some(2), "{err}");
    let heading = err.find("\n+++ ✗ Failed\n").expect("the outcome's heading");
    let message = err
        .find("INFO: nothing to do")
        .expect("the exit message, at INFO");
    let flags = err
        .find("ERROR: the flag --jobs=8")
        .expect("the unclaimed flag");
    assert!(heading < message && message < flags, "{err}");
}

/// `task_presets` picks one task's preset, and a command-path entry tells a
/// grouped task from a top-level one of the same kind.
#[test]
fn task_presets_pick_a_preset_by_kind_or_command_path() {
    let config = r#"ctx.features[Console].args.templates = {"progress": "everyone"}
ctx.features[Console].args.task_presets = {"check": "bare", "fx check": "compact"}"#;
    let top = run(config, &["check"], false);
    assert_task_behaviour(&top, "bare", 0);
    assert_eq!(
        stderr(&top).trim(),
        "WARNING: task warning\nINFO: task info",
        "{}",
        stderr(&top)
    );

    let grouped = run(config, &["fx", "check"], false);
    assert_task_behaviour(&grouped, "compact", 0);
    let err = stderr(&grouped);
    assert!(err.contains("→ ✓ Passed fx check task in "), "{err}");
    assert!(!err.contains("Running"), "{err}");
}

/// Under a coding agent the default layout is `agent`; a preset chosen on the
/// command line or in `config.axl`, even `full`, keeps detection out.
#[test]
fn a_coding_agent_gets_the_agent_layout_unless_a_preset_is_chosen() {
    let agent = [("CLAUDECODE", "1")];
    let output = run_with_env("", &["check", "--code", "3"], false, &agent);
    assert_task_behaviour(&output, "agent", 3);
    let err = stderr(&output);
    for gone in ["Running", "phase progress", "❌", "🎬"] {
        assert!(!err.contains(gone), "{gone}: {err}");
    }
    let verdict: Vec<&str> = err.lines().filter(|l| l.contains("Failed")).collect();
    assert_eq!(verdict.len(), 1, "{err}");
    assert!(
        verdict[0].starts_with("→ Failed check task (exit 3) in "),
        "{err}"
    );

    let configured = run_with_env(
        r#"ctx.features[Console].args.template_preset = "full""#,
        &["check"],
        false,
        &agent,
    );
    assert_task_behaviour(&configured, "full", 0);

    let typed = run_with_env(
        "",
        &["check", "--console:template-preset=emoji"],
        false,
        &agent,
    );
    assert_task_behaviour(&typed, "emoji", 0);

    let per_task = run_with_env(
        r#"ctx.features[Console].args.task_presets = {"check": "compact"}"#,
        &["check"],
        false,
        &agent,
    );
    assert_task_behaviour(&per_task, "compact", 0);
}

/// A user-level `~/.aspect/config.axl` that sets `template_preset` keeps
/// detection out as a repository's does.
#[test]
fn a_user_level_preset_beats_coding_agent_detection() {
    let home = tempfile::tempdir().expect("temp home");
    let aspect = home.path().join(".aspect");
    std::fs::create_dir(&aspect).expect("~/.aspect");
    std::fs::write(
        aspect.join("config.axl"),
        "load(\"@aspect//feature/console.axl\", \"Console\")\n\ndef config(ctx):\n    ctx.features[Console].args.template_preset = \"full\"\n",
    )
    .expect("~/.aspect/config.axl");
    let home = home.path().to_str().expect("utf-8 home");
    let output = run_with_env(
        "",
        &["check"],
        false,
        &[("CLAUDECODE", "1"), ("HOME", home)],
    );
    assert_task_behaviour(&output, "full", 0);
}

#[test]
fn verbose_overrides_the_preset() {
    let shown = |config: &str, args: &[&str]| {
        let output = run(config, args, false);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        stderr(&output).contains("INFO: task detail")
    };
    assert!(shown(
        "",
        &[
            "check",
            "--console:template-preset=bare",
            "--console:verbose"
        ]
    ));
    assert!(!shown("", &["check", "--console:verbose=false"]));
    let hidden = "ctx.features[Console].args.verbose = False";
    assert!(!shown(hidden, &["check"]));
    assert!(shown(hidden, &["check", "--console:verbose=true"]));
}

/// A `debug()` line prints only at the `debug` level, however that is chosen,
/// and once: `ASPECT_DEBUG=1` adds no raw log record beside it.
#[test]
fn debug_lines_print_only_at_the_debug_level() {
    let count = |config: &str, args: &[&str], env: &[(&str, &str)]| {
        let output = run_with_env(config, args, false, env);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        stderr(&output).matches("DEBUG: task debug").count()
    };
    assert_eq!(count("", &["check"], &[]), 0);
    assert_eq!(count("", &["check", "--console:verbose"], &[]), 0);
    assert_eq!(count("", &["check", "--console:verbose=debug"], &[]), 1);
    assert_eq!(count("", &["check"], &[("ASPECT_VERBOSE", "debug")]), 1);
    assert_eq!(count("", &["check"], &[("ASPECT_DEBUG", "1")]), 1);
    let config = r#"ctx.features[Console].args.verbose = "debug""#;
    assert_eq!(count(config, &["check"], &[]), 1);
    assert_eq!(
        count(config, &["check"], &[("ASPECT_VERBOSE", "false")]),
        0,
        "the environment beats config.axl"
    );
    assert_eq!(
        count(
            "",
            &["check", "--console:verbose=false"],
            &[("ASPECT_DEBUG", "1")]
        ),
        0,
        "the command line beats the environment"
    );
}

/// The runtime's own debug records (`trace!`) print as `DEBUG:` lines at the
/// `debug` level, like AXL's, once each.
#[test]
fn runtime_debug_records_print_as_debug_lines() {
    let count = |env: &[(&str, &str)]| {
        let output = run_with_env("", &["check"], false, env);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        stderr(&output).matches("module @aspect at ").count()
    };
    assert_eq!(count(&[]), 0);
    assert_eq!(count(&[("ASPECT_VERBOSE", "debug")]), 1);
    assert_eq!(count(&[("ASPECT_DEBUG", "1")]), 1);
}

/// A `debug()` record reaches a log exporter whatever the level:
/// `OTEL_LOGS_EXPORTER=console` prints it raw without a `DEBUG:` line.
#[test]
fn a_console_log_exporter_prints_debug_records_at_any_level() {
    let output = run_with_env("", &["check"], false, &[("OTEL_LOGS_EXPORTER", "console")]);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(err.lines().any(|l| l == "task debug"), "{err}");
    assert!(!err.contains("DEBUG:"), "{err}");
}

/// Asking for console log records at the `debug` level prints each `debug()`
/// line twice, on purpose: once as a `DEBUG:` line and once as the raw record.
#[test]
fn a_console_log_exporter_at_the_debug_level_prints_both() {
    let output = run_with_env(
        "",
        &["check"],
        false,
        &[("ASPECT_DEBUG", "1"), ("OTEL_LOGS_EXPORTER", "console")],
    );
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert_eq!(err.matches("DEBUG: task debug").count(), 1, "{err}");
    assert_eq!(
        err.lines().filter(|l| *l == "task debug").count(),
        1,
        "{err}"
    );
}

#[test]
fn an_invalid_aspect_verbose_names_the_closest_value() {
    let output = run_with_env("", &["check"], false, &[("ASPECT_VERBOSE", "debgu")]);
    assert_ne!(output.status.code(), Some(0));
    let err = stderr(&output);
    assert!(
        err.contains(r#"got "debgu"; did you mean "debug"?"#),
        "{err}"
    );
}

/// A task's exit message is its answer, so no preset hides it.
#[test]
fn an_exit_message_prints_under_every_preset() {
    for preset in ["full", "compact", "agent", "bare"] {
        let flag = format!("--console:template-preset={preset}");
        let output = run("", &["conclude", &flag], false);
        let err = stderr(&output);
        assert_eq!(output.status.code(), Some(0), "{preset}: {err}");
        assert!(err.contains("INFO: nothing to do"), "{preset}: {err}");
    }
}

/// Sets an invalid `file_hyperlink_format` in `config.axl`, which fails the
/// task only when nothing above it in precedence chose a format.
const BOGUS_CONFIG_FORMAT: &str = r#"ctx.features[Console].args.file_hyperlink_format = "bogus""#;

const USER_CONFIG_JSON: &str = "home/.aspect/config.json";

/// Whether the run failed on `config.axl`'s `file_hyperlink_format`, and on
/// nothing else.
fn config_format_refused(output: &Output) -> bool {
    let err = stderr(output);
    let refused = err.contains("Console file_hyperlink_format: ");
    assert_eq!(output.status.code() != Some(0), refused, "{err}");
    refused
}

#[test]
fn the_user_editor_beats_config_axl_and_loses_to_the_command_line_and_env() {
    let zed = [(
        USER_CONFIG_JSON,
        r#"{"settings": {"console": {"editor": "zed"}}}"#,
    )];
    let output = run_with_files(BOGUS_CONFIG_FORMAT, &["check"], false, &[], &[]);
    assert!(config_format_refused(&output), "no user config.json");
    let no_key = [(USER_CONFIG_JSON, r#"{"deployments": []}"#)];
    let output = run_with_files(BOGUS_CONFIG_FORMAT, &["check"], false, &[], &no_key);
    assert!(config_format_refused(&output), "no editor key");

    let output = run_with_files(BOGUS_CONFIG_FORMAT, &["check"], false, &[], &zed);
    assert!(!config_format_refused(&output), "editor > config.axl");

    let flag = ["check", "--console:file-hyperlink-format=bogus"];
    let output = run_with_files("", &flag, false, &[], &zed);
    let err = stderr(&output);
    assert_ne!(
        output.status.code(),
        Some(0),
        "command line > editor: {err}"
    );
    assert!(
        err.contains("\"bogus\" is not auto, none, an editor's name (vscode"),
        "{err}"
    );

    let env = [("ASPECT_FILE_HYPERLINK_FORMAT", "bogus")];
    let output = run_with_files("", &["check"], false, &env, &zed);
    let err = stderr(&output);
    assert_ne!(output.status.code(), Some(0), "env > editor: {err}");
    assert!(err.contains("ASPECT_FILE_HYPERLINK_FORMAT: "), "{err}");
}

#[test]
fn an_invalid_user_editor_warns_and_falls_back_to_config_axl() {
    let nope = [(
        USER_CONFIG_JSON,
        r#"{"settings": {"console": {"editor": "nope"}}}"#,
    )];
    let config = r#"ctx.features[Console].args.file_hyperlink_format = "zed""#;
    let output = run_with_files(config, &["check"], false, &[], &nope);
    let err = stderr(&output);
    assert_eq!(output.status.code(), Some(0), "{err}");
    let warning = err
        .lines()
        .find(|l| l.contains("WARNING") && l.contains("\"editor\""))
        .unwrap_or_else(|| panic!("no editor warning in:\n{err}"));
    assert!(warning.contains(".aspect/config.json"), "{warning}");
    assert!(
        warning.contains("\"nope\" is not auto, none, an editor's name (vscode"),
        "{warning}"
    );

    let output = run_with_files(BOGUS_CONFIG_FORMAT, &["check"], false, &[], &nope);
    assert!(config_format_refused(&output), "falls back to config.axl");
}

/// The repository's `editor` is a team default: it beats `config.axl`, and the
/// user's `editor`, the command line and the environment each beat it. An
/// invalid one, or a `file://` format in either, warns, naming the file, and
/// falls through to `config.axl`.
#[test]
fn a_repositorys_editor_is_a_default_under_the_users() {
    const REPO_CONFIG_JSON: &str = ".aspect/config.json";
    let zed = [(
        REPO_CONFIG_JSON,
        r#"{"settings": {"console": {"editor": "zed"}}}"#,
    )];
    let output = run_with_files(BOGUS_CONFIG_FORMAT, &["check"], false, &[], &zed);
    assert!(!config_format_refused(&output), "repo editor > config.axl");

    let flag = ["check", "--console:file-hyperlink-format=bogus"];
    let output = run_with_files("", &flag, false, &[], &zed);
    assert_ne!(output.status.code(), Some(0), "command line > repo editor");
    let env = [("ASPECT_FILE_HYPERLINK_FORMAT", "bogus")];
    let output = run_with_files("", &["check"], false, &env, &zed);
    assert_ne!(output.status.code(), Some(0), "env > repo editor");

    // The user's `editor` beats the repository's: an invalid repository one
    // under a valid user's is never read, so it neither warns nor fails.
    let both = [
        (
            REPO_CONFIG_JSON,
            r#"{"settings": {"console": {"editor": "nope"}}}"#,
        ),
        (
            USER_CONFIG_JSON,
            r#"{"settings": {"console": {"editor": "cursor"}}}"#,
        ),
    ];
    let output = run_with_files(BOGUS_CONFIG_FORMAT, &["check"], false, &[], &both);
    assert!(!config_format_refused(&output), "user editor > repo editor");
    assert!(
        !stderr(&output).contains("\"editor\""),
        "{}",
        stderr(&output)
    );

    let nope = [(
        REPO_CONFIG_JSON,
        r#"{"settings": {"console": {"editor": "nope"}}}"#,
    )];
    let output = run_with_files(BOGUS_CONFIG_FORMAT, &["check"], false, &[], &nope);
    let err = stderr(&output);
    let warning = err
        .lines()
        .find(|l| l.contains("WARNING") && l.contains("\"editor\""))
        .unwrap_or_else(|| panic!("no editor warning in:\n{err}"));
    assert!(!warning.contains("home/"), "names the repo's: {warning}");
    assert!(warning.contains(REPO_CONFIG_JSON), "{warning}");
    assert!(config_format_refused(&output), "falls back to config.axl");

    // A repository's data file names an editor, never a URL template, which
    // stays the user's.
    for refused in ["myeditor://{path}"] {
        let json = format!(r#"{{"settings": {{"console": {{"editor": "{refused}"}}}}}}"#);
        let repo = [(REPO_CONFIG_JSON, json.as_str())];
        let output = run_with_files(BOGUS_CONFIG_FORMAT, &["check"], false, &[], &repo);
        let err = stderr(&output);
        assert!(
            err.contains("a URL template belongs in your own ~/.aspect/config.json"),
            "{refused}: {err}"
        );
        assert!(
            config_format_refused(&output),
            "{refused}: falls back to config.axl"
        );
        let user = [(USER_CONFIG_JSON, json.as_str())];
        let output = run_with_files(BOGUS_CONFIG_FORMAT, &["check"], false, &[], &user);
        assert!(
            !config_format_refused(&output),
            "the user's may be {refused}"
        );
    }

    // A file:// format is no one's: from either file it warns, naming the
    // file, and falls through to config.axl.
    for refused in ["file", "kitty"] {
        let json = format!(r#"{{"settings": {{"console": {{"editor": "{refused}"}}}}}}"#);
        for (file, kind, shown) in [
            (REPO_CONFIG_JSON, "repo", REPO_CONFIG_JSON),
            (USER_CONFIG_JSON, "user", "~/.aspect/config.json"),
        ] {
            let files = [(file, json.as_str())];
            let output = run_with_files(BOGUS_CONFIG_FORMAT, &["check"], false, &[], &files);
            let err = stderr(&output);
            let warning = err
                .lines()
                .find(|l| l.contains("WARNING") && l.contains("\"editor\""))
                .unwrap_or_else(|| panic!("{kind} {refused}: no editor warning in:\n{err}"));
            assert!(warning.contains(shown), "{warning}");
            assert!(warning.contains("a file:// link"), "{warning}");
            assert!(
                config_format_refused(&output),
                "{kind} {refused}: falls back to config.axl"
            );
        }
    }
}

/// `answer` prints a passing run's own lines alone, a phase and an
/// end-of-run tip left out, on a terminal, on Buildkite (no `---` or `+++`;
/// the banner, `full`'s, is shown on a CI host it recognizes) and on GitHub
/// Actions with groups on (no `::group::`).
#[test]
fn answer_prints_a_passing_runs_own_lines_alone() {
    let github = [("GITHUB_ACTIONS", "true")];
    for (host, buildkite, env, flags) in [
        ("terminal", false, &[][..], &[][..]),
        ("buildkite", true, &[][..], &[][..]),
        (
            "github",
            false,
            &github[..],
            &["--console:github-groups"][..],
        ),
    ] {
        let args = [&["reply", "--tip", "--phase"][..], flags].concat();
        let output = run_with_env("", &args, buildkite, env);
        assert_eq!(output.status.code(), Some(0), "{host}: {}", stderr(&output));
        let err = without_colour(&stderr(&output));
        let own = err
            .strip_prefix("Aspect CLI ")
            .and_then(|banner| banner.split_once("\n\n"))
            .map_or(err.as_str(), |(_, rest)| rest);
        assert_eq!(own, "the answer\n", "{host}: {err}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("preset=answer\n"),
            "{host}"
        );
    }
}

/// A run under `answer` that fails, is flagged or is cancelled ends on
/// `full`'s verdict and its end-of-run tips, with no header or phase lines,
/// under each layout typed for it and on each CI host; on Buildkite its
/// outcome opens the one section it prints.
#[test]
fn a_run_that_does_not_pass_ends_on_its_verdict() {
    let github = [("GITHUB_ACTIONS", "true")];
    let cases: [(&[&str], i32, &str); 3] = [
        (&["--code", "3"], 3, "Failed reply"),
        (&["--flag"], 0, "Flagged reply"),
        (&["--code", "3", "--cancel"], 3, "Cancelled reply"),
    ];
    // `answer` on each host, and a layout typed over it.
    let runs: Vec<(&str, bool, &[(&str, &str)], Vec<&str>)> = vec![
        ("answer terminal", false, &[], vec![]),
        ("answer buildkite", true, &[], vec![]),
        (
            "answer github",
            false,
            &github,
            vec!["--console:github-groups"],
        ),
        (
            "compact",
            false,
            &[],
            vec!["--console:template-preset=compact"],
        ),
    ];
    for (what, buildkite, env, flags) in runs {
        for (case, code, verdict) in cases {
            let args = [&["reply", "--tip", "--phase"][..], &flags[..], case].concat();
            let output = run_with_env("", &args, buildkite, env);
            let what = format!("{what} {case:?}");
            assert_eq!(
                output.status.code(),
                Some(code),
                "{what}: {}",
                stderr(&output)
            );
            let err = without_colour(&stderr(&output));
            assert!(err.contains(verdict), "{what}: {err}");
            assert!(err.contains("TIP[reply-tip]"), "{what}: {err}");
            if what.starts_with("answer") {
                assert!(
                    err.contains("\nthe answer\n") || err.starts_with("the answer\n"),
                    "{what}: {err}"
                );
                for framing in ["Running", "▸ ", "▹ ", "--- ", "::group::"] {
                    assert!(!err.contains(framing), "{what}: {framing} in\n{err}");
                }
                assert_eq!(err.contains("+++ "), buildkite, "{what}: {err}");
            }
        }
    }
}

/// A hard error under `answer` prints itself, as under any layout.
#[test]
fn a_hard_error_under_answer_prints_itself() {
    let output = run("", &["reply", "--boom"], false);
    assert_eq!(output.status.code(), Some(1));
    let err = without_colour(&stderr(&output));
    assert!(err.starts_with("the answer\n"), "{err}");
    assert!(err.contains("boom"), "{err}");
    assert!(!err.contains("Running"), "{err}");
}

/// `answer` leaves out only a passing run's end-of-run tips, one a defer
/// emits after the end among them: a tip shown mid-run keeps the hint on
/// silencing it, and one of another `show` a defer emits after the end
/// prints at once. A failing run's late end-of-run tip prints.
#[test]
fn answer_keeps_a_passing_runs_mid_run_tips() {
    let failed = run("", &["reply", "--late-end-tip", "--code", "3"], false);
    assert!(
        stderr(&failed).contains("TIP[reply-late-end]"),
        "{}",
        stderr(&failed)
    );
    let output = run(
        "",
        &[
            "reply",
            "--tip",
            "--mid-tip",
            "--late-tip",
            "--late-end-tip",
        ],
        false,
    );
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let err = without_colour(&stderr(&output));
    assert!(err.contains("TIP[reply-mid]"), "{err}");
    assert!(err.contains("TIP[reply-late]"), "{err}");
    assert!(
        err.contains("TIP[tips-hint]")
            && err.contains("`aspect settings add tips.silence reply-mid`"),
        "the hint, naming the tip shown: {err}"
    );
    assert!(!err.contains("reply-tip"), "{err}");
    assert!(!err.contains("reply-late-end"), "{err}");
    assert!(!err.contains("Passed"), "{err}");
}

/// On CI no developer's `~/.aspect/config.json` is read, so the hint leads
/// with the command that silences the tip it names in the repository's
/// `.aspect/config.json`, to commit, then gives the flag for one run.
#[test]
fn the_hint_on_ci_names_the_repositorys_ways() {
    let output = run_with_env("", &["reply", "--mid-tip"], false, &[("CI", "true")]);
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let err = without_colour(&stderr(&output));
    assert!(
        err.contains(
            "TIP[tips-hint] note: Silence tip `reply-mid` for everyone with `aspect settings add --repo tips.silence reply-mid` and commit `.aspect/config.json`, or for one run pass `--tips:silence=reply-mid`; see https://aspect.build/go/cli-tips-silence"
        ),
        "{err}"
    );
    assert!(!err.contains("for yourself"), "{err}");
}

/// The preset a run renders with, each step of the precedence over the next:
/// a typed `template_preset` over everything, a `task_presets` entry over a
/// `config.axl`'s `template_preset`, that over the task's own preset, and
/// the task's own over the default.
#[test]
fn a_task_preset_takes_its_place_in_the_precedence() {
    let preset = |config: &str, args: &[&str], env: &[(&str, &str)]| {
        let output = run_with_env(config, args, false, env);
        assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let config_preset = r#"ctx.features[Console].args.template_preset = "compact""#;
    let task_preset = r#"ctx.features[Console].args.task_presets = {"reply": "emoji"}"#;
    let both = format!("{config_preset}\n{task_preset}");
    assert_eq!(
        preset("", &["plain-reply"], &[]),
        "preset=full\n",
        "the default"
    );
    assert_eq!(
        preset("", &["reply"], &[]),
        "preset=answer\n",
        "the task's own over the default"
    );
    assert_eq!(
        preset(config_preset, &["reply"], &[]),
        "preset=compact\n",
        "a config's over the task's own"
    );
    assert_eq!(
        preset(task_preset, &["reply"], &[]),
        "preset=emoji\n",
        "task_presets over the task's own"
    );
    assert_eq!(
        preset(&both, &["reply"], &[]),
        "preset=emoji\n",
        "task_presets over a config's"
    );
    assert_eq!(
        preset(&both, &["reply", "--console:template-preset=agent"], &[]),
        "preset=agent\n",
        "a typed preset over everything"
    );
    // Per audience: an agent's own, or its default where the task names none.
    let agent = [("CLAUDECODE", "1")];
    assert_eq!(preset("", &["split-reply"], &[]), "preset=answer\n");
    assert_eq!(preset("", &["split-reply"], &agent), "preset=bare\n");
    assert_eq!(preset("", &["reply"], &agent), "preset=answer\n");
    assert_eq!(preset("", &["plain-reply"], &agent), "preset=agent\n");
}

/// A pinned preset ignores every `config.axl` setting, `templates` and
/// `task_templates` too, and the `Console` feature being disabled; a preset
/// typed on its command line still changes it.
#[test]
fn a_pinned_preset_yields_only_to_a_typed_preset() {
    let config = r#"ctx.features[Console].args.template_preset = "full"
ctx.features[Console].args.templates = {"header": "HEADER {{ label }}"}
ctx.features[Console].args.task_presets = {"pinned-reply": "full"}
ctx.features[Console].args.task_templates = {"pinned-reply": {"header": "TASK HEADER", "verdict": "TASK VERDICT"}}"#;
    for config in [config, "ctx.features[Console].enabled = False"] {
        let output = run(config, &["pinned-reply"], false);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{config}: {}",
            stderr(&output)
        );
        assert_eq!(stderr(&output), "the answer\n", "{config}");
        assert!(
            String::from_utf8_lossy(&output.stdout).starts_with("preset=bare\n"),
            "{config}"
        );
    }
    let output = run(
        config,
        &["pinned-reply", "--console:template-preset=full"],
        false,
    );
    let err = without_colour(&stderr(&output));
    assert!(err.contains("▸ Running pinned-reply"), "{err}");
    assert!(err.contains("✓ Passed pinned-reply"), "{err}");
    assert!(!err.contains("HEADER"), "{err}");
}

/// `aspect setup workspace-data`, pinned `bare`, prints nothing on stderr
/// whatever a config lays out, on Buildkite too, and the same stdout: no
/// `DEBUG:` lines from a config's `verbose` and no warning about a config's
/// near-miss task key either.
#[test]
fn workspace_data_stays_silent_under_any_config() {
    let compact = r#"ctx.features[Console].args.template_preset = "compact""#;
    let debug = r#"ctx.features[Console].args.verbose = "debug"
ctx.features[Console].args.task_presets = {"chekc": "full"}"#;
    for (config, buildkite) in [
        ("", true),
        (compact, false),
        (compact, true),
        (debug, false),
    ] {
        let plain = run(
            "",
            &["setup", "workspace-data", "--console:template-preset=bare"],
            buildkite,
        );
        assert_eq!(plain.status.code(), Some(0), "{}", stderr(&plain));
        let output = run(config, &["setup", "workspace-data"], buildkite);
        assert_eq!(output.status.code(), Some(0), "{config} {buildkite}");
        assert_eq!(stderr(&output), "", "{config} {buildkite}");
        assert_eq!(
            output.stdout, plain.stdout,
            "{config} {buildkite}: the same stdout"
        );
    }
}

/// On Buildkite a task with a header and no phases that fails re-opens the
/// header's section before the outcome's, so the failure shows expanded.
#[test]
fn a_failure_reopens_the_header_section_before_the_outcome() {
    let output = run("", &["plain-reply", "--code", "3"], true);
    assert_eq!(output.status.code(), Some(3));
    let err = without_colour(&stderr(&output));
    let sections: Vec<&str> = err
        .lines()
        .filter(|l| l.starts_with("--- ") || l.starts_with("+++ ") || *l == "^^^ +++")
        .collect();
    assert_eq!(sections.len(), 3, "{err}");
    assert!(
        sections[0].starts_with("--- ▸ Running plain-reply"),
        "{err}"
    );
    assert_eq!(sections[1], "^^^ +++", "{err}");
    assert!(sections[2].starts_with("+++ ✗ Failed"), "{err}");
}

/// The log lines a run of `check` opens its groups with, colour dropped and
/// the task's label cut after `Running`.
fn group_lines(err: &str) -> Vec<String> {
    raw_group_lines(err)
        .iter()
        .map(|l| without_colour(l))
        .map(|l| match l.find("Running") {
            Some(at) => l[..at + "Running".len()].to_owned(),
            None => l.to_owned(),
        })
        .collect()
}

/// On CI each preset opens exactly the groups its templates title: `full`,
/// `compact` and `agent` the header and phases on Buildkite and the folded
/// phases on GitHub Actions, the outcome on Buildkite, a failure re-opening
/// the last section first; `answer` only a failure's outcome; `bare` none.
#[test]
fn each_preset_opens_the_groups_its_templates_title() {
    let buildkite: [(&str, &[&str], &[&str]); 5] = [
        (
            "full",
            &[
                "--- ▸ Running",
                "--- ▸ Work",
                "--- ▸ Finish",
                "+++ ✓ Passed",
            ],
            &[
                "--- ▸ Running",
                "--- ▸ Work",
                "--- ▸ Finish",
                "^^^ +++",
                "+++ ✗ Failed",
            ],
        ),
        (
            "compact",
            &[
                "--- ▸ Running",
                "--- ▸ Work",
                "--- ▸ Finish",
                "+++ ✓ Passed",
            ],
            &[
                "--- ▸ Running",
                "--- ▸ Work",
                "--- ▸ Finish",
                "^^^ +++",
                "+++ ✗ Failed",
            ],
        ),
        (
            "agent",
            &[
                "--- ▸ Running",
                "--- ▸ Work",
                "--- ▸ Finish",
                "+++ ✓ Passed",
            ],
            &[
                "--- ▸ Running",
                "--- ▸ Work",
                "--- ▸ Finish",
                "^^^ +++",
                "+++ ✗ Failed",
            ],
        ),
        ("answer", &[], &["^^^ +++", "+++ ✗ Failed"]),
        ("bare", &[], &["^^^ +++"]),
    ];
    for (preset, pass, fail) in buildkite {
        for (code, want) in [("0", pass), ("3", fail)] {
            let flag = format!("--console:template-preset={preset}");
            let output = run("", &["check", &flag, "--code", code], true);
            assert_task_behaviour(&output, preset, code.parse().unwrap());
            assert_eq!(
                group_lines(&stderr(&output)),
                want,
                "buildkite {preset} {code}"
            );
        }
    }
    let github = [("GITHUB_ACTIONS", "true")];
    let grouped: &[&str] = &[
        "::group::Work",
        "::endgroup::",
        "::group::Finish",
        "::endgroup::",
    ];
    for (preset, want) in [
        ("full", grouped),
        ("compact", grouped),
        ("agent", grouped),
        ("answer", &[][..]),
        ("bare", &[][..]),
    ] {
        for code in ["0", "3"] {
            let flag = format!("--console:template-preset={preset}");
            let output = run_with_env(
                "",
                &["check", &flag, "--code", code, "--console:github-groups"],
                false,
                &github,
            );
            assert_task_behaviour(&output, preset, code.parse().unwrap());
            assert_eq!(
                group_lines(&stderr(&output)),
                want,
                "github {preset} {code}"
            );
        }
    }
}

/// A phase's group title is exactly what its `phase` template renders, its
/// first update a `progress` line under it: a user's own template titles
/// it, the documented template puts the first update in the title too, and
/// a blank template opens nothing, no title from another layout filling it.
/// On GitHub Actions a phase whose title renders blank ends the open group,
/// so its lines do not land in the previous phase's.
#[test]
fn a_phase_title_is_its_rendered_template() {
    let own = r#"ctx.features[Console].args.templates = {"phase": "PHASE {{ title }}"}"#;
    let err = without_colour(&stderr(&run(own, &["check"], true)));
    assert!(err.contains("--- PHASE Work\n▹ phase progress\n"), "{err}");

    // The documented template for the first update in the title: it shows
    // there and again as the section's first line, and a terminal's phase
    // line takes the same form.
    let old = r#"ctx.features[Console].args.templates = {"phase": "{{ title }}{% if text %} · {{ text }}{% endif %}"}"#;
    let err = without_colour(&stderr(&run(old, &["check"], true)));
    assert!(
        err.contains("--- Work · phase progress\n▹ phase progress\n▹ heartbeat progress\n"),
        "{err}"
    );
    let err = without_colour(&stderr(&run(old, &["check"], false)));
    assert!(err.contains("\nWork · phase progress\n"), "{err}");
    assert!(!err.contains("▸ Work"), "{err}");

    let blank = r#"ctx.features[Console].args.templates = {"header": "", "phase": "{# blank #}"}"#;
    let output = run(blank, &["check"], true);
    assert_task_behaviour(&output, "full", 0);
    let lines = group_lines(&stderr(&output));
    assert_eq!(lines, ["+++ ✓ Passed"], "{}", stderr(&output));

    let github = [("GITHUB_ACTIONS", "true")];
    let output = run_with_env(own, &["check", "--console:github-groups"], false, &github);
    let err = without_colour(&stderr(&output));
    assert!(
        err.contains("::group::PHASE Work\n▹ phase progress\n"),
        "{err}"
    );

    let untitled = r#"ctx.features[Console].args.templates = {"phase": "{% if group_title and title == \"Finish\" %}{% else %}{{ title }}{% endif %}"}"#;
    let output = run_with_env(
        untitled,
        &["check", "--console:github-groups"],
        false,
        &github,
    );
    let err = without_colour(&stderr(&output));
    let finish = err.find("\nFinish\n").expect("Finish's line in view");
    let work = err.find("::group::Work\n").expect("Work's group");
    let ended = err[work..finish].contains("::endgroup::");
    assert!(ended, "Work's group ends before Finish's lines: {err}");
    assert!(!err.contains("::group::Finish"), "{err}");
    assert_eq!(
        err.matches("::group::").count(),
        err.matches("::endgroup::").count(),
        "every group ends: {err}"
    );
}

/// An `answer` run that fails on Buildkite opens no section of its own, so
/// its output lands in whatever section is open, a previous step's: the
/// failure re-opens that one (`^^^ +++`) before the outcome's, so the run's
/// lines show expanded.
#[test]
fn an_answer_failure_reopens_the_section_its_output_landed_in() {
    let output = run("", &["reply", "--code", "3"], true);
    assert_eq!(output.status.code(), Some(3));
    let err = without_colour(&stderr(&output));
    let answer = err.find("the answer\n").expect("its output");
    let reopen = err.find("^^^ +++\n").expect("a re-open");
    let outcome = err.find("+++ ✗ Failed").expect("the outcome");
    assert!(answer < reopen && reopen < outcome, "{err}");
    assert!(!err.contains("--- "), "{err}");
}

/// On GitHub Actions with groups, every update inside a phase's group, the
/// first and a later one, is a `progress` line without the phase's `title`.
#[test]
fn every_update_in_a_github_group_is_a_progress_line() {
    let config = r#"ctx.features[Console].args.templates = {"progress": "PROGRESS[{{ title }}] {{ text }}"}"#;
    let github = [("GITHUB_ACTIONS", "true")];
    let output = run_with_env(
        config,
        &["twice", "--console:github-groups"],
        false,
        &github,
    );
    let err = without_colour(&stderr(&output));
    assert!(
        err.contains("::group::Work\nPROGRESS[] phase progress\nPROGRESS[] more progress\n"),
        "{err}"
    );
}

/// Under `emoji` on Buildkite a phase's updates, inside the section its
/// title opens (`▸ Work`, for a phase without an emoji), are `full`'s `▹`
/// lines, the first and a later one, and do not name the phase again. A
/// phase whose title renders blank opens no section, so its updates land in
/// another's, still as `▹` lines.
#[test]
fn emoji_prints_fulls_updates_under_a_section() {
    let output = run("", &["twice", "--console:template-preset=emoji"], true);
    let err = without_colour(&stderr(&output));
    assert!(
        err.contains("--- ▸ Work\n▹ phase progress\n▹ more progress\n"),
        "{err}"
    );
    assert!(!err.contains("Work · "), "{err}");

    let blank = r#"ctx.features[Console].args.templates = {"phase": ""}"#;
    let output = run(blank, &["twice", "--console:template-preset=emoji"], true);
    let err = without_colour(&stderr(&output));
    assert!(!err.contains("--- ▸ Work"), "{err}");
    assert!(
        err.contains("\n▹ phase progress\n▹ more progress\n"),
        "{err}"
    );
}

/// The lines that open and close a run's log groups, as printed, colour
/// and all.
fn raw_group_lines(err: &str) -> Vec<String> {
    err.lines()
        .filter(|l| {
            ["--- ", "+++ ", "^^^", "::group::", "::endgroup::"]
                .iter()
                .any(|p| l.starts_with(p))
        })
        .map(str::to_owned)
        .collect()
}

/// `full`, `compact` and `agent` title their CI log groups alike, `full`'s
/// titles, colour and all, on a pass and on a failure: on Buildkite the
/// header (`▸ Running <label>`, no `:aspect:`), a task's own section (no
/// glyph or icon), each phase's heading (`▸ <title>`, no emoji, `:aspect:`
/// or first update) and the outcome; on GitHub Actions, where only sections
/// and phases open groups, those two. On both hosts `emoji` titles a phase
/// with its own emoji after the glyph (`▸ 🔨 Work`, `▸ Finish`) and a
/// task's own section with its icon; on Buildkite it leads its header with
/// `:aspect:`, and its outcome is `full`'s.
#[test]
fn group_opening_presets_share_ci_titles() {
    let github = [("GITHUB_ACTIONS", "true")];
    for code in ["0", "3"] {
        let lines = |preset: &str, buildkite: bool| {
            let flag = format!("--console:template-preset={preset}");
            let mut args = vec!["titled", "--task:name=ci", flag.as_str(), "--code", code];
            let env: &[(&str, &str)] = if buildkite {
                &[]
            } else {
                args.push("--console:github-groups");
                &github
            };
            raw_group_lines(&stderr(&run_with_env("", &args, buildkite, env)))
        };
        for buildkite in [true, false] {
            let full = lines("full", buildkite);
            let plain: Vec<String> = full.iter().map(|l| without_colour(l)).collect();
            let want: &[&str] = match (buildkite, code) {
                (true, "0") => &[
                    "--- ▸ Running ci [titled]",
                    "--- Runner metadata",
                    "--- ▸ Work",
                    "--- ▸ Finish",
                    "+++ ✓ Passed",
                ],
                (true, _) => &[
                    "--- ▸ Running ci [titled]",
                    "--- Runner metadata",
                    "--- ▸ Work",
                    "--- ▸ Finish",
                    "^^^ +++",
                    "+++ ✗ Failed",
                ],
                (false, _) => &[
                    "::group::Runner metadata",
                    "::endgroup::",
                    "::group::Work",
                    "::endgroup::",
                    "::group::Finish",
                    "::endgroup::",
                ],
            };
            assert_eq!(plain, want, "full {buildkite} {code}");
            for preset in ["compact", "agent"] {
                assert_eq!(
                    lines(preset, buildkite),
                    full,
                    "{preset} {buildkite} {code}"
                );
            }
        }
        let emoji = |buildkite: bool| -> Vec<String> {
            lines("emoji", buildkite)
                .iter()
                .map(|l| without_colour(l))
                .collect()
        };
        let want: &[&str] = if code == "0" {
            &[
                "--- :aspect: Running ci [titled]",
                "--- 🚀 Runner metadata",
                "--- ▸ 🔨 Work",
                "--- ▸ Finish",
                "+++ ✓ Passed",
            ]
        } else {
            &[
                "--- :aspect: Running ci [titled]",
                "--- 🚀 Runner metadata",
                "--- ▸ 🔨 Work",
                "--- ▸ Finish",
                "^^^ +++",
                "+++ ✗ Failed",
            ]
        };
        assert_eq!(emoji(true), want, "emoji buildkite {code}");
        assert_eq!(
            emoji(false),
            [
                "::group::🚀 Runner metadata",
                "::endgroup::",
                "::group::🔨 Work",
                "::endgroup::",
                "::group::Finish",
                "::endgroup::",
            ],
            "emoji github {code}"
        );
    }
}

/// The task's header on CI under each preset. Where Buildkite sections open
/// it titles the run's first one, `▸ Running <label>`, except under `emoji`,
/// which leads it with `:aspect:`, and `answer` and `bare`, which print
/// none. With `buildkite_groups = False`, and on GitHub Actions with or
/// without `github_groups`, it titles no group, so each preset prints its
/// terminal header, if it has one.
#[test]
fn only_emoji_leads_the_buildkite_header_with_aspect() {
    let github = [("GITHUB_ACTIONS", "true")];
    for (preset, in_a_section, elsewhere) in [
        ("full", "--- ▸ Running ci [check]", "▸ Running ci [check]"),
        (
            "emoji",
            "--- :aspect: Running ci [check]",
            "▸ 🎬 Running ci [check]",
        ),
        ("compact", "--- ▸ Running ci [check]", ""),
        ("agent", "--- ▸ Running ci [check]", ""),
        ("answer", "", ""),
        ("bare", "", ""),
    ] {
        let flag = format!("--console:template-preset={preset}");
        for (buildkite, env, host_flag, want) in [
            (true, &[][..], "", in_a_section),
            (true, &[][..], "--console:buildkite-groups=false", elsewhere),
            (false, &github[..], "", elsewhere),
            (false, &github[..], "--console:github-groups", elsewhere),
        ] {
            let mut args = vec!["check", "--task:name=ci", flag.as_str()];
            if !host_flag.is_empty() {
                args.push(host_flag);
            }
            let err = without_colour(&stderr(&run_with_env("", &args, buildkite, env)));
            let headers: Vec<&str> = err.lines().filter(|l| l.contains("Running ci")).collect();
            let want: Vec<&str> = [want].into_iter().filter(|w| !w.is_empty()).collect();
            assert_eq!(
                headers, want,
                "{preset} buildkite={buildkite} {host_flag}: {err}"
            );
        }
    }
}

/// Whether `line` holds an emoji, or a Buildkite `:shortcode:`, which
/// Buildkite draws as an image: a name of lowercase letters, digits, `_`,
/// `+` and `-` between colons, with a letter or `+`. Digit-only names
/// (`:100:`) are left out: they can't be told from a clock time's `:01:`,
/// and a timestamp's `:33-07:` needs the same rule. `✓`, `✗` and `→` are
/// text symbols, not emoji.
fn has_emoji_or_shortcode(line: &str) -> bool {
    let emoji = line.chars().any(|c| {
        c >= '\u{1F000}'
            || matches!(
                c,
                '\u{FE0F}'
                    | '\u{203C}'
                    | '\u{2049}'
                    | '\u{2139}'
                    | '\u{231A}'..='\u{231B}'
                    | '\u{23E9}'..='\u{23F3}'
                    | '\u{23F8}'..='\u{23FA}'
                    | '\u{25FD}'..='\u{25FE}'
                    | '\u{2B05}'..='\u{2B07}'
                    | '\u{2B1B}'..='\u{2B1C}'
                    | '\u{2B50}'
                    | '\u{2B55}'
            )
            || (('\u{2600}'..='\u{27BF}').contains(&c) && !matches!(c, '✓' | '✗'))
    });
    emoji || has_shortcode(line)
}

/// Whether `line` holds a Buildkite or GitHub `:shortcode:`, as
/// [`has_emoji_or_shortcode`] tells one.
fn has_shortcode(line: &str) -> bool {
    let parts: Vec<&str> = line.split(':').collect();
    parts.len() > 2
        && parts[1..parts.len() - 1].iter().any(|p| {
            p.chars().any(|c| c.is_ascii_lowercase() || c == '+')
                && p.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_+-".contains(c))
        })
}

/// [`has_emoji_or_shortcode`] flags emoji and shortcodes, and not a clock
/// time, a path or the console's own text symbols.
#[test]
fn has_emoji_or_shortcode_tells_emoji_from_text() {
    for line in [
        "--- :aspect: Running ci [titled]",
        "--- ▸ 🔨 Work",
        "+++ :white_check_mark: Passed",
        "a :+1: thumb",
        "⏱ 1.2s",
        "◾ done",
        "⚡️ Compiling",
    ] {
        assert!(has_emoji_or_shortcode(line), "{line:?}");
    }
    for line in [
        "(16:01:08) INFO: ✓ Passed in 1.2s",
        "→ ✗ Failed //pkg:target",
        "ERROR: /src/a.cc:12:3: error",
        "at 2026-12-08T10:48:33-07:00",
        "a.rs:12-14: range",
        "▸ Running ci [check]",
    ] {
        assert!(!has_emoji_or_shortcode(line), "{line:?}");
    }
}

/// On Buildkite no line Aspect prints for a run under `full`, `compact`,
/// `agent` or `answer`, its section titles, tips and named icons included,
/// has an emoji or a shortcode, on a pass, a failure, a flag or a cancel,
/// though the run's phase has an emoji and its own section an icon. `emoji`
/// puts a phase's emoji after the glyph, leads a task's own section with
/// its icon and its header with `:aspect:`, and `bare` leads its tips with
/// their severity's.
#[test]
fn only_emoji_and_bare_print_emoji_on_buildkite() {
    for preset in ["full", "compact", "agent", "answer"] {
        let flag = format!("--console:template-preset={preset}");
        for args in RUNS {
            let args = [args, &[flag.as_str()][..]].concat();
            let err = without_colour(&stderr(&run("", &args, true)));
            if preset != "answer" {
                assert!(
                    err.lines().any(|l| l.starts_with("--- ▸ Running ")),
                    "{args:?}: {err}"
                );
            }
            if args[0] == "plain-reply" {
                assert!(err.contains("TIP[reply-mid]"), "{args:?}: {err}");
            }
            for line in err.lines() {
                assert!(
                    !has_emoji_or_shortcode(line),
                    "{args:?}: {line:?} in\n{err}"
                );
            }
        }
    }
}

/// The lines `marks` prints: each named icon's, lint's severity marks and
/// gazelle's clean line, with colour dropped.
fn mark_lines(err: &str) -> Vec<String> {
    without_colour(err)
        .lines()
        .filter(|l| l.starts_with("icon:") || l.starts_with("finding ") || l.contains("All BUILD"))
        .map(str::to_owned)
        .collect()
}

/// `ctx.console.icon` leads a line with its icon under the `emoji` preset
/// alone, wherever that preset comes from (typed, `task_presets`, a
/// config's `template_preset`, declared, pinned), and with nothing under
/// every other preset. Lint's severity marks (`✗` error, `!` warning, `i`
/// info, `?` anything else) and gazelle's `✓` clean line are the same under
/// every preset.
#[test]
fn console_icon_follows_the_preset_the_run_renders_with() {
    let fixed = [
        "finding ✗ error",
        "finding ! warning",
        "finding i info",
        "finding ? other",
        "✓ All BUILD files are up to date.",
    ];
    let emoji: Vec<&str> = [
        "icon:🧹 lint",
        "icon:📦 release",
        "icon:📐 dependency",
        "icon:🛠️ fix",
        "icon:🔁 reproduce",
    ]
    .into_iter()
    .chain(fixed)
    .collect();
    let plain: Vec<&str> = [
        "icon:lint",
        "icon:release",
        "icon:dependency",
        "icon:fix",
        "icon:reproduce",
    ]
    .into_iter()
    .chain(fixed)
    .collect();
    let task_presets = r#"ctx.features[Console].args.task_presets = {"marks": "emoji"}"#;
    let config_full = r#"ctx.features[Console].args.template_preset = "full""#;
    let config_emoji = r#"ctx.features[Console].args.template_preset = "emoji""#;
    for (config, args, want) in [
        ("", &["marks"][..], &plain),
        (
            "",
            &["marks", "--console:template-preset=emoji"][..],
            &emoji,
        ),
        (
            "",
            &["marks", "--console:template-preset=compact"][..],
            &plain,
        ),
        (task_presets, &["marks"][..], &emoji),
        (config_emoji, &["marks"][..], &emoji),
        ("", &["emoji-marks"][..], &emoji),
        (
            "",
            &["emoji-marks", "--console:template-preset=full"][..],
            &plain,
        ),
        (config_full, &["pinned-emoji-marks"][..], &emoji),
    ] {
        for buildkite in [false, true] {
            let output = run(config, args, buildkite);
            assert!(output.status.success(), "{args:?}: {}", stderr(&output));
            assert_eq!(
                &mark_lines(&stderr(&output)),
                want,
                "{config} {args:?} buildkite={buildkite}"
            );
        }
    }
}

/// `ctx.console.icon` with a name the table doesn't hold fails the task,
/// naming the near miss, under every preset.
#[test]
fn an_unknown_console_icon_fails_the_task() {
    for preset in ["full", "emoji"] {
        let flag = format!("--console:template-preset={preset}");
        let output = run("", &["marks", "--unknown=lnt", &flag], false);
        assert_ne!(output.status.code(), Some(0), "{preset}");
        let err = stderr(&output);
        assert!(
            err.contains(r#"console.icon: unknown icon "lnt"; did you mean "lint"?"#),
            "{preset}: {err}"
        );
    }
}

/// `run_with_files` with `theme` as the user's `config.json` and colour
/// forced, so the theme is the run's; `NO_COLOR` too with `no_color`.
fn run_themed(theme: &str, args: &[&str], buildkite: bool, no_color: bool) -> String {
    let mut env = vec![("CLICOLOR_FORCE", "1")];
    if no_color {
        env.push(("NO_COLOR", "1"));
    }
    let output = run_with_files("", args, buildkite, &env, &[(USER_CONFIG_JSON, theme)]);
    without_colour(&stderr(&output))
}

/// A theme of the user's own with a mark for each verdict, an icon for each
/// of `ctx.console.icon`'s names and `show_icons`.
const ORNAMENTS: &str = r#"{"extends": "aspect-dark", "show_icons": true,
    "icons": {"lint": "📜", "release": "🎁", "dependency": "🎀", "fix": "🎅", "reproduce": "🍪"},
    "marks": {"passed": "🎄", "flagged": "🔔", "failed": "🪨", "cancelled": "⛄"}}"#;

/// The user's theme: [`ORNAMENTS`] with an icon for the fixture's `work`
/// phase, and `overrides` laid over it.
fn festive(overrides: &str) -> String {
    format!(
        r#"{{"settings": {{"theme": "festive", "themes": {{"ornaments": {ORNAMENTS}, "festive": {{"extends": "ornaments", "icons": {{"phase.work": "🎁"}}{overrides}}}}}}}}}"#
    )
}

/// A theme's marks and icons reach every line that draws them, under
/// `full` with `show_icons`: the verdict and its Buildkite outcome, a
/// phase's heading and section by its id, `ctx.console.icon`'s lines, and
/// `ctx.console.mark`'s (lint's error finding, gazelle's clean line).
#[test]
fn a_themes_marks_and_icons_reach_the_console() {
    let theme = festive("");
    let err = run_themed(&theme, &["titled", "--code", "3"], false, false);
    assert!(err.lines().any(|l| l == "▸ 🎁 Work"), "{err}");
    assert!(err.contains("\n🪨 Failed titled task (exit 3)"), "{err}");
    let err = run_themed(&theme, &["titled"], false, false);
    assert!(err.contains("\n🎄 Passed titled task"), "{err}");
    let breakdown: Vec<&str> = err
        .lines()
        .skip_while(|l| !l.starts_with("🎄 Passed"))
        .collect();
    assert!(
        breakdown.iter().any(|l| l.contains("🎁 Work")),
        "the phase breakdown: {err}"
    );
    let bk = run_themed(&theme, &["titled", "--code", "3"], true, false);
    let groups: Vec<&str> = bk
        .lines()
        .filter(|l| l.starts_with("--- ") || l.starts_with("+++ "))
        .collect();
    assert!(groups.contains(&"+++ 🪨 Failed"), "{groups:?}");
    assert!(
        groups.iter().any(|g| g.ends_with(" ▸ 🎁 Work")),
        "{groups:?}"
    );
    assert_eq!(
        mark_lines(&run_themed(&theme, &["marks"], false, false)),
        [
            "icon:📜 lint",
            "icon:🎁 release",
            "icon:🎀 dependency",
            "icon:🎅 fix",
            "icon:🍪 reproduce",
            "finding 🪨 error",
            "finding ! warning",
            "finding i info",
            "finding ? other",
            "🎄 All BUILD files are up to date.",
        ]
    );
}

/// The task's header takes the `task` icon where icons show: 🎬 under
/// `full` with `show_icons`, on a terminal and as its Buildkite title, and
/// the theme's `icons.task` in its place. `emoji`'s Buildkite title keeps
/// `:aspect:` unless the theme sets the icon. A coding agent's header, under
/// `agent`, takes none.
#[test]
fn the_task_header_takes_the_themes_task_icon() {
    let themes = |task_icon: &str| {
        format!(
            r#"{{"settings": {{"theme": "t", "themes": {{"t": {{"extends": "aspect-dark", "show_icons": true{task_icon}}}}}}}}}"#
        )
    };
    let default = themes("");
    let tree = themes(r#", "icons": {"task": "🎄"}"#);
    let header = |theme: &str, preset: &str, buildkite: bool, agent: bool| {
        let flag = format!("--console:template-preset={preset}");
        let mut args = vec!["titled"];
        if !agent {
            args.push(&flag);
        }
        let mut env = vec![("CLICOLOR_FORCE", "1")];
        if agent {
            env.push(("CLAUDECODE", "1"));
        }
        let output = run_with_files("", &args, buildkite, &env, &[(USER_CONFIG_JSON, theme)]);
        let err = without_colour(&stderr(&output));
        err.lines()
            .find(|l| l.contains("Running titled"))
            .map(|l| l.split(" titled").next().unwrap().to_owned())
            .unwrap_or_default()
    };
    assert_eq!(header(&default, "full", false, false), "▸ 🎬 Running");
    assert_eq!(header(&default, "full", true, false), "--- ▸ 🎬 Running");
    assert_eq!(header(&tree, "full", false, false), "▸ 🎄 Running");
    assert_eq!(header(&tree, "full", true, false), "--- ▸ 🎄 Running");
    assert_eq!(header(&default, "emoji", false, false), "▸ 🎬 Running");
    assert_eq!(
        header(&default, "emoji", true, false),
        "--- :aspect: Running"
    );
    assert_eq!(header(&tree, "emoji", false, false), "▸ 🎄 Running");
    assert_eq!(header(&tree, "emoji", true, false), "--- 🎄 Running");
    assert_eq!(header(&tree, "", true, true), "--- ▸ Running");
}

/// The built-in `christmas` theme, picked in the user's `config.json`,
/// draws its icons and marks under `full`: a task's icon lines, lint's
/// error finding, gazelle's clean line, a phase's own emoji (it has no
/// icon for the fixture's `work` phase), the header's tree and the verdict.
#[test]
fn the_christmas_theme_reaches_the_console() {
    let theme = r#"{"settings": {"theme": "christmas"}}"#;
    let marks = mark_lines(&run_themed(theme, &["marks"], false, false));
    assert_eq!(marks[0], "icon:📜 lint", "{marks:?}");
    assert!(marks.contains(&"finding 🪨 error".to_owned()), "{marks:?}");
    assert!(
        marks.contains(&"🎄 All BUILD files are up to date.".to_owned()),
        "{marks:?}"
    );
    let err = run_themed(theme, &["titled", "--code", "3"], false, false);
    assert!(err.lines().any(|l| l == "▸ 🔨 Work"), "{err}");
    assert!(
        err.lines().any(|l| l.starts_with("▸ 🎄 Running titled")),
        "the header's tree: {err}"
    );
    assert!(err.contains("\n🪨 Failed titled task (exit 3)"), "{err}");
}

/// Without `show_icons` a theme's icons show under `emoji` alone, `""`
/// hiding one there; its marks show under every preset.
#[test]
fn a_themes_icons_show_under_emoji_alone_without_show_icons() {
    let theme = festive(r#", "show_icons": false, "marks": {"failed": "XX"}"#);
    let full = mark_lines(&run_themed(&theme, &["marks"], false, false));
    assert_eq!(full[..2], ["icon:lint", "icon:release"], "{full:?}");
    assert!(full.contains(&"finding XX error".to_owned()), "{full:?}");
    let err = run_themed(&theme, &["titled"], false, false);
    assert!(err.lines().any(|l| l == "▸ Work"), "{err}");
    let emoji = mark_lines(&run_themed(
        &theme,
        &["marks", "--console:template-preset=emoji"],
        false,
        false,
    ));
    assert_eq!(emoji[..2], ["icon:📜 lint", "icon:🎁 release"], "{emoji:?}");
    let hidden = festive(r#", "icons": {"lint": ""}"#);
    let emoji = mark_lines(&run_themed(
        &hidden,
        &["marks", "--console:template-preset=emoji"],
        false,
        false,
    ));
    assert_eq!(emoji[..2], ["icon:lint", "icon:🎁 release"], "{emoji:?}");
}

/// Under `NO_COLOR` the run uses no theme, so a theme's marks and icons
/// give way to the defaults; `agent` never shows icons and keeps the
/// default marks, its findings, gazelle's line and its outcome included.
#[test]
fn no_color_and_agent_keep_the_default_marks_and_icons() {
    let theme = festive("");
    let err = run_themed(&theme, &["titled", "--code", "3"], false, true);
    assert!(err.lines().any(|l| l == "▸ Work"), "{err}");
    assert!(err.contains("\n✗ Failed titled task (exit 3)"), "{err}");
    assert_eq!(
        mark_lines(&run_themed(&theme, &["marks"], false, true))[..1],
        ["icon:lint"]
    );
    let agent = run_themed(
        &theme,
        &["marks", "--console:template-preset=agent"],
        false,
        false,
    );
    assert_eq!(mark_lines(&agent)[..1], ["icon:lint"], "{agent}");
    let marks: Vec<String> = mark_lines(&agent).into_iter().skip(5).collect();
    assert_eq!(
        marks,
        [
            "finding ✗ error",
            "finding ! warning",
            "finding i info",
            "finding ? other",
            "✓ All BUILD files are up to date.",
        ],
        "{agent}"
    );
    let failed = run_themed(
        &theme,
        &["titled", "--code", "3", "--console:template-preset=agent"],
        true,
        false,
    );
    assert!(failed.lines().any(|l| l == "+++ ✗ Failed"), "{failed}");
}

/// A run a coding agent starts draws the built-in marks whatever the
/// user's theme, in a task that declares `answer`: `theme.mark`,
/// `ctx.console.mark`, the failure summary and the verdict. A person's run
/// of the same task and theme draws the theme's.
#[test]
fn a_coding_agents_run_keeps_the_built_in_marks() {
    let lines = |agent: bool| {
        let mut env = vec![("CLICOLOR_FORCE", "1")];
        if agent {
            env.push(("CLAUDECODE", "1"));
        }
        let output = run_with_files(
            "",
            &["answer-marks"],
            false,
            &env,
            &[(USER_CONFIG_JSON, festive("").as_str())],
        );
        let err = without_colour(&stderr(&output));
        let picked: Vec<String> = err
            .lines()
            .filter(|l| {
                l.starts_with("theme.mark:")
                    || l.starts_with("console.mark:")
                    || l.contains("Bazel exited 8")
                    || l.contains("Failed answer-marks")
            })
            .map(str::to_owned)
            .collect();
        (picked, err)
    };
    let (agent, err) = lines(true);
    assert_eq!(agent.len(), 4, "{err}");
    assert_eq!(agent[..2], ["theme.mark:✗", "console.mark:✗"], "{err}");
    assert!(agent[2].starts_with("summary:✗ Bazel exited 8"), "{err}");
    assert!(agent[3].starts_with("✗ Failed answer-marks"), "{err}");
    let (person, err) = lines(false);
    assert_eq!(person[..2], ["theme.mark:🪨", "console.mark:🪨"], "{err}");
    assert!(person[2].starts_with("summary:🪨 Bazel exited 8"), "{err}");
    assert!(person[3].starts_with("🪨 Failed answer-marks"), "{err}");
}

/// `show_icons` is a selection setting: a `config.json` selection or a
/// `config.axl` `ctx.theme.select` shows a theme's icons over one that
/// shows none, and hides them over one that shows them, the user's file
/// over the `config.axl`; a run a coding agent starts shows none whatever
/// either says, under `full` too.
#[test]
fn a_selection_shows_or_hides_a_themes_icons() {
    let lit = r#""themes": {"lit": {"extends": "aspect-dark", "show_icons": true}}"#;
    let user = |theme: &str| format!(r#"{{"settings": {{"theme": {theme}, {lit}}}}}"#);
    let heading = |config_body: &str, user_json: &str, agent: bool| {
        let mut env = vec![("CLICOLOR_FORCE", "1")];
        let mut args = vec!["titled", "--code", "3"];
        if agent {
            // Under `full`, which has a place for the icon: the `agent`
            // layout a coding agent gets by default draws no headings.
            env.push(("CLAUDECODE", "1"));
            args.push("--console:template-preset=full");
        }
        let output = run_with_files(
            config_body,
            &args,
            false,
            &env,
            &[(USER_CONFIG_JSON, user_json)],
        );
        let err = without_colour(&stderr(&output));
        err.lines()
            .find(|l| l.ends_with(" Work") && l.starts_with('▸'))
            .unwrap_or_else(|| panic!("no Work heading:\n{err}"))
            .to_owned()
    };
    let select = |show: &str| format!("ctx.theme.select(show_icons = {show})");
    assert_eq!(
        heading("", &user(r#""lit""#), false),
        "▸ 🔨 Work",
        "lit's own"
    );
    assert_eq!(
        heading(
            "",
            &user(r#"{"name": "aspect", "show_icons": true}"#),
            false
        ),
        "▸ 🔨 Work",
        "config.json, on"
    );
    assert_eq!(
        heading("", &user(r#"{"name": "lit", "show_icons": false}"#), false),
        "▸ Work",
        "config.json, off"
    );
    assert_eq!(
        heading(&select("True"), &user(r#""aspect""#), false),
        "▸ 🔨 Work",
        "config.axl, on"
    );
    assert_eq!(
        heading(&select("False"), &user(r#""lit""#), false),
        "▸ Work",
        "config.axl, off"
    );
    assert_eq!(
        heading(
            &select("True"),
            &user(r#"{"name": "aspect", "show_icons": false}"#),
            false
        ),
        "▸ Work",
        "config.json over config.axl"
    );
    assert_eq!(
        heading("", &user(r#"{"name": "aspect", "show_icons": true}"#), true),
        "▸ Work",
        "a coding agent's run"
    );
}

/// A theme naming an icon or a mark the console does not know is a
/// warning, once each, with a did-you-mean; the run goes on.
#[test]
fn a_theme_naming_an_unknown_icon_or_mark_warns_once() {
    let theme = r#"{"settings": {"theme": "t", "themes": {"t": {"extends": "aspect-dark", "icons": {"lnt": "x"}, "marks": {"faild": "y"}}}}}"#;
    let env = [("CLICOLOR_FORCE", "1")];
    let output = run_with_files("", &["titled"], false, &env, &[(USER_CONFIG_JSON, theme)]);
    assert!(output.status.success(), "{}", stderr(&output));
    let err = without_colour(&stderr(&output));
    for says in [
        r#""icons" names "lnt", which is not an icon; did you mean "lint"?"#,
        r#""marks" names "faild", which is not a verdict; did you mean "failed"?"#,
    ] {
        assert_eq!(err.matches(says).count(), 1, "{says}\n{err}");
    }
}

/// Runs that cover a pass, a failure, a flag, a cancel, tips and the named
/// icons and marks.
const RUNS: [&[&str]; 6] = [
    &["titled", "--code", "0"],
    &["titled", "--code", "3"],
    &["groups", "--flag"],
    &["groups", "--code", "3", "--cancel"],
    &[
        "plain-reply",
        "--phase",
        "--mid-tip",
        "--tip",
        "--code",
        "3",
    ],
    &["marks"],
];

/// No preset marks a pass or a failure with an emoji or a shortcode: no
/// run prints `✅`, `❌`, `:white_check_mark:` or `:x:`, under any preset,
/// on a terminal or on Buildkite, its verdict, outcome and task lines
/// included.
#[test]
fn no_preset_prints_an_emoji_pass_or_fail_mark() {
    for preset in PRESETS.iter().map(|p| p.name) {
        let flag = format!("--console:template-preset={preset}");
        for args in RUNS {
            let args = [args, &[flag.as_str()][..]].concat();
            for buildkite in [false, true] {
                let err = stderr(&run("", &args, buildkite));
                for mark in ["✅", "❌", ":white_check_mark:", ":x:"] {
                    assert!(
                        !err.contains(mark),
                        "{args:?} buildkite={buildkite}: {mark} in\n{err}"
                    );
                }
            }
        }
    }
}

/// `line` after its GitHub Actions workflow command (`::group::`,
/// `::error file=a.rs::`), whose colons are no shortcode; `line` itself if
/// it carries none.
fn without_workflow_command(line: &str) -> &str {
    line.strip_prefix("::")
        .and_then(|rest| rest.split_once("::"))
        .map_or(line, |(_, text)| text)
}

/// No line the console prints for the [`RUNS`], under any preset, on
/// Buildkite or on GitHub Actions with groups on, holds a shortcode but
/// `emoji`'s Buildkite header, `--- :aspect: Running <task>`, the Aspect logo
/// having no Unicode emoji: not its group titles (a phase with an emoji, a
/// section with an icon), named icons, tips or verdict. The Workflows
/// runner sections' own icons are checked by
/// [`the_workflows_runner_sections_take_unicode_icons`].
#[test]
fn no_preset_prints_a_shortcode_but_the_aspect_logo() {
    let github = [("GITHUB_ACTIONS", "true")];
    for preset in PRESETS.iter().map(|p| p.name) {
        let flag = format!("--console:template-preset={preset}");
        for args in RUNS {
            for buildkite in [true, false] {
                let mut args = [args, &[flag.as_str()][..]].concat();
                let env: &[(&str, &str)] = if buildkite {
                    &[]
                } else {
                    args.push("--console:github-groups");
                    &github
                };
                let err = without_colour(&stderr(&run_with_env("", &args, buildkite, env)));
                for line in err.lines() {
                    let rest = match line.strip_prefix("--- :aspect: Running ") {
                        Some(rest) if preset == "emoji" && buildkite => rest,
                        _ => without_workflow_command(line),
                    };
                    assert!(
                        !has_shortcode(rest),
                        "{args:?} buildkite={buildkite}: {line:?} in\n{err}"
                    );
                }
            }
        }
    }
}

/// The Workflows runner sections, which open only on a Workflows runner,
/// take Unicode icons: `🚀` on the runner metadata, `🌡️` on the health
/// check. A shortcode in a `log_section` call of either file fails.
#[test]
fn the_workflows_runner_sections_take_unicode_icons() {
    for (source, call) in [
        (
            include_str!("../src/builtins/aspect/private/lib/environment.axl"),
            r#"log_section(ctx, "🚀", "Workflows runner metadata")"#,
        ),
        (
            include_str!("../src/builtins/aspect/private/lib/health_check.axl"),
            r#"log_section(ctx, "🌡️", "Workflows runner health check")"#,
        ),
    ] {
        assert!(source.contains(call), "{call}");
        for line in source.lines().filter(|l| l.contains("log_section(ctx,")) {
            assert!(!has_shortcode(line), "{line}");
        }
    }
}

/// `emoji`'s outcome on Buildkite is the shared title, `full`'s glyph and
/// verb, for each verdict the runtime reaches.
#[test]
fn emoji_titles_each_buildkite_outcome_as_full_does() {
    for (args, want) in [
        (&[][..], "+++ ✓ Passed"),
        (&["--code", "3"][..], "+++ ✗ Failed"),
        (&["--flag"][..], "+++ ✓ Flagged"),
        (&["--code", "3", "--cancel"][..], "+++ ■ Cancelled"),
    ] {
        let args = [&["groups", "--console:template-preset=emoji"][..], args].concat();
        let err = without_colour(&stderr(&run("", &args, true)));
        let outcome = err.lines().filter(|l| l.starts_with("+++ ")).last();
        assert_eq!(outcome, Some(want), "{args:?}: {err}");
    }
}

/// `CONSOLE_TEMPLATE_PRESETS` holds every built-in preset's template for every
/// slot, the runtime's own.
#[test]
fn console_template_presets_hold_the_runtimes_templates() {
    let output = run("", &["presets"], false);
    assert!(output.status.success(), "{}", stderr(&output));
    let got: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON");
    let got = got.as_object().expect("a dict of presets");
    let want: Vec<_> = axl_runtime::console::preset_templates().collect();
    assert_eq!(got.len(), want.len(), "{got:?}");
    for (name, slots) in want {
        let preset = got[name].as_object().expect("a dict of slots");
        assert_eq!(preset.len(), slots.len(), "{name}");
        for (slot, template) in slots {
            assert_eq!(preset[slot], template, "{name} {slot}");
        }
    }
}

/// `docs/axl.md` §20's recipe for `emoji`'s look on Buildkite under `full`,
/// `show_icons` and `emoji`'s header and tip, prints what `emoji` does
/// there, on a pass and a failure: its section, phases with and without an
/// emoji, tips mid-run and at the end, an icon line and the verdict.
#[test]
fn the_recipe_for_emojis_buildkite_look_matches_emoji() {
    const RECIPE: &str = r#"if ctx.std.env.var("BUILDKITE"):
    ctx.theme.select(show_icons = True)
    ctx.features[Console].args.templates = {
        "header": CONSOLE_TEMPLATE_PRESETS["emoji"]["header"],
        "tip": CONSOLE_TEMPLATE_PRESETS["emoji"]["tip"],
    }"#;
    let colour = [("CLICOLOR_FORCE", "1")];
    for code in ["0", "3"] {
        let lines = |config: &str, preset: &[&str]| {
            let args = [&["showcase", "--task:name=ci", "--code", code][..], preset].concat();
            terminal_lines(&stderr(&run_with_env(config, &args, true, &colour)))
        };
        let recipe = lines(RECIPE, &[]);
        let emoji = lines("", &["--console:template-preset=emoji"]);
        for want in [
            "--- :aspect: Running ci [showcase]",
            "--- 🚀 Runner metadata",
            "--- ▸ 🔨 Work",
            "--- ▸ Finish",
            "🧹 Linters (1): ruff",
        ] {
            assert!(recipe.lines().any(|l| l == want), "{want:?} in\n{recipe}");
        }
        assert!(recipe.contains("TIP[showcase-mid] 💡 "), "{recipe}");
        assert!(recipe.contains("TIP[showcase-end] 💡 "), "{recipe}");
        assert_eq!(recipe, emoji, "code {code}");
    }
}

/// Copying `emoji`'s header template on Buildkite titles the header
/// `:aspect: Running <task>`, every other title staying `full`'s.
#[test]
fn a_copied_emoji_header_template_titles_the_buildkite_header() {
    let config = r#"if ctx.std.env.var("BUILDKITE"):
    ctx.features[Console].args.templates = {"header": CONSOLE_TEMPLATE_PRESETS["emoji"]["header"]}"#;
    let err = without_colour(&stderr(&run(config, &["titled", "--task:name=ci"], true)));
    let lines: Vec<&str> = err
        .lines()
        .filter(|l| l.starts_with("--- ") || l.starts_with("+++ "))
        .collect();
    assert_eq!(
        lines,
        [
            "--- :aspect: Running ci [titled]",
            "--- Runner metadata",
            "--- ▸ Work",
            "--- ▸ Finish",
            "+++ ✓ Passed",
        ],
        "{err}"
    );
}

/// Whether `word` is a duration as the CLI prints one: `110ms`, `1.0s`,
/// `2m`.
fn is_duration(word: &str) -> bool {
    let unit = word.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
    word.len() > unit.len()
        && word.starts_with(|c: char| c.is_ascii_digit())
        && matches!(unit, "ms" | "s" | "m")
}

/// What a run printed on a terminal, colour, timings and the phase
/// breakdown (its indented lines naming a duration) dropped, a generated
/// task label read as `check`.
fn terminal_lines(err: &str) -> String {
    without_colour(err)
        .lines()
        .filter(|l| !(l.starts_with("    ") && l.split_whitespace().any(is_duration)))
        .map(|l| {
            let mut l = l.to_owned();
            if let (Some(at), Some(end)) = (l.find("check-"), l.find("[check]")) {
                l.replace_range(at..end + "[check]".len(), "check");
            }
            if let Some(at) = l.find(" in ") {
                let end = l[at..].find(" ·").map_or(l.len(), |e| at + e);
                l.replace_range(at..end, "");
            }
            l
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Each preset that titles CI groups lays out a terminal its own way: `full`
/// with `▸` headings and `▹` updates, `emoji` the same with an emoji on
/// its header and on a phase that has one, `compact` and `agent` with the verdict alone. A phase's first
/// update is a line under its heading, never part of it.
#[test]
fn each_preset_keeps_its_terminal_layout() {
    let lead = "WARNING: task warning\nINFO: task detail\nINFO: task info\n";
    let quiet_lead = "WARNING: task warning\nINFO: task info\n";
    let full_body =
        "\n▸ Work\n▹ phase progress\n▹ heartbeat progress\n\n▸ Finish\n▹ final progress\n\n";
    let emoji_body = full_body;
    for (preset, code, want) in [
        (
            "full",
            "0",
            format!("▸ Running check task\n{lead}{full_body}✓ Passed check task · task conclusion"),
        ),
        (
            "full",
            "3",
            format!(
                "▸ Running check task\n{lead}{full_body}✗ Failed check task (exit 3) · task conclusion"
            ),
        ),
        (
            "emoji",
            "0",
            format!(
                "▸ 🎬 Running check task\n{lead}{emoji_body}✓ Passed check task · task conclusion"
            ),
        ),
        (
            "emoji",
            "3",
            format!(
                "▸ 🎬 Running check task\n{lead}{emoji_body}✗ Failed check task (exit 3) · task conclusion"
            ),
        ),
        (
            "compact",
            "0",
            format!("{quiet_lead}→ ✓ Passed check task · task conclusion"),
        ),
        (
            "compact",
            "3",
            format!("{quiet_lead}→ ✗ Failed check task (exit 3) · task conclusion"),
        ),
        (
            "agent",
            "0",
            format!("{quiet_lead}→ Passed check task · task conclusion"),
        ),
        (
            "agent",
            "3",
            format!("{quiet_lead}→ Failed check task (exit 3) · task conclusion"),
        ),
    ] {
        let flag = format!("--console:template-preset={preset}");
        let output = run("", &["check", &flag, "--code", code], false);
        assert_eq!(terminal_lines(&stderr(&output)), want, "{preset} {code}");
    }
}

/// A theme with `show_logo`, as the user's `config.json` selects it.
const LOGO_THEME: &str = r#"{"settings": {"theme": "lit", "themes": {"lit": {"extends": "aspect-dark", "show_logo": true}}}}"#;

/// A task that takes `--output`, so `--output=json` makes its run one a
/// program reads.
const JSON_TASK: &str = r#"
def _impl(ctx):
    print("ran")
    return 0

json_out = task(implementation = _impl, summary = "Print a line.", args = {"output": args.string(default = "text")})
"#;

/// What a terminal shows of `raw`: no SGR, no OSC 8 wrappers, no `\r`.
#[cfg(unix)]
fn on_screen(raw: &str) -> String {
    let mut text = without_colour(raw).replace('\r', "");
    while let Some(at) = text.find("\x1b]8;;") {
        let end = text[at..].find("\x1b\\").map_or(text.len(), |e| at + e + 2);
        text.replace_range(at..end, "");
    }
    text
}

/// A theme with `show_logo` prints its logo card, once, where the banner's
/// line goes at the start of a run on a terminal, a blank line under it:
/// the Aspect mark with the name, the version and the links beside it,
/// their URLs whole on a terminal not known to open OSC 8 links. A
/// run a program reads (`--output=json`), a coding agent's, the `agent`
/// layout, or the theme's `show_logo` turned off with
/// `ctx.theme.select(show_logo = False)` print no card: the line where the
/// layout prints a banner, nothing where it prints none.
#[cfg(unix)]
#[test]
fn a_theme_with_show_logo_prints_its_card_as_the_banner() {
    let shown = |config_body: &str, args: &[&str], env: &[(&str, &str)]| {
        let dir = tempfile::tempdir().expect("temp dir");
        let cmd = command_in(
            dir.path(),
            config_body,
            args,
            false,
            env,
            &[
                (USER_CONFIG_JSON, LOGO_THEME),
                (".aspect/json.axl", JSON_TASK),
            ],
        );
        let (status, raw) = pty::run(cmd, (100, 40));
        assert!(status.success(), "{args:?} {env:?}: {status:?}\n{raw}");
        on_screen(&raw)
    };
    let out = shown("", &["check"], &[]);
    let lines: Vec<&str> = out.lines().map(str::trim_end).collect();
    assert!(
        lines[0].starts_with("   ▗███▖     Aspect CLI  v"),
        "the card first: {out}"
    );
    assert!(
        ["  ▖▜█▘▄▄▄", "  ▖▜█▘▄▄▄    (debug build)"].contains(&lines[1]),
        "{out}"
    );
    assert_eq!(
        &lines[2..6],
        [
            " ▟█▖▘ ▝██▙   Docs    https://aspect.build/go/cli",
            " ▝███▛▟██▘   GitHub  https://github.com/aspect-build/aspect-cli",
            "",
            "▸ Running check task",
        ],
        "{out}"
    );
    assert_eq!(out.matches("Aspect CLI").count(), 1, "once: {out}");
    assert!(!out.contains("Aspect CLI v"), "no line: {out}");
    for (what, config_body, args, env) in [
        (
            "--output=json",
            "",
            &["json-out", "--output=json"][..],
            &[][..],
        ),
        (
            "show_logo = False",
            "ctx.theme.select(show_logo = False)",
            &["check"][..],
            &[][..],
        ),
    ] {
        let out = shown(config_body, args, env);
        assert!(out.starts_with("Aspect CLI v"), "{what}: the line: {out}");
        assert!(!out.contains('▗'), "{what}: no card: {out}");
    }
    for (what, args, env) in [
        (
            "agent",
            &["check", "--console:template-preset=agent"][..],
            &[][..],
        ),
        ("a coding agent", &["check"][..], &[("CLAUDECODE", "1")][..]),
    ] {
        let out = shown("", args, env);
        assert!(!out.contains("Aspect CLI"), "{what}: no banner: {out}");
        assert!(!out.contains('▗'), "{what}: no card: {out}");
    }
}
