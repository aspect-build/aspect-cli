//! `aspect run` builds a target for running and runs what it built, as
//! `bazel run` does: the rule's `args` ahead of the forwarded ones, its
//! environment, the runfiles tree as the working directory, and the target's
//! exit code as the task's. `aspect run --watch` runs it once the first build
//! is done and rebuilds after each settled batch of workspace changes. A
//! target that has exited runs again after a successful rebuild that changed
//! what it runs, counting what changed during failed rebuilds before it; one
//! still running is kept through a rebuild that changed nothing it runs.
//! Several targets build in one build and run side by side; under `--watch`
//! each is judged by what a rebuild changed of its own.
//!
//! Each case runs the task in a fresh workspace against basil's `runnable`
//! scenario, which builds `//:t` from `t.basil.json`, and `//:u` from
//! `u.basil.json` where a test adds it (see basil's
//! `runnable.rs`): its executable is made from the workspace's `t.sh`, and
//! its runfiles hold `data.txt`. Every run of the target appends one record
//! to a log beside the workspace, so a test reads how many times it ran and
//! what it saw. A `build_end` hook prints each build's exit code and a
//! `task_update` hook each progress line. The fake's state and the CLI's own
//! files live beside the workspace, not in it, and edits land by a rename, so
//! the only change a session sees is the one the test makes, whole.

#![cfg(unix)]

mod common;
mod session;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};

use common::{base_env, basil_bin};
use session::Cli;

/// A target that records its run and exits: what it saw, one
/// tab-separated `key=value` per field, each argument in brackets. `name` is
/// the executable's, the target's name.
const RECORDING_TARGET: &str = r#"#!/bin/sh
printf 'version=1\tname=%s\tpid=%s\targs=%s\tpwd=%s\tdata=%s\trule_env=%s\tworkspace=%s\tworking=%s\n' \
  "${0##*/}" "$$" "$(printf '[%s]' "$@")" "$PWD" "$(cat "$RUNFILES_DIR/_main/data.txt")" "$RULE_ENV" \
  "$BUILD_WORKSPACE_DIRECTORY" "$BUILD_WORKING_DIRECTORY" >> "$RUN_LOG"
"#;

/// `RECORDING_TARGET` for `//:u`, whose data is `other.txt`.
const RECORDING_U: &str = r#"#!/bin/sh
printf 'version=1\tname=%s\tpid=%s\tdata=%s\n' "${0##*/}" "$$" "$(cat "$RUNFILES_DIR/_main/other.txt")" >> "$RUN_LOG"
"#;

/// Waits up to ten seconds for `//:u` to have started, so a target that
/// reaches it ran side by side with `//:u`; exits 1 otherwise.
const WAIT_FOR_U: &str = "i=0\nwhile [ ! -e \"$RUN_LOG.u\" ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i + 1)); done\n[ -e \"$RUN_LOG.u\" ] || exit 1\n";

/// Marks `//:u` started, for `WAIT_FOR_U`.
const U_STARTED: &str = ": > \"$RUN_LOG.u\"\n";

/// A script whose `#!` line names an interpreter that does not exist, so
/// its program cannot start; see [`make_executable`].
const CANNOT_START: &str = "#!/no/such/interpreter\n";

/// `t.basil.json` for `RECORDING_TARGET`.
const RULE: &str = r#"{"executable": "t.sh", "data": ["data.txt"], "args": ["--from-rule"], "env": {"RULE_ENV": "set"}}"#;

/// A workspace whose `//:t` runs `script`, with the state basil and the CLI
/// keep beside it.
struct Workspace {
    dir: tempfile::TempDir,
}

impl Workspace {
    fn new(script: &str) -> Self {
        let this = Self {
            dir: tempfile::tempdir().expect("temp dir"),
        };
        std::fs::create_dir_all(this.root().join(".aspect")).expect(".aspect");
        std::fs::create_dir_all(this.root().join("sub")).expect("sub");
        std::fs::create_dir_all(this.state().join("tmp")).expect("state");
        this.write("MODULE.bazel", "");
        this.write("MODULE.aspect", "");
        this.write(
            ".aspect/config.axl",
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
        );
        this.write("t.sh", script);
        this.write("t.basil.json", RULE);
        this.write("data.txt", "data 1");
        this.write("other.txt", "other 1");
        this
    }

    /// Add `//:u`, which runs `script` with `other.txt` as its data.
    fn with_u(self, script: &str) -> Self {
        self.write("u.sh", script);
        self.write(
            "u.basil.json",
            r#"{"executable": "u.sh", "data": ["other.txt"]}"#,
        );
        self
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("ws")
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    /// Write a workspace file whole, by a rename from beside the workspace,
    /// so a build never reads it half-written.
    fn write(&self, name: &str, content: &str) {
        let partial = self.state().join("tmp").join("partial");
        std::fs::write(&partial, content).unwrap_or_else(|e| panic!("writing {name}: {e}"));
        std::fs::rename(&partial, self.root().join(name))
            .unwrap_or_else(|e| panic!("writing {name}: {e}"));
    }

    /// Start `aspect <args>` in the workspace's `sub` directory.
    fn start(self, args: &[&str]) -> Session {
        self.start_with_env(args, &[])
    }

    /// `start`, with `env` set as well.
    fn start_with_env(self, args: &[&str], env: &[(&str, &str)]) -> Session {
        let state = self.state();
        let cli = Cli::spawn(
            common::aspect_command()
                .args(args)
                .current_dir(self.root().join("sub"))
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
                .envs(env.iter().copied())
                .stdin(Stdio::null())
                .stdout(Stdio::null()),
        );
        Session { cli, ws: self }
    }

    /// Each run's record, in order.
    fn runs(&self) -> Vec<HashMap<String, String>> {
        runs(&self.state())
    }

    /// The build invocations basil logged.
    fn builds(&self) -> usize {
        std::fs::read_to_string(self.state().join("argv.log"))
            .unwrap_or_default()
            .lines()
            .filter(|l| l.split_whitespace().any(|a| a == "build"))
            .count()
    }
}

/// The CLI running in a workspace.
struct Session {
    /// First, so it is dropped first: a failed test kills the CLI and the
    /// target before their workspace is removed.
    cli: Cli,
    ws: Workspace,
}

impl Session {
    /// Wait until the target has run `n` times; its records.
    fn wait_for_runs(&mut self, n: usize) -> Vec<HashMap<String, String>> {
        let state = self.ws.state();
        self.cli.wait_until(&format!("run {n} of the target"), |_| {
            runs(&state).len() >= n
        });
        self.ws.runs()
    }

