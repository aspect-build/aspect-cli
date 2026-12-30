//! `aspect run` builds a target for running and runs what it built, as
//! `bazel run` does: the rule's `args` ahead of the forwarded ones, its
//! environment, the runfiles tree as the working directory, and the target's
//! exit code as the task's. `aspect run --watch` runs it once the first build
//! is done and rebuilds after each settled batch of workspace changes. A
//! target that has exited runs again after a successful rebuild that changed
//! what it runs, counting what changed during failed rebuilds before it; one
//! still running is kept through a rebuild that changed nothing it runs.
//! Several targets build in one build and run side by side; under `--watch`
//! each is judged by what a rebuild changed of its own. A runset declared in
//! config.axl starts its members, targets and commands, in the order their
//! `after` lists give, each once what it waits for is ready.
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

/// The workspace's config.axl, its `config` ending with `extra`, indented
/// for it, such as runset declarations.
fn config(extra: &str) -> String {
    format!(
        r#"load("@aspect//runset.axl", "RunTrait", "command_ready", "http_ready", "run_command", "run_target", "runset", "tcp_ready")
load("@aspect//traits.axl", "BazelTrait", "Phases")

def _progress(ctx, update):
    if update.kind == "bazel_results" and update.progress.body:
        print("progress=%s" % update.progress.body)

def config(ctx: ConfigContext):
    ctx.traits[Phases].task_update.append(_progress)
    t = ctx.traits[BazelTrait]
    t.extra_flags.append("--scenario=runnable")
    t.build_end.append(lambda ctx, code: print("build_end=%d" % code))
{extra}
"#
    )
}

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
        this.write(".aspect/config.axl", &config(""));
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

    /// Declare runsets: `declarations` are statements of `config`, such as
    /// `ctx.traits[RunTrait].runsets["dev"] = runset(...)`, one per line.
    fn with_runsets(self, declarations: &str) -> Self {
        let indented: String = declarations
            .lines()
            .map(|line| format!("    {line}\n"))
            .collect();
        self.write(".aspect/config.axl", &config(&indented));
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
    assert!(stderr.contains("//:t exited with code 3"), "{stderr}");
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
    assert!(stderr.contains("//:t exited with code 3"), "{stderr}");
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

/// A runset starts each member once what its `after` lists is ready: a
/// `once` command when it exits 0, a target when its `ready` check passes.
/// Each target member runs with its own `args` after the rule's and its
/// `env` over the rule's.
#[test]
fn run_starts_a_runset_in_order() {
    // //:u stays up until //:t has started, so it cannot exit before its
    // check passes however slow the machine.
    let t_started = ": > \"$RUN_LOG.t\"\n";
    let wait_for_t =
        "i=0\nwhile [ ! -e \"$RUN_LOG.t\" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i + 1)); done\n";
    let ws = Workspace::new(&format!("{RECORDING_TARGET}{t_started}"))
        .with_u(&format!("{RECORDING_U}{U_STARTED}{wait_for_t}"))
        .with_runsets(
            r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_command("prep", ["sh", "-c", "echo prep > \"$RUN_LOG.prep\""], once = True),
    run_target("//:u", after = ["prep"], ready = command_ready(["sh", "-c", "test -e \"$RUN_LOG.u\""])),
    run_target("//:t", after = ["//:u"], args = ["--from-set"], env = {"RULE_ENV": "from-set"}),
)"#,
        );
    let (status, stderr, ws) = ws.start(&["run", "dev"]).finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("Ran runset dev"), "{stderr}");
    assert!(stderr.contains("progress=//:u is ready"), "{stderr}");
    assert_eq!(ws.builds(), 1, "{stderr}");
    let prep = std::fs::read_to_string(ws.state().join("runs.log.prep")).expect("prep ran");
    assert_eq!(prep.trim(), "prep");
    let runs = ws.runs();
    assert_eq!(names(&runs), ["u", "t"], "{runs:#?}");
    assert_eq!(runs[1]["args"], "[--from-rule][--from-set]");
    assert_eq!(runs[1]["rule_env"], "from-set");
}