    /// Ctrl-C, then the rest of stderr and the exit status.
    fn interrupt(self) -> (ExitStatus, String, Workspace) {
        self.cli.signal(libc::SIGINT);
        self.finish()
    }

    /// The rest of stderr and the exit status, once the CLI ends.
    fn finish(mut self) -> (ExitStatus, String, Workspace) {
        let (status, stderr) = self.cli.finish();
        (status, stderr, self.ws)
    }
}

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
/// the forwarded ones, each kept whole, the rule's environment,
/// `BUILD_WORKSPACE_DIRECTORY` the workspace and `BUILD_WORKING_DIRECTORY`
/// the directory `aspect run` was started in, and the runfiles tree, holding
/// its data, as the working directory.
#[test]
fn run_runs_the_built_target_as_bazel_run_does() {
    let ws = Workspace::new(RECORDING_TARGET);
    let root = canonical(ws.root());
    let (status, stderr, ws) = ws.start(&["run", "//:t", "--", "a", "b c"]).finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("Ran //:t"), "{stderr}");
    let runs = ws.runs();
    assert_eq!(runs.len(), 1, "{runs:#?}");
    let run = &runs[0];
    assert_eq!(run["args"], "[--from-rule][a][b c]");
    assert_eq!(run["rule_env"], "set");
    assert_eq!(run["data"], "data 1");
    assert_eq!(canonical(&run["workspace"]), root);
    assert_eq!(canonical(&run["working"]), root.join("sub"));
    assert!(
        run["pwd"].ends_with("/bazel-out/basil-fastbuild/bin/t.runfiles/_main"),
        "the runfiles tree is the working directory: {run:#?}"
    );
}

/// The build goes through the console processor, as `aspect build`'s does:
/// it carries the console's capture flags, so Bazel's console takes the
/// console's stages and the theme's colours.
#[test]
fn run_builds_through_the_console() {
    let ws = Workspace::new(RECORDING_TARGET);
    let (status, stderr, ws) = ws.start(&["run", "//:t"]).finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    let argv = std::fs::read_to_string(ws.state().join("argv.log")).unwrap_or_default();
    let build = argv
        .lines()
        .find(|l| l.split_whitespace().any(|a| a == "build"))
        .unwrap_or_else(|| panic!("no build in {argv}"));
    for flag in ["--isatty=0", "--curses=yes", "--show_progress"] {
        assert!(
            build.split_whitespace().any(|a| a == flag),
            "{flag} in {build}"
        );
    }
}

/// `ws`'s config with [`common::CONSOLE_HOOKS`] added.
fn with_console_hooks(ws: &Workspace) {
    let config = std::fs::read_to_string(ws.root().join(".aspect/config.axl")).unwrap();
    ws.write(
        ".aspect/config.axl",
        &format!("{config}{}", common::CONSOLE_HOOKS),
    );
}

/// The console's hooks run for the build as for `aspect build`'s
/// ([`common::assert_console_hooks_ran`]).
#[test]
fn run_runs_the_console_hooks() {
    let ws = Workspace::new(RECORDING_TARGET);
    with_console_hooks(&ws);
    let (status, stderr, ws) = ws.start(&["run", "//:t"]).finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    common::assert_console_hooks_ran(&stderr);
    assert_eq!(ws.runs().len(), 1, "{stderr}");
}

/// The same for the builds of `run --watch`.
#[test]
fn run_watch_runs_the_console_hooks() {
    let ws = Workspace::new(RECORDING_TARGET);
    with_console_hooks(&ws);
    let mut session = ws.start(&["run", "//:t", "--watch"]);
    session.wait_for_runs(1);
    let (_, stderr, _) = session.interrupt();
    common::assert_console_hooks_ran(&stderr);
}

/// A task of the workspace's own that runs `//:t` with `ctx.bazel.run` and
/// waits for it, printing whether the run failed.
const RUN_ONE_TASK: &str = r#"def _impl(ctx):
    r = ctx.bazel.run("//:t", rc = ctx.bazel.new_rc(flags = ["--scenario=runnable"]))
    err, _ = catch(r.wait, types = [bazel.run.BuildError, bazel.run.NotBuilt, bazel.run.NotRunnable])
    print("RUN-FAILED", err != None)
    return 0

run_one = task(implementation = _impl, summary = "Run //:t once.")
"#;

/// A task of the workspace's own that runs `//:t` with `ctx.bazel.run` and
/// ends its console with `run.status()`, then waits for its program through
/// `run.child`.
const RUN_STATUS_TASK: &str = r#"def _impl(ctx):
    r = ctx.bazel.run("//:t", rc = ctx.bazel.new_rc(flags = ["--scenario=runnable"]))
    print("BUILD-SUCCESS", r.status().success)
    r.child.block().wait()
    print("PROGRAM-DONE")
    return 0

run_status = task(implementation = _impl, summary = "Run //:t once, through its child.")
"#;

/// `ws`'s config with `hooks`, lines of `config`'s body, added, and the
/// `run-one` and `run-status` tasks.
fn with_hooks(ws: &Workspace, hooks: &str) {
    let config = std::fs::read_to_string(ws.root().join(".aspect/config.axl")).unwrap();
    ws.write(".aspect/config.axl", &format!("{config}{hooks}"));
    ws.write(".aspect/run_one.axl", RUN_ONE_TASK);
    ws.write(".aspect/run_status.axl", RUN_STATUS_TASK);
}

/// `run.status()` ends the console of a `ctx.bazel.run` whose program a
/// task drives through `run.child`: the `output_end` hooks run.
#[test]
fn a_ctx_bazel_run_status_ends_its_console() {
    let ws = Workspace::new(RECORDING_TARGET);
    with_hooks(
        &ws,
        "    t.output_end.append(lambda ctx, build: print(\"END-HOOK-RAN\"))\n",
    );
    let (status, stderr, ws) = ws.start(&["run-status"]).finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    let end = stderr.find("END-HOOK-RAN").expect(&stderr);
    let built = stderr.find("BUILD-SUCCESS True").expect(&stderr);
    assert!(end < built, "{stderr}");
    assert!(stderr.contains("PROGRAM-DONE"), "{stderr}");
    assert_eq!(ws.runs().len(), 1, "{stderr}");
}

/// The lines of the failure summary a build ends with, the last of which
/// names Bazel's raw log: from its `── Other errors from Bazel ──` rule, or
/// the raw log's line alone where there is none.
fn summary_lines(stderr: &str) -> Vec<&str> {
    let lines: Vec<&str> = stderr.lines().collect();
    let last = lines
        .iter()
        .rposition(|l| l.contains("Bazel's raw log:"))
        .unwrap_or_else(|| panic!("no raw log line: {stderr}"));
    let first = lines[..last]
        .iter()
        .rposition(|l| l.starts_with("── "))
        .unwrap_or(last);
    lines[first..=last].to_vec()
}

/// A task's own `ctx.bazel.run` hands its build's events to no
/// `BazelTrait.build_event` hook, so its failure summary's last line names
/// Bazel's raw log alone: no counts, which only those events give.
#[test]
fn a_tasks_own_build_ends_on_its_raw_log_without_counts() {
    let ws = Workspace::new(RECORDING_TARGET);
    with_hooks(&ws, "");
    let (status, stderr, _ws) = ws.start(&["run-status"]).finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    let summary = summary_lines(&stderr);
    assert!(
        summary[summary.len() - 1].starts_with("Bazel's raw log: "),
        "{stderr}"
    );
    assert!(!stderr.contains(" built, "), "{stderr}");
}

/// The same build failing: Bazel's errors under `── Other errors from Bazel
/// ──` name paths relative to the workspace the CLI found, as no event names
/// it.
#[test]
fn a_tasks_own_failed_build_lists_its_errors_relative_to_the_workspace() {
    let ws = Workspace::new(RECORDING_TARGET);
    let root = canonical(ws.root());
    std::fs::remove_file(ws.root().join("t.basil.json")).expect("removing t.basil.json");
    with_hooks(&ws, "");
    let (status, stderr, _ws) = ws.start(&["run-one"]).finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    let summary = summary_lines(&stderr);
    assert_eq!(summary[0], "── Other errors from Bazel ──", "{stderr}");
    assert!(
        summary[1].starts_with("ERROR: no such target '//:t': t.basil.json: "),
        "{stderr}"
    );
    let absolute = format!("{}/", root.display());
    assert!(!summary.iter().any(|l| l.contains(&absolute)), "{stderr}");
    assert!(
        summary[summary.len() - 1].starts_with("Bazel's raw log: "),
        "{stderr}"
    );
}

/// `run.status()` raises a console hook's error.
#[test]
fn a_ctx_bazel_run_status_raises_its_hook_error() {
    let ws = Workspace::new(RECORDING_TARGET);
    with_hooks(
        &ws,
        "    t.output_end.append(lambda ctx, build: fail(\"END-HOOK-FAILED\"))\n",
    );
    let (status, stderr, _ws) = ws.start(&["run-status"]).finish();
    assert_ne!(status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("END-HOOK-FAILED"), "{stderr}");
    assert!(!stderr.contains("BUILD-SUCCESS True"), "{stderr}");
}

/// `ctx.bazel.run` of a target that does not build ends its console all the
/// same: `run.wait()` raises the build's failure after the `output_end`
/// hooks ran and the console's end was shown.
#[test]
fn a_failed_ctx_bazel_run_ends_its_console() {
    let ws = Workspace::new(RECORDING_TARGET);
    std::fs::remove_file(ws.root().join("t.sh")).expect("removing t.sh");
    with_hooks(
        &ws,
        "    t.output_end.append(lambda ctx, build: print(\"END-HOOK-RAN\"))\n",
    );
    let (status, stderr, ws) = ws.start(&["run-one"]).finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    let end = stderr.find("END-HOOK-RAN").expect(&stderr);
    let footer = stderr.find("Bazel's raw log:").expect(&stderr);
    let failed = stderr.find("RUN-FAILED True").expect(&stderr);
    assert!(footer < failed && end < failed, "{stderr}");
    assert!(ws.runs().is_empty());
}

/// A console hook's error on a `ctx.bazel.run` whose target does not build
/// fails the task, ahead of the build's own failure, which the task catches.
#[test]
fn a_failed_ctx_bazel_run_raises_its_hook_error() {
    let ws = Workspace::new(RECORDING_TARGET);
    std::fs::remove_file(ws.root().join("t.sh")).expect("removing t.sh");
    with_hooks(
        &ws,
        "    t.output_end.append(lambda ctx, build: fail(\"END-HOOK-FAILED\"))\n",
    );
    let (status, stderr, ws) = ws.start(&["run-one"]).finish();
    assert_ne!(status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("END-HOOK-FAILED"), "{stderr}");
    assert!(
        !stderr.contains("RUN-FAILED"),
        "the build's failure came first:\n{stderr}"
    );
    assert!(ws.runs().is_empty());
}

/// A program that waits for `$RUN_LOG.release` (at most 20s), then says
/// so on stderr and records its run.
const WAITING_TARGET: &str = r#"#!/bin/sh
i=0
while [ ! -e "$RUN_LOG.release" ] && [ $i -lt 200 ]; do sleep 0.1; i=$((i+1)); done
echo PROGRAM-EXITING >&2
echo "version=1" >> "$RUN_LOG"
"#;

/// `run.wait()` ends the build's console before it waits for the program,
/// so a feature drawing its own screen gets frames while a long-running
/// program runs, not only once it exits.
#[test]
fn a_ctx_bazel_run_ends_its_console_before_its_program_exits() {
    let ws = Workspace::new(WAITING_TARGET);
    with_hooks(
        &ws,
        "    t.output_display = \"none\"\n    t.output_frame.append(lambda ctx, build: print(\"FRAME-HOOK-RAN\"))\n",
    );
    let release = ws.state().join("runs.log.release");
    let mut session = ws.start(&["run-one"]);
    session
        .cli
        .wait_until("a frame", |stderr| stderr.contains("FRAME-HOOK-RAN"));
    std::fs::write(&release, "").expect("releasing the program");
    let (status, stderr, ws) = session.finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    let frame = stderr.find("FRAME-HOOK-RAN").expect(&stderr);
    let exiting = stderr.find("PROGRAM-EXITING").expect(&stderr);
    assert!(
        frame < exiting,
        "no frame before the program exited:\n{stderr}"
    );
    assert!(stderr.contains("RUN-FAILED False"), "{stderr}");
    assert_eq!(ws.runs().len(), 1, "{stderr}");
}