/// A member whose `ready` check has not passed by its timeout stops the
/// runset; what waits for it never starts.
#[test]
fn run_stops_a_runset_whose_member_is_not_ready_in_time() {
    let ws = Workspace::new(RECORDING_TARGET).with_runsets(
        r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_command("db", ["sh", "-c", "echo $$ > \"$RUN_LOG.db\"; exec sleep 60"], ready = tcp_ready(1, host = "127.0.0.1", timeout_ms = 500)),
    run_target("//:t", after = ["db"]),
)"#,
    );
    let started = std::time::Instant::now();
    let (status, stderr, ws) = ws.start(&["run", "dev"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("db not ready after 500ms"), "{stderr}");
    // Well before db's own 60 seconds end: the timeout stopped it.
    assert!(started.elapsed().as_secs() < 55, "{stderr}");
    assert!(ws.runs().is_empty(), "{stderr}");
    let db = std::fs::read_to_string(ws.state().join("runs.log.db")).expect("db ran");
    assert!(!is_running(db.trim()), "db was stopped: {stderr}");
}

/// A `once` member that exits non-zero stops the runset with its code.
#[test]
fn run_stops_a_runset_when_a_once_member_fails() {
    let ws = Workspace::new(RECORDING_TARGET).with_runsets(
        r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_command("migrate", ["sh", "-c", "exit 4"], once = True),
    run_target("//:t", after = ["migrate"]),
)"#,
    );
    let (status, stderr, ws) = ws.start(&["run", "dev"]).finish();
    assert_eq!(status.code(), Some(4), "{stderr}");
    assert!(stderr.contains("migrate exited with code 4"), "{stderr}");
    assert!(ws.runs().is_empty(), "{stderr}");
}