/// A program that lets go of the CLI's streams, takes 3s, then records its
/// run.
const SLOW_TARGET: &str = r#"#!/bin/sh
exec >/dev/null 2>&1
sleep 3
echo "version=1" >> "$RUN_LOG"
"#;

/// A console hook's error raised by `run.wait()` waits for the program
/// first, so none is left running past the task.
#[test]
fn a_ctx_bazel_run_hook_error_waits_for_its_program() {
    let ws = Workspace::new(SLOW_TARGET);
    with_hooks(
        &ws,
        "    t.output_end.append(lambda ctx, build: fail(\"END-HOOK-FAILED\"))\n",
    );
    let (status, stderr, ws) = ws.start(&["run-one"]).finish();
    assert_ne!(status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("END-HOOK-FAILED"), "{stderr}");
    assert_eq!(
        ws.runs().len(),
        1,
        "the program outlived the task:\n{stderr}"
    );
}

/// A target whose executable is a symlink to its source, as `sh_binary`
/// makes it, runs as well.
#[test]
fn run_runs_a_target_whose_executable_is_a_symlink() {
    use std::os::unix::fs::PermissionsExt;
    let ws = Workspace::new(RECORDING_TARGET);
    let script = ws.root().join("t.sh");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("making t.sh executable");
    let rule = RULE.replace(r#""t.sh","#, r#""t.sh", "action": "symlink","#);
    assert_ne!(rule, RULE, "the rule asks for a symlink");
    ws.write("t.basil.json", &rule);
    let (status, stderr, ws) = ws.start(&["run", "//:t"]).finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(ws.runs().len(), 1, "{stderr}");
    let exe = ws
        .state()
        .join("output_base/execroot/_main/bazel-out/basil-fastbuild/bin/t");
    let target = std::fs::read_link(&exe).expect("the executable is a symlink");
    assert_eq!(canonical(target), canonical(ws.root().join("t.sh")));
}

/// A target that fails ends the task with its exit code.
#[test]
fn run_ends_with_the_targets_exit_code() {
    let ws = Workspace::new(&format!("{RECORDING_TARGET}exit 3\n"));
    let (status, stderr, ws) = ws.start(&["run", "//:t"]).finish();
    assert_eq!(status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("//:t exited 3"), "{stderr}");
    assert_eq!(ws.runs().len(), 1);
}

/// Make the workspace file `name` mode 755, so a script that cannot start
/// fails on its `#!` line, not on its permissions.
fn make_executable(ws: &Workspace, name: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(ws.root().join(name), std::fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|e| panic!("chmod {name}: {e}"));
}

/// `stderr` says, with no traceback, that `//:<name>`'s program could not
/// start, naming its file.
fn assert_could_not_start(stderr: &str, name: &str) {
    let line = stderr
        .lines()
        .find(|l| l.contains("could not start"))
        .unwrap_or_default();
    assert!(line.contains(&format!("//:{name}: `")), "{stderr}");
    assert!(
        line.contains(&format!("/{name}` could not start: ")),
        "{stderr}"
    );
    assert!(!stderr.contains("Traceback"), "{stderr}");
}

/// A target whose program cannot start (a bad `#!` line) ends the task with
/// exit 1 and an error naming the file, not a traceback.
#[test]
fn run_reports_a_target_that_cannot_start() {
    let ws = Workspace::new(CANNOT_START);
    make_executable(&ws, "t.sh");
    let (status, stderr, _ws) = ws.start(&["run", "//:t"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert_could_not_start(&stderr, "t");
}

/// `ws`'s config with a `build_end` hook that prints `HOLDING-AFTER-BUILD`
/// and holds the task until Ctrl-C, so a test can press it after the build
/// and before the target starts.
fn hold_after_build(ws: &Workspace) {
    let config = std::fs::read_to_string(ws.root().join(".aspect/config.axl")).unwrap();
    ws.write(
        ".aspect/config.axl",
        &format!(
            "{config}    t.build_end.append(_hold)\n\ndef _hold(ctx, code):\n    print(\"HOLDING-AFTER-BUILD\")\n    ctx.cancellation.root.wait(timeout_ms = 30000)\n"
        ),
    );
}

/// Ctrl-C after the build, before the target starts, starts nothing and
/// ends the task with exit 130. A program spawned after Ctrl-C is not bound
/// to it, so a short one would run and end the task with its own code.
#[test]
fn run_starts_nothing_after_ctrl_c_once_the_build_is_done() {
    let ws = Workspace::new(RECORDING_TARGET);
    hold_after_build(&ws);
    let mut session = ws.start(&["run", "//:t"]);
    session.cli.wait_until("the build's end", |stderr| {
        stderr.contains("HOLDING-AFTER-BUILD")
    });
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(130), "{stderr}");
    assert!(stderr.contains("Cancelled run task (exit 130)"), "{stderr}");
    assert!(ws.runs().is_empty(), "{stderr}");
}

/// A target that does not build is not run.
#[test]
fn run_of_a_target_that_does_not_build_runs_nothing() {
    let ws = Workspace::new(RECORDING_TARGET);
    std::fs::remove_file(ws.root().join("t.sh")).expect("removing t.sh");
    let (status, stderr, ws) = ws.start(&["run", "//:t"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("missing input file 't.sh'"), "{stderr}");
    assert!(ws.runs().is_empty());
}

/// A target that exits runs once when the first build is done, and the
/// rebuilt target runs after an edit to its source. Ctrl-C ends the session.
#[test]
fn run_watch_runs_the_rebuilt_target_after_an_edit_to_its_source() {
    let mut session = Workspace::new(RECORDING_TARGET).start(&["run", "//:t", "--watch"]);
    let first = session.wait_for_runs(1);
    assert_eq!(first[0]["version"], "1");
    session
        .ws
        .write("t.sh", &RECORDING_TARGET.replace("version=1", "version=2"));
    let second = session.wait_for_runs(2);
    assert_eq!(second[1]["version"], "2", "runs the rebuilt target");
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(ws.builds(), 2, "{stderr}");
    assert_eq!(ws.runs().len(), 2, "{stderr}");
}

/// The target runs again after a rebuild rewrites its executable with an
/// action that is not a spawn, as `ctx.actions.write` and `expand_template`
/// are, which the execution log does not list.
#[test]
fn run_watch_runs_the_target_again_after_a_rebuild_writes_its_executable() {
    let ws = Workspace::new(RECORDING_TARGET);
    ws.write(
        "t.basil.json",
        &RULE.replace(r#""t.sh","#, r#""t.sh", "action": "write","#),
    );
    let mut session = ws.start(&["run", "//:t", "--watch"]);
    session.wait_for_runs(1);
    session.cli.wait_until("the target's exit", |stderr| {
        stderr.contains("progress=//:t exited with code 0")
    });
    session
        .ws
        .write("t.sh", &RECORDING_TARGET.replace("version=1", "version=2"));
    let runs = session.wait_for_runs(2);
    assert_eq!(runs[1]["version"], "2", "runs the rewritten executable");
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(ws.builds(), 2, "{stderr}");
}

/// A target that has exited runs again after an edit to Bazel's module
/// lockfile, which can change the external repositories it runs, files
/// the session never reads.
#[test]
fn run_watch_runs_the_target_again_after_an_edit_to_the_module_lockfile() {
    let mut session = Workspace::new(RECORDING_TARGET).start(&["run", "//:t", "--watch"]);
    session.wait_for_runs(1);
    session.cli.wait_until("the target's exit", |stderr| {
        stderr.contains("progress=//:t exited with code 0")
    });
    session.ws.write("MODULE.bazel.lock", "{}");
    session.wait_for_runs(2);
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(ws.builds(), 2, "{stderr}");
}

/// A session that starts without a module lockfile does not run its target
/// again when the first build writes one, as Bazel does: the lockfile
/// counts by its content from one build to the next, not by its events.
#[test]
fn run_watch_keeps_an_exited_target_stopped_when_its_build_writes_the_lockfile() {
    let ws = Workspace::new(RECORDING_TARGET);
    ws.write(
        "t.basil.json",
        &RULE.replace(r#""t.sh","#, r#""t.sh", "module_lock": true,"#),
    );
    let mut session = ws.start(&["run", "//:t", "--watch"]);
    session.wait_for_runs(1);
    // The lockfile's event rebuilds, while the target runs or once it has
    // exited.
    session.cli.wait_until("the rebuild's verdict", |stderr| {
        stderr.contains("progress=//:t unchanged")
    });
    assert_eq!(session.ws.builds(), 2, "{}", session.cli.stderr);
    assert_eq!(session.ws.runs().len(), 1, "{}", session.cli.stderr);
    session
        .ws
        .write("MODULE.bazel.lock", "{\"lockFileVersion\": 25}\n");
    session.wait_for_runs(2);
    let (status, stderr, _ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
}

/// After an edit to a data file in its runfiles, the target runs again and
/// reads the new content through its runfiles.
#[test]
fn run_watch_runs_the_target_with_its_new_data_after_an_edit_to_it() {
    let mut session = Workspace::new(RECORDING_TARGET).start(&["run", "//:t", "--watch"]);
    session.wait_for_runs(1);
    session.ws.write("data.txt", "data 2");
    let runs = session.wait_for_runs(2);
    assert_eq!(runs[1]["data"], "data 2");
    let (status, stderr, _ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
}

/// A `BazelTrait.rc_flags` hook's flag comes after `extra_flags` in the
/// first build and in every rebuild.
#[test]
fn run_watch_puts_a_hook_flag_last_in_every_build() {
    let ws = Workspace::new(RECORDING_TARGET);
    let config = std::fs::read_to_string(ws.root().join(".aspect/config.axl")).unwrap();
    ws.write(
        ".aspect/config.axl",
        &format!(
            "{config}    t.extra_flags.append(\"--jobs=7\")\n    t.rc_flags.append(lambda ctx, rc, command: [\"--jobs=9\"])\n"
        ),
    );
    let mut session = ws.start(&["run", "//:t", "--watch"]);
    session.wait_for_runs(1);
    session.ws.write("data.txt", "data 2");
    session.wait_for_runs(2);
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    let log = std::fs::read_to_string(ws.state().join("argv.log")).unwrap_or_default();
    let jobs: Vec<Option<&str>> = log
        .lines()
        .filter(|l| l.split_whitespace().any(|a| a == "build"))
        .map(|l| {
            l.split_whitespace()
                .filter_map(|a| a.strip_prefix("--jobs="))
                .next_back()
        })
        .collect();
    assert_eq!(jobs, [Some("9"), Some("9")], "{log}");
}

/// A rebuild that fails runs nothing, and the build that fixes it runs the
/// target again with what changed while the build was broken: an edit to a
/// data file in its runfiles during the failed rebuilds reaches the fixed
/// one. No action reads that file, so only the edit carried over from the
/// failed builds can make the fixed one run the target.
#[test]
fn run_watch_runs_nothing_after_a_failed_rebuild_until_a_fixed_one() {
    let mut session = Workspace::new(RECORDING_TARGET).start(&["run", "//:t", "--watch"]);
    session.wait_for_runs(1);
    session
        .ws
        .write("t.basil.json", &RULE.replace("t.sh", "missing.sh"));
    session.cli.wait_until("the failed rebuild", |stderr| {
        stderr.contains("build_end=1")
    });
    session.ws.write("data.txt", "data 2");
    session
        .cli
        .wait_until("the second failed rebuild", |stderr| {
            stderr.matches("build_end=1").count() >= 2
        });
    assert_eq!(session.ws.runs().len(), 1, "{}", session.cli.stderr);
    session.ws.write("t.basil.json", RULE);
    let runs = session.wait_for_runs(2);
    assert_eq!(runs[1]["data"], "data 2");
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(ws.builds(), 4, "{stderr}");
    assert_eq!(ws.runs().len(), 2, "{stderr}");
}

/// A target that has exited stays stopped through a rebuild that changed
/// nothing it runs, and runs again once one does.
#[test]
fn run_watch_keeps_an_exited_target_stopped_through_an_unrelated_edit() {
    let mut session = Workspace::new(RECORDING_TARGET).start(&["run", "//:t", "--watch"]);
    session.wait_for_runs(1);
    session.cli.wait_until("the target's exit", |stderr| {
        stderr.contains("progress=//:t exited with code 0")
    });
    session.ws.write("other.txt", "other 2");
    session.cli.wait_until("the rebuild's verdict", |stderr| {
        stderr.contains("progress=//:t unchanged since it exited")
    });
    assert_eq!(session.ws.builds(), 2, "{}", session.cli.stderr);
    assert_eq!(session.ws.runs().len(), 1, "{}", session.cli.stderr);
    session.ws.write("data.txt", "data 2");
    let runs = session.wait_for_runs(2);
    assert_eq!(runs[1]["data"], "data 2");
    let (status, stderr, _ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
}

/// A target still running is kept through a rebuild that changed nothing it
/// runs: an edit to a file outside its runfiles rebuilds and reports it
/// unchanged. The test then stops the target itself, so the session ends as
/// one whose target has exited.
#[test]
fn run_watch_keeps_a_running_target_through_an_unrelated_edit() {
    let script = format!("{RECORDING_TARGET}exec sleep 120\n");
    let mut session = Workspace::new(&script).start(&["run", "//:t", "--watch"]);
    let first = session.wait_for_runs(1);
    let pid: libc::pid_t = first[0]["pid"].parse().expect("pid");
    session.ws.write("other.txt", "other 2");
    session.cli.wait_until("the rebuild's verdict", |stderr| {
        stderr.contains("progress=//:t unchanged")
    });
    assert_eq!(session.ws.builds(), 2, "{}", session.cli.stderr);
    assert_eq!(session.ws.runs().len(), 1, "{}", session.cli.stderr);
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "the target still runs");

    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    session.cli.wait_until("the target's exit", |stderr| {
        stderr.contains("progress=//:t exited with code")
    });
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(ws.runs().len(), 1, "{stderr}");
}

fn names(runs: &[HashMap<String, String>]) -> Vec<&str> {
    runs.iter().map(|run| run["name"].as_str()).collect()
}

fn is_running(pid: &str) -> bool {
    let pid: libc::pid_t = pid.parse().expect("pid");
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Several targets build in one build and run side by side, each once, and
/// the task ends once each has exited.
#[test]
fn run_runs_several_targets_side_by_side() {
    let ws = Workspace::new(&format!("{RECORDING_TARGET}{WAIT_FOR_U}"))
        .with_u(&format!("{RECORDING_U}{U_STARTED}"));
    let (status, stderr, ws) = ws.start(&["run", "//:t", "//:u"]).finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("Ran //:t, //:u"), "{stderr}");
    assert_eq!(ws.builds(), 1, "{stderr}");
    let runs = ws.runs();
    let mut ran = names(&runs);
    ran.sort();
    assert_eq!(ran, ["t", "u"], "{runs:#?}");
}

/// The first target to exit non-zero stops the others, and its exit code is
/// the task's.
#[test]
fn run_stops_the_other_targets_when_one_fails() {
    let ws = Workspace::new(&format!("{RECORDING_TARGET}{WAIT_FOR_U}exit 3\n"))
        .with_u(&format!("{RECORDING_U}{U_STARTED}exec sleep 120\n"));
    let (status, stderr, ws) = ws.start(&["run", "//:t", "//:u"]).finish();
    assert_eq!(status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("//:t exited 3"), "{stderr}");
    let runs = ws.runs();
    let u = runs.iter().find(|run| run["name"] == "u").expect("u ran");
    assert!(!is_running(&u["pid"]), "//:u was stopped: {stderr}");
}

/// A target whose program cannot start ends a run of several with exit 1
/// and an error naming the file, and stops the targets started before it.
#[test]
fn run_stops_the_other_targets_when_one_cannot_start() {
    let ws = Workspace::new(&format!("{RECORDING_TARGET}exec sleep 120\n")).with_u(CANNOT_START);
    make_executable(&ws, "u.sh");
    let (status, stderr, ws) = ws.start(&["run", "//:t", "//:u"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert_could_not_start(&stderr, "u");
    for run in ws.runs() {
        assert!(!is_running(&run["pid"]), "//:t was stopped: {stderr}");
    }
}

/// Ctrl-C stops every target, and the run, failed by the interrupted
/// targets' exits, reads `Cancelled`.
#[test]
fn run_stops_every_target_on_ctrl_c() {
    let ws = Workspace::new(&format!("{RECORDING_TARGET}exec sleep 120\n"))
        .with_u(&format!("{RECORDING_U}exec sleep 120\n"));
    let mut session = ws.start(&["run", "//:t", "//:u"]);
    let runs = session.wait_for_runs(2);
    let (status, stderr, _ws) = session.interrupt();
    assert_eq!(status.code(), Some(130), "{stderr}");
    assert!(stderr.contains("Cancelled run task (exit 130)"), "{stderr}");
    for run in &runs {
        assert!(
            !is_running(&run["pid"]),
            "{} was stopped: {stderr}",
            run["name"]
        );
    }
}

/// Arguments after `--` need a single target, so they never go to the wrong
/// one; the task ends before building.
#[test]
fn run_refuses_forwarded_arguments_with_several_targets() {
    let ws = Workspace::new(RECORDING_TARGET).with_u(RECORDING_U);
    let (status, stderr, ws) = ws.start(&["run", "//:t", "//:u", "--", "a"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("arguments after `--` need a single target, not 2"),
        "{stderr}"
    );
    assert_eq!(ws.builds(), 0, "{stderr}");
}

/// A target named twice is refused before building.
#[test]
fn run_refuses_a_target_listed_twice() {
    let ws = Workspace::new(RECORDING_TARGET);
    let (status, stderr, ws) = ws.start(&["run", "//:t", "//:t"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("//:t is listed twice"), "{stderr}");
    assert_eq!(ws.builds(), 0, "{stderr}");
}

/// With several targets, a word that is not a label is refused before
/// building: `bazel run //:t a` would pass `a` to the program.
#[test]
fn run_refuses_a_bare_word_with_several_targets() {
    let ws = Workspace::new(RECORDING_TARGET);
    let (status, stderr, ws) = ws.start(&["run", "//:t", "hello"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("hello is not a target label; pass arguments to the program after `--`"),
        "{stderr}"
    );
    assert_eq!(ws.builds(), 0, "{stderr}");
}

/// With at most one distinct label, a stray word gets the `--` advice:
/// `aspect run a b` and `aspect run //:t //:t hello` name one target.
#[test]
fn run_refuses_a_stray_word_with_at_most_one_label_pointing_at_dashes() {
    for (args, word) in [
        (&["run", "a", "b"][..], "a"),
        (&["run", "//:t", "//:t", "hello"][..], "hello"),
    ] {
        let ws = Workspace::new(RECORDING_TARGET);
        let (status, stderr, ws) = ws.start(args).finish();
        assert_eq!(status.code(), Some(1), "{args:?}: {stderr}");
        assert!(
            stderr.contains(&format!(
                "{word} is not a target label; pass arguments to the program after `--`"
            )),
            "{args:?}: {stderr}"
        );
        assert_eq!(ws.builds(), 0, "{args:?}: {stderr}");
    }
}

/// With two real targets, the advice is the rule's `args`: after `--`,
/// arguments need a single target.
#[test]
fn run_refuses_a_bare_word_with_two_targets_pointing_at_args() {
    let ws = Workspace::new(RECORDING_TARGET);
    let (status, stderr, ws) = ws.start(&["run", "//:t", "//:u", "hello"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "hello is not a target label; arguments need a single target, so give each target its arguments in its rule's `args`"
        ),
        "{stderr}"
    );
    assert_eq!(ws.builds(), 0, "{stderr}");
}

/// With several targets, a path, or a word naming a file from the working
/// directory, reads as a program argument and is refused before building.
#[test]
fn run_refuses_a_path_among_several_targets() {
    for word in ["../data.txt", "dir/notes.txt"] {
        let ws = Workspace::new(RECORDING_TARGET);
        std::fs::create_dir_all(ws.root().join("sub/dir")).expect("sub/dir");
        ws.write("sub/dir/notes.txt", "notes");
        let (status, stderr, ws) = ws.start(&["run", "//:t", word]).finish();
        assert_eq!(status.code(), Some(1), "{word}: {stderr}");
        assert!(
            stderr.contains(&format!("{word} is not a target label")),
            "{word}: {stderr}"
        );
        assert_eq!(ws.builds(), 0, "{word}: {stderr}");
    }
}

/// A label from the root or of a repository is never taken for a path,
/// even when `/bin/sh` exists as a file, and a package directory is a
/// target; none of them is refused before the build.
#[test]
fn run_takes_labels_and_package_paths_among_several_targets_as_targets() {
    for word in ["//bin/sh", "@repo//pkg:t", "dir/pkg"] {
        let ws = Workspace::new(RECORDING_TARGET);
        std::fs::create_dir_all(ws.root().join("sub/dir/pkg")).expect("sub/dir/pkg");
        let (_status, stderr, ws) = ws.start(&["run", "//:t", word]).finish();
        assert!(
            !stderr.contains("is not a target label"),
            "{word}: {stderr}"
        );
        assert_eq!(ws.builds(), 1, "{word}: {stderr}");
    }
}

/// When one of several targets does not build, none runs.
#[test]
fn run_of_several_targets_where_one_does_not_build_runs_nothing() {
    let ws = Workspace::new(RECORDING_TARGET).with_u(RECORDING_U);
    std::fs::remove_file(ws.root().join("u.sh")).expect("removing u.sh");
    let (status, stderr, ws) = ws.start(&["run", "//:t", "//:u"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("missing input file 'u.sh'"), "{stderr}");
    assert!(ws.runs().is_empty(), "{stderr}");
}

/// A target and an alias of it run one program, so they are refused after
/// the build, which resolves both at once, and nothing runs.
#[test]
fn run_refuses_a_target_and_an_alias_of_it() {
    let ws = Workspace::new(RECORDING_TARGET);
    ws.write("a.basil.json", r#"{"actual": "//:t"}"#);
    let (status, stderr, ws) = ws.start(&["run", "//:t", "//:a"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("build_end=0"), "{stderr}");
    assert!(
        stderr.contains("//:t and //:a are the same target; each target runs once"),
        "{stderr}"
    );
    assert!(ws.runs().is_empty(), "{stderr}");
}

/// Under `--watch`, a rebuild that makes two targets one program ends the
/// watch with exit 1 and stops every target it was running.
#[test]
fn run_watch_stops_every_target_when_a_rebuild_makes_two_targets_one() {
    let ws = Workspace::new(&format!("{RECORDING_TARGET}exec sleep 120\n"))
        .with_u(&format!("{RECORDING_U}exec sleep 120\n"));
    let mut session = ws.start(&["run", "//:t", "//:u", "--watch"]);
    let runs = session.wait_for_runs(2);
    session.ws.write("u.basil.json", r#"{"actual": "//:t"}"#);
    let (status, stderr, ws) = session.finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("//:t and //:u are the same target; each target runs once"),
        "{stderr}"
    );
    for run in &runs {
        assert!(
            !is_running(&run["pid"]),
            "{} was stopped: {stderr}",
            run["name"]
        );
    }
    assert_eq!(ws.runs().len(), 2, "{stderr}");
}

/// Progress lines name up to three targets, then how many more.
#[test]
fn run_names_the_first_two_of_four_targets_and_how_many_more() {
    let ws = Workspace::new(RECORDING_TARGET).with_u(RECORDING_U);
    for name in ["v", "w"] {
        ws.write(&format!("{name}.sh"), RECORDING_U);
        ws.write(
            &format!("{name}.basil.json"),
            &format!(r#"{{"executable": "{name}.sh", "data": ["other.txt"]}}"#),
        );
    }
    let (status, stderr, ws) = ws.start(&["run", "//:t", "//:u", "//:v", "//:w"]).finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("Ran //:t, //:u and 2 more"), "{stderr}");
    let runs = ws.runs();
    let mut ran = names(&runs);
    ran.sort();
    assert_eq!(ran, ["t", "u", "v", "w"], "{runs:#?}");
}

/// Under `--watch`, a target that exits non-zero leaves the others running,
/// and Ctrl-C stops them.
#[test]
fn run_watch_keeps_the_other_targets_running_when_one_exits() {
    let ws = Workspace::new(&format!("{RECORDING_TARGET}{WAIT_FOR_U}exit 3\n"))
        .with_u(&format!("{RECORDING_U}{U_STARTED}exec sleep 120\n"));
    let mut session = ws.start(&["run", "//:t", "//:u", "--watch"]);
    let runs = session.wait_for_runs(2);
    session.cli.wait_until("//:t's exit", |stderr| {
        stderr.contains("progress=//:t exited with code 3")
    });
    let u = runs
        .iter()
        .find(|run| run["name"] == "u")
        .expect("u ran")
        .clone();
    assert!(
        is_running(&u["pid"]),
        "//:u still runs: {}",
        session.cli.stderr
    );
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(!is_running(&u["pid"]), "//:u was stopped: {stderr}");
    assert_eq!(ws.runs().len(), 2, "{stderr}");
}

/// Under `--watch`, one rebuild covers every target, and each runs again
/// only when the rebuild changed what it runs.
#[test]
fn run_watch_reruns_only_the_target_whose_runfiles_changed() {
    let ws = Workspace::new(RECORDING_TARGET).with_u(RECORDING_U);
    let mut session = ws.start(&["run", "//:t", "//:u", "--watch"]);
    session.wait_for_runs(2);
    session.cli.wait_until("both targets' exits", |stderr| {
        stderr.contains("progress=//:t exited with code 0")
            && stderr.contains("progress=//:u exited with code 0")
    });

    session.ws.write("data.txt", "data 2");
    let runs = session.wait_for_runs(3);
    assert_eq!(runs[2]["name"], "t", "{runs:#?}");
    assert_eq!(runs[2]["data"], "data 2");
    session.cli.wait_until("//:u kept stopped", |stderr| {
        stderr.contains("progress=//:u unchanged since it exited")
    });

    session.ws.write("other.txt", "other 2");
    let runs = session.wait_for_runs(4);
    assert_eq!(runs[3]["name"], "u", "{runs:#?}");
    assert_eq!(runs[3]["data"], "other 2");
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(ws.builds(), 3, "{stderr}");
    assert_eq!(ws.runs().len(), 4, "{stderr}");
}

/// Under `--watch`, a failed rebuild leaves no target anything to start,
/// even one that built in it: when `//:t`'s required protocol connection
/// times out after a rebuild that failed on `//:u` alone, `//:t` switches to
/// its fallback when it next starts, after the next successful build, not at
/// once.
#[test]
fn run_watch_defers_a_switch_after_a_rebuild_another_target_failed() {
    let ws = Workspace::new(&format!("{RECORDING_TARGET}exec sleep 120\n")).with_u(RECORDING_U);
    ws.write(
        "t.basil.json",
        r#"{"executable": "t.sh", "data": ["data.txt"], "tags": ["supports_incremental_build_protocol", "ibazel_notify_changes"]}"#,
    );
    let mut session = ws.start_with_env(
        &["run", "//:t", "//:u", "--watch"],
        &[("ASPECT_WATCH_CONNECTION_TIMEOUT_MS", "8000")],
    );
    session.wait_for_runs(2);

    std::fs::remove_file(session.ws.root().join("u.sh")).expect("removing u.sh");
    session.cli.wait_until("the failed rebuild", |stderr| {
        stderr.contains("progress=Build failed; watching for changes...")
    });
    session
        .cli
        .wait_until("the connection's timeout", |stderr| {
            stderr.contains("connection failed; using ibazel")
        });
    assert!(
        session
            .cli
            .stderr
            .contains("//:t: incremental-build-protocol connection failed; using ibazel when the target next starts"),
        "{}",
        session.cli.stderr
    );
    let t_runs = |state: &Path| {
        names(&runs(state))
            .iter()
            .filter(|name| **name == "t")
            .count()
    };
    assert_eq!(t_runs(&session.ws.state()), 1, "{}", session.cli.stderr);

    session.ws.write("u.sh", RECORDING_U);
    let state = session.ws.state();
    session
        .cli
        .wait_until("//:t's restart", |_| t_runs(&state) == 2);
    let (status, stderr, _ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
}

/// Under `--watch`, Ctrl-C while a rebuild restarts the target ends the
/// watch without starting it again: the old process stops, and no new one
/// runs.
#[test]
fn run_watch_starts_nothing_after_ctrl_c_during_a_restart() {
    let ws = Workspace::new(&format!(
        "{RECORDING_TARGET}trap ': > \"$RUN_LOG.stopping\"; sleep 1; exit 0' INT\nwhile :; do sleep 0.1; done\n"
    ));
    let mut session = ws.start(&["run", "//:t", "--watch"]);
    session.wait_for_runs(1);

    session.ws.write("data.txt", "data 2");
    let stopping = session.ws.state().join("runs.log.stopping");
    session
        .cli
        .wait_until("the restart's stop", |_| stopping.exists());
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(ws.runs().len(), 1, "{stderr}");
}

/// Under `--watch`, a target whose program cannot start is reported, the
/// others run, and the watch goes on: once its script is fixed, the rebuild
/// starts it.
#[test]
fn run_watch_starts_a_target_that_could_not_start_once_fixed() {
    let ws = Workspace::new(CANNOT_START).with_u(RECORDING_U);
    make_executable(&ws, "t.sh");
    let mut session = ws.start(&["run", "//:t", "//:u", "--watch"]);
    session
        .cli
        .wait_until("//:t's error", |stderr| stderr.contains("could not start"));
    assert_could_not_start(&session.cli.stderr, "t");
    let runs = session.wait_for_runs(1);
    assert_eq!(names(&runs), ["u"], "{runs:#?}");

    session.ws.write("t.sh", RECORDING_TARGET);
    let runs = session.wait_for_runs(2);
    assert_eq!(runs[1]["name"], "t", "{runs:#?}");
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("Traceback"), "{stderr}");
    assert_eq!(ws.runs().len(), 2, "{stderr}");
}