/// A runset runs on its own and takes no arguments after `--`; both are
/// refused before building.
#[test]
fn run_refuses_a_runset_with_targets_or_arguments() {
    let declare = r#"ctx.traits[RunTrait].runsets["dev"] = runset(run_target("//:t"))"#;
    let ws = Workspace::new(RECORDING_TARGET).with_runsets(declare);
    let (status, stderr, ws) = ws.start(&["run", "dev", "//:t"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("dev is a runset, which runs on its own"),
        "{stderr}"
    );
    assert_eq!(ws.builds(), 0, "{stderr}");

    let ws = Workspace::new(RECORDING_TARGET).with_runsets(declare);
    let (status, stderr, ws) = ws.start(&["run", "dev", "--", "a"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("arguments after `--` do not reach a runset's members"),
        "{stderr}"
    );
    assert_eq!(ws.builds(), 0, "{stderr}");
}

/// A runset's name must be a single word, so it never reads as a label.
#[test]
fn run_refuses_a_runset_name_that_is_not_a_word() {
    let ws = Workspace::new(RECORDING_TARGET)
        .with_runsets(r#"ctx.traits[RunTrait].runsets["//dev"] = runset(run_target("//:t"))"#);
    let (status, stderr, ws) = ws.start(&["run", "//:t"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("the runset name \"//dev\" is not a single word"),
        "{stderr}"
    );
    assert_eq!(ws.builds(), 0, "{stderr}");
}

/// `http_ready` waits for a 200: a 503 is reported and checked again, and a
/// status line that arrives in pieces still reads. The request asks for the
/// URL's path and names its host and port.
#[test]
fn run_waits_for_an_http_member_to_answer() {
    use std::io::{Read, Write};

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = listener.local_addr().expect("its address").port();
    let server = std::thread::spawn(move || {
        let mut requests = vec![];
        for (i, stream) in listener.incoming().take(2).enumerate() {
            let mut stream = stream.expect("a connection");
            let mut request = vec![];
            let mut buf = [0u8; 512];
            while !request.ends_with(b"\r\n\r\n") {
                let n = stream.read(&mut buf).expect("the request");
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            requests.push(String::from_utf8_lossy(&request).into_owned());
            if i == 0 {
                stream
                    .write_all(b"HTTP/1.1 503 Service Unavailable\r\n\r\n")
                    .expect("503");
            } else {
                stream.write_all(b"HTTP/1.1 2").expect("the first piece");
                stream.flush().expect("flush");
                std::thread::sleep(std::time::Duration::from_millis(100));
                stream.write_all(b"00 OK\r\n\r\n").expect("the rest");
            }
        }
        requests
    });
    let ws = Workspace::new(RECORDING_TARGET).with_runsets(&format!(
        r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_command("web", ["sh", "-c", "echo $$ > \"$RUN_LOG.web\"; exec sleep 120"], ready = http_ready("http://127.0.0.1:{port}/healthz?deep=1")),
    run_target("//:t", after = ["web"]),
)"#
    ));
    let mut session = ws.start(&["run", "dev"]);
    let waiting =
        format!("progress=Waiting for web: http://127.0.0.1:{port}/healthz?deep=1 answered 503");
    session.cli.wait_until("the 503, then the 200", |stderr| {
        stderr.contains(&waiting) && stderr.contains("progress=web is ready")
    });
    session.wait_for_runs(1);
    let requests = server.join().expect("the server");
    for request in &requests {
        assert!(
            request.starts_with("GET /healthz?deep=1 HTTP/1.1\r\n"),
            "{request}"
        );
        assert!(
            request.contains(&format!("\r\nHost: 127.0.0.1:{port}\r\n")),
            "{request}"
        );
    }
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(130), "{stderr}");
    assert!(stderr.contains("Cancelled"), "{stderr}");
    let web = std::fs::read_to_string(ws.state().join("runs.log.web")).expect("web ran");
    assert!(!is_running(web.trim()), "web was stopped: {stderr}");
}

/// Under `--watch`, members start in order, a rebuild restarts only the
/// member whose runfiles changed, and Ctrl-C stops the command members too.
#[test]
fn run_watch_starts_a_runset_in_order_and_reruns_one_member() {
    let ws = Workspace::new(RECORDING_TARGET)
        .with_u(&format!("{RECORDING_U}{U_STARTED}exec sleep 120\n"))
        .with_runsets(
            r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_command("side", ["sh", "-c", "echo $$ > \"$RUN_LOG.side\"; exec sleep 120"]),
    run_target("//:u", ready = command_ready(["sh", "-c", "test -e \"$RUN_LOG.u\""])),
    run_target("//:t", after = ["//:u", "side"]),
)"#,
        );
    let mut session = ws.start(&["run", "dev", "--watch"]);
    let runs = session.wait_for_runs(2);
    assert_eq!(names(&runs), ["u", "t"], "{runs:#?}");
    session.cli.wait_until("//:t's exit", |stderr| {
        stderr.contains("progress=//:t exited with code 0")
    });

    session.ws.write("data.txt", "data 2");
    let runs = session.wait_for_runs(3);
    assert_eq!(runs[2]["name"], "t", "{runs:#?}");
    assert_eq!(runs[2]["data"], "data 2");
    assert!(
        is_running(&runs[0]["pid"]),
        "//:u still runs: {}",
        session.cli.stderr
    );

    let side = std::fs::read_to_string(session.ws.state().join("runs.log.side")).expect("side ran");
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(ws.runs().len(), 3, "{stderr}");
    assert!(!is_running(&runs[0]["pid"]), "//:u was stopped: {stderr}");
    assert!(!is_running(side.trim()), "side was stopped: {stderr}");
}

/// A command member, or a `ready` command, that cannot be found is refused
/// before building.
#[test]
fn run_refuses_a_runset_whose_command_is_missing() {
    let ws = Workspace::new(RECORDING_TARGET).with_runsets(
        r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_command("db", ["no-such-program-for-aspect-run", "serve"]),
    run_target("//:t", ready = command_ready(["tools/check.sh"])),
)"#,
    );
    let (status, stderr, ws) = ws.start(&["run", "dev"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(
            "runset dev, member db: `no-such-program-for-aspect-run` is not an executable on PATH"
        ),
        "{stderr}"
    );
    assert_eq!(ws.builds(), 0, "{stderr}");

    let ws = Workspace::new(RECORDING_TARGET).with_runsets(
        r#"ctx.traits[RunTrait].runsets["dev"] = runset(run_target("//:t", ready = command_ready(["tools/check.sh"])))"#,
    );
    let (status, stderr, _ws) = ws.start(&["run", "dev"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("runset dev, member //:t: `tools/check.sh` is not an executable file (a relative path starts at the workspace root)"),
        "{stderr}"
    );
}

/// A member with a `ready` check that exits 0 before the check passes
/// stops the runset with exit 1.
#[test]
fn run_stops_a_runset_whose_member_exits_before_it_is_ready() {
    let ws = Workspace::new(RECORDING_TARGET).with_runsets(
        r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_command("db", ["true"], ready = tcp_ready(1, host = "127.0.0.1")),
    run_target("//:t", after = ["db"]),
)"#,
    );
    let (status, stderr, ws) = ws.start(&["run", "dev"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("db exited with code 0 before it was ready"),
        "{stderr}"
    );
    assert!(ws.runs().is_empty(), "{stderr}");
}

/// Under `--watch`, a member whose check times out is still checked, and
/// what waits for it starts only once the check passes: a rebuild in the
/// meantime does not start it.
#[test]
fn run_watch_holds_a_member_until_what_it_waits_for_is_ready() {
    let ws = Workspace::new(RECORDING_TARGET).with_runsets(
        r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_command("db", ["sh", "-c", "echo $$ > \"$RUN_LOG.db\"; exec sleep 120"], ready = command_ready(["sh", "-c", "test -e \"$RUN_LOG.go\""], timeout_ms = 500)),
    run_target("//:t", after = ["db"]),
)"#,
    );
    let mut session = ws.start(&["run", "dev", "--watch"]);
    session.cli.wait_until("db's timeout", |stderr| {
        stderr.contains("progress=Waiting for db: not ready after 500ms, still checking")
    });

    session.ws.write("data.txt", "data 2");
    let state = session.ws.state();
    session.cli.wait_until("the rebuild", |stderr| {
        stderr.matches("build_end=0").count() >= 2
    });
    std::thread::sleep(std::time::Duration::from_millis(1000));
    assert!(
        runs(&state).is_empty(),
        "//:t held back: {}",
        session.cli.stderr
    );

    std::fs::write(state.join("runs.log.go"), "").expect("go");
    let ran = session.wait_for_runs(1);
    assert_eq!(ran[0]["data"], "data 2", "{ran:#?}");
    let db = std::fs::read_to_string(state.join("runs.log.db")).expect("db ran");
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(ws.runs().len(), 1, "{stderr}");
    assert!(!is_running(db.trim()), "db was stopped: {stderr}");
}

/// A command member that exists but is not executable is refused before
/// building, not left to fail its spawn.
#[test]
fn run_refuses_a_runset_whose_command_is_not_executable() {
    let ws = Workspace::new(RECORDING_TARGET).with_runsets(
        r#"ctx.traits[RunTrait].runsets["dev"] = runset(run_command("db", ["tools/notexec.sh"]))"#,
    );
    std::fs::create_dir_all(ws.root().join("tools")).expect("tools");
    ws.write("tools/notexec.sh", "#!/bin/sh\n");
    let (status, stderr, ws) = ws.start(&["run", "dev"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("`tools/notexec.sh` is not an executable file"),
        "{stderr}"
    );
    assert_eq!(ws.builds(), 0, "{stderr}");
}

/// Ctrl-C ends a runset with 130 and "Cancelled", even when a member exits
/// 1 on the signal: it exited because it was stopped.
#[test]
fn run_cancelled_runset_ends_with_130_whatever_its_members_exit_with() {
    let ws = Workspace::new(&format!(
        "{RECORDING_TARGET}trap 'exit 1' INT TERM\nwhile :; do sleep 0.1; done\n"
    ))
    .with_runsets(r#"ctx.traits[RunTrait].runsets["dev"] = runset(run_target("//:t"))"#);
    let mut session = ws.start(&["run", "dev"]);
    session.wait_for_runs(1);
    let (status, stderr, _ws) = session.interrupt();
    assert_eq!(status.code(), Some(130), "{stderr}");
    assert!(stderr.contains("Cancelled"), "{stderr}");
}

/// A check command runs beside the start loop, not in it: while a member's
/// check is still running, another member's failure stops the runset at
/// once, and the check is stopped with it.
#[test]
fn run_stops_a_runset_while_a_check_command_runs() {
    let ws = Workspace::new(RECORDING_TARGET).with_runsets(
        r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_command("db", ["sh", "-c", "exec sleep 120"], ready = command_ready(["sh", "-c", "echo $$ > \"$RUN_LOG.check\"; exec sleep 30"])),
    run_command("worker", ["sh", "-c", "sleep 1; exit 3"]),
    run_target("//:t", after = ["db"]),
)"#,
    );
    let started = std::time::Instant::now();
    let (status, stderr, ws) = ws.start(&["run", "dev"]).finish();
    assert_eq!(status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("worker exited with code 3"), "{stderr}");
    // Well before the check's 30 seconds end.
    assert!(started.elapsed().as_secs() < 20, "{stderr}");
    assert!(ws.runs().is_empty(), "{stderr}");
    let check = std::fs::read_to_string(ws.state().join("runs.log.check")).expect("the check ran");
    assert!(!is_running(check.trim()), "the check was stopped: {stderr}");
}

/// A member that exits stops its own check command then, not as the run
/// ends: the check is gone while another member, which ignores the
/// interrupt and terminate signals, is still being stopped.
#[test]
fn run_stops_the_check_of_a_member_that_exits() {
    let ws = Workspace::new(RECORDING_TARGET).with_runsets(
        r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_command("slow", ["sh", "-c", "trap '' INT TERM; echo $$ > \"$RUN_LOG.slow\"; while :; do sleep 0.1; done"]),
    run_command("db", ["sh", "-c", "sleep 1; exit 3"], ready = command_ready(["sh", "-c", "echo $$ > \"$RUN_LOG.check\"; exec sleep 60"])),
)"#,
    );
    let mut session = ws.start(&["run", "dev"]);
    let state = session.ws.state();
    let pid = |name: &str| {
        std::fs::read_to_string(state.join(format!("runs.log.{name}")))
            .ok()
            .map(|pid| pid.trim().to_owned())
            .filter(|pid| !pid.is_empty())
    };
    session.cli.wait_until("the check and slow", |_| {
        pid("check").is_some() && pid("slow").is_some()
    });
    let (check, slow) = (pid("check").unwrap(), pid("slow").unwrap());
    // Its process ends at once; the CLI reaps it later.
    let ended = |pid: &str| {
        let stat = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .expect("ps");
        let stat = String::from_utf8_lossy(&stat.stdout);
        stat.trim().is_empty() || stat.trim().starts_with('Z')
    };
    session.cli.wait_until("the check's end", |_| ended(&check));
    assert!(
        is_running(&slow),
        "the check outlived db's exit: {}",
        session.cli.stderr
    );
    let (status, stderr, _) = session.finish();
    assert_eq!(status.code(), Some(3), "{stderr}");
    assert!(!is_running(&slow), "slow was stopped: {stderr}");
}

/// A command member that passes the executable check but cannot start (a
/// bad `#!` line) ends the runset with exit 1 and says why, rather than a
/// traceback.
#[test]
fn run_stops_a_runset_whose_command_cannot_start() {
    let ws = Workspace::new(RECORDING_TARGET).with_runsets(
        r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_command("db", ["tools/bad.sh"]),
    run_target("//:t", after = ["db"]),
)"#,
    );
    std::fs::create_dir_all(ws.root().join("tools")).expect("tools");
    ws.write("tools/bad.sh", "#!/no/such/interpreter\n");
    std::fs::set_permissions(
        ws.root().join("tools/bad.sh"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .expect("chmod");
    let (status, stderr, ws) = ws.start(&["run", "dev"]).finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("db: `tools/bad.sh` could not start: "),
        "{stderr}"
    );
    assert!(!stderr.contains("Traceback"), "{stderr}");
    assert!(ws.runs().is_empty(), "{stderr}");
}

/// Under `--watch`, a failed first build starts nothing, not even the
/// targets that built; the fix starts them all.
#[test]
fn run_watch_starts_nothing_until_a_failed_first_build_is_fixed() {
    let ws = Workspace::new(RECORDING_TARGET).with_u(RECORDING_U);
    std::fs::remove_file(ws.root().join("u.sh")).expect("removing u.sh");
    let mut session = ws.start(&["run", "//:t", "//:u", "--watch"]);
    session.cli.wait_until("the failed build", |stderr| {
        stderr.contains("Build failed; watching")
    });
    std::thread::sleep(std::time::Duration::from_millis(1000));
    let state = session.ws.state();
    assert!(
        runs(&state).is_empty(),
        "nothing ran: {}",
        session.cli.stderr
    );

    session.ws.write("u.sh", RECORDING_U);
    session.wait_for_runs(2);
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(ws.runs().len(), 2, "{stderr}");
}

/// Under `--watch`, a member released while the last rebuild failed (what
/// it waits for became ready meanwhile) waits for a successful build, then
/// starts on its outputs.
#[test]
fn run_watch_holds_a_member_released_during_a_failed_rebuild() {
    let ws = Workspace::new(RECORDING_TARGET)
        .with_u(&format!("{RECORDING_U}{U_STARTED}exec sleep 120\n"))
        .with_runsets(
            r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_command("db", ["sh", "-c", "exec sleep 120"], ready = command_ready(["sh", "-c", "test -e \"$RUN_LOG.go\""])),
    run_target("//:u"),
    run_target("//:t", after = ["db"]),
)"#,
        );
    let mut session = ws.start(&["run", "dev", "--watch"]);
    session.wait_for_runs(1);
    session.cli.wait_until("the wait for db", |stderr| {
        stderr.contains("progress=Waiting for db")
    });

    let state = session.ws.state();
    let root = session.ws.root().to_path_buf();
    std::fs::rename(root.join("u.sh"), state.join("u.sh.saved")).expect("hiding u.sh");
    session.cli.wait_until("the failed rebuild", |stderr| {
        stderr.matches("build_end=").count() >= 2 && stderr.contains("progress=Build failed")
    });
    std::fs::write(state.join("runs.log.go"), "").expect("go");
    session.cli.wait_until("db's check", |stderr| {
        stderr.contains("progress=db is ready")
    });
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert!(
        !names(&runs(&state)).contains(&"t"),
        "//:t held back: {}",
        session.cli.stderr
    );

    std::fs::rename(state.join("u.sh.saved"), root.join("u.sh")).expect("restoring u.sh");
    let ran = session.wait_for_runs(2);
    assert!(names(&ran).contains(&"t"), "{ran:#?}");
    let (status, stderr, _ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
}

/// Under `--watch`, a command that cannot start is reported, the session
/// goes on, and the error says what waits for it only when something does.
#[test]
fn run_watch_reports_a_command_that_cannot_start_and_goes_on() {
    let ws = Workspace::new(RECORDING_TARGET).with_runsets(
        r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_command("lone", ["tools/bad.sh"]),
    run_command("db", ["tools/bad.sh"]),
    run_target("//:t", after = ["db"]),
)"#,
    );
    std::fs::create_dir_all(ws.root().join("tools")).expect("tools");
    ws.write("tools/bad.sh", "#!/no/such/interpreter\n");
    std::fs::set_permissions(
        ws.root().join("tools/bad.sh"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .expect("chmod");
    let mut session = ws.start(&["run", "dev", "--watch"]);
    session.cli.wait_until("both errors", |stderr| {
        stderr.contains("lone: `tools/bad.sh` could not start")
            && stderr.contains("db: `tools/bad.sh` could not start")
    });
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    let line = |name: &str| {
        stderr
            .lines()
            .find(|l| l.contains(&format!("{name}: `tools/bad.sh` could not start")))
            .unwrap_or_default()
            .to_owned()
    };
    assert!(line("lone").ends_with("`#!` line."), "{stderr}");
    assert!(
        line("db").contains("a command is not restarted under --watch"),
        "{stderr}"
    );
    assert!(ws.runs().is_empty(), "{stderr}");
}

/// Under `--watch`, a check command still running when its member exits
/// answers for that run alone: a rebuild's restart of the member is checked
/// anew, so what waits for it does not start on the run before's answer.
#[test]
fn run_watch_checks_a_restarted_member_anew() {
    // //:u's first run exits once its check is running, a check that
    // passes a second after that exit; every check after it fails.
    let wait_for_check = "i=0\nwhile [ ! -e \"$RUN_LOG.checked\" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i + 1)); done\n: > \"$RUN_LOG.exiting\"\nexit 1\n";
    let ws = Workspace::new(RECORDING_TARGET)
        .with_u(&format!("{RECORDING_U}{wait_for_check}"))
        .with_runsets(
            r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_target("//:u", ready = command_ready(["sh", "-c", "if [ -e \"$RUN_LOG.checked\" ]; then exit 1; fi; : > \"$RUN_LOG.checked\"; i=0; while [ ! -e \"$RUN_LOG.exiting\" ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i + 1)); done; sleep 1"])),
    run_target("//:t", after = ["//:u"]),
)"#,
        );
    let mut session = ws.start(&["run", "dev", "--watch"]);
    session.cli.wait_until("//:u's exit", |stderr| {
        stderr.contains("progress=//:u exited with code 1")
    });
    // Past the first check's second, so that, left running, it has passed
    // by the restart.
    std::thread::sleep(std::time::Duration::from_millis(1500));

    session
        .ws
        .write("u.sh", &format!("{RECORDING_U}exec sleep 120\n"));
    session.wait_for_runs(2);
    session.cli.wait_until("the new run's check", |stderr| {
        stderr.contains("progress=Waiting for //:u: `sh -c")
            || stderr.contains("progress=//:u is ready")
    });
    std::thread::sleep(std::time::Duration::from_millis(1000));
    let state = session.ws.state();
    let (status, stderr, _ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(!stderr.contains("//:u is ready"), "{stderr}");
    assert_eq!(names(&runs(&state)), ["u", "u"], "//:t held back: {stderr}");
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

/// Under `--watch`, a restart whose program cannot start ends the member's
/// run: the check command still running for the run before is stopped
/// before it can pass, and the member is not checked again until it starts,
/// so what waits for it does not start.
#[test]
fn run_watch_stops_checking_a_member_whose_restart_cannot_start() {
    // The first check runs until `$RUN_LOG.go` exists, then passes; every
    // check after it fails.
    let ws = Workspace::new(RECORDING_TARGET)
        .with_u(&format!("{RECORDING_U}exec sleep 120\n"))
        .with_runsets(
            r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_target("//:u", ready = command_ready(["sh", "-c", "if [ -e \"$RUN_LOG.checked\" ]; then exit 1; fi; : > \"$RUN_LOG.checked\"; i=0; while [ ! -e \"$RUN_LOG.go\" ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i + 1)); done; : > \"$RUN_LOG.passed\""])),
    run_target("//:t", after = ["//:u"]),
)"#,
        );
    let mut session = ws.start(&["run", "dev", "--watch"]);
    session.wait_for_runs(1);
    let state = session.ws.state();
    let checked = state.join("runs.log.checked");
    session
        .cli
        .wait_until("the first check", |_| checked.exists());

    session.ws.write("u.sh", CANNOT_START);
    make_executable(&session.ws, "u.sh");
    session
        .cli
        .wait_until("//:u's error", |stderr| stderr.contains("could not start"));
    std::fs::write(state.join("runs.log.go"), "").expect("go");
    std::thread::sleep(std::time::Duration::from_millis(1500));

    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(
        !state.join("runs.log.passed").exists(),
        "the check of the stopped run was stopped: {stderr}"
    );
    assert!(!stderr.contains("//:u is ready"), "{stderr}");
    assert!(
        !stderr.contains("Waiting for //:u"),
        "//:u, not running, is not checked: {stderr}"
    );
    assert_eq!(names(&ws.runs()), ["u"], "//:t held back: {stderr}");
}

/// Under `--watch`, a session that ends on an error, not Ctrl-C, stops
/// what an exited command member left in its process group, as it stops
/// what an exited target left: here `//:t`'s required protocol connection
/// times out.
#[test]
fn run_watch_stops_what_an_exited_command_left_running_when_it_ends() {
    let ws = Workspace::new(&format!("{RECORDING_TARGET}exec sleep 120\n")).with_runsets(
        r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_command("side", ["sh", "-c", "sleep 120 & echo $! > \"$RUN_LOG.side\""]),
    run_target("//:t", after = ["side"]),
)"#,
    );
    ws.write(
        "t.basil.json",
        r#"{"executable": "t.sh", "data": ["data.txt"], "tags": ["supports_incremental_build_protocol"]}"#,
    );
    let session = ws.start_with_env(
        &["run", "dev", "--watch"],
        &[("ASPECT_WATCH_CONNECTION_TIMEOUT_MS", "1000")],
    );
    let (status, stderr, ws) = session.finish();
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("//:t requires incremental-build-protocol"),
        "{stderr}"
    );
    let side = std::fs::read_to_string(ws.state().join("runs.log.side")).expect("side ran");
    let stopped = (0..50).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        !is_running(side.trim())
    });
    assert!(stopped, "what side left was stopped: {stderr}");
}

/// A runset of commands alone builds nothing: each command runs from the
/// workspace root with its `env` over the CLI's environment, in the order
/// `after` gives, and the task ends once every one has exited.
#[test]
fn run_runs_a_runset_of_commands_without_building() {
    let ws = Workspace::new(RECORDING_TARGET).with_runsets(
        r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_command("write", ["sh", "-c", "echo \"$GREETING from $PWD\" > \"$RUN_LOG.a\""], env = {"GREETING": "hello"}, once = True),
    run_command("copy", ["sh", "-c", "cat \"$RUN_LOG.a\" > \"$RUN_LOG.b\""], after = ["write"]),
)"#,
    );
    let (status, stderr, ws) = ws.start(&["run", "dev"]).finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("Ran runset dev"), "{stderr}");
    assert_eq!(ws.builds(), 0, "{stderr}");
    let copied = std::fs::read_to_string(ws.state().join("runs.log.b")).expect("copy ran");
    assert_eq!(
        copied.trim(),
        format!("hello from {}", canonical(ws.root()).display())
    );
}

/// A runset may run one target as two members, each with its own `args`:
/// one build, both run, and under `--watch` a rebuild that changes the
/// target reruns both.
#[test]
fn run_runs_one_target_as_two_runset_members() {
    let declare = r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_target("//:t", name = "first", args = ["--first"]),
    run_target("//:t", name = "second", args = ["--second"], after = ["first"]),
)"#;
    let args = |runs: &[HashMap<String, String>]| {
        let mut args: Vec<String> = runs.iter().map(|run| run["args"].clone()).collect();
        args.sort();
        args
    };

    let ws = Workspace::new(RECORDING_TARGET).with_runsets(declare);
    let (status, stderr, ws) = ws.start(&["run", "dev"]).finish();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(ws.builds(), 1, "{stderr}");
    assert_eq!(
        args(&ws.runs()),
        ["[--from-rule][--first]", "[--from-rule][--second]"],
        "{stderr}"
    );

    let ws = Workspace::new(RECORDING_TARGET).with_runsets(declare);
    let mut session = ws.start(&["run", "dev", "--watch"]);
    session.wait_for_runs(2);
    session.cli.wait_until("both exits", |stderr| {
        stderr.contains("progress=first exited with code 0")
            && stderr.contains("progress=second exited with code 0")
    });
    session.ws.write("data.txt", "data 2");
    let runs = session.wait_for_runs(4);
    assert_eq!(
        args(&runs[2..]),
        ["[--from-rule][--first]", "[--from-rule][--second]"],
        "{runs:#?}"
    );
    assert!(
        runs[2..].iter().all(|run| run["data"] == "data 2"),
        "{runs:#?}"
    );
    let (status, stderr, _) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
}

/// Under `--watch`, a runset of commands alone builds nothing, starts each
/// command once what it waits for is ready, and Ctrl-C stops them.
#[test]
fn run_watch_runs_a_runset_of_commands_without_building() {
    let ws = Workspace::new(RECORDING_TARGET).with_runsets(
        r#"ctx.traits[RunTrait].runsets["dev"] = runset(
    run_command("prep", ["sh", "-c", "sleep 0.3; echo prep > \"$RUN_LOG.prep\""], once = True),
    run_command("side", ["sh", "-c", "cat \"$RUN_LOG.prep\" > \"$RUN_LOG.side\"; echo $$ >> \"$RUN_LOG.side\"; exec sleep 120"], after = ["prep"]),
)"#,
    );
    let mut session = ws.start(&["run", "dev", "--watch"]);
    let side = session.ws.state().join("runs.log.side");
    session.cli.wait_until("side's start", |_| {
        std::fs::read_to_string(&side).is_ok_and(|s| s.lines().count() == 2)
    });
    let (status, stderr, ws) = session.interrupt();
    assert_eq!(status.code(), Some(0), "{stderr}");
    assert_eq!(ws.builds(), 0, "{stderr}");
    let side = std::fs::read_to_string(&side).expect("side ran");
    let lines: Vec<&str> = side.lines().collect();
    assert_eq!(lines[0], "prep", "side started after prep was ready");
    assert!(!is_running(lines[1]), "side was stopped: {stderr}");
}
