//! `ctx.bazel.run_all` end to end against basil: the CLI's real tracker
//! settles each target from the BES stream basil writes, materializes its
//! runfiles tree from the manifest, and a task spawns what it resolved.
//!
//! Each case writes a scratch workspace with one task file,
//! `.aspect/runnables.axl`, whose task builds its labels with `run_all` under
//! a blank rc, pops them in completion order, spawns each `Runnable`'s
//! `command(args = EXTRA)` with piped stdout, and writes the process's output
//! to its own stdout, one `<label> | <line>` per line, or `<label> error:
//! <message>` for a target that did not resolve. basil answers from the
//! `BASIL_RUNNABLES` fixture (see `crates/basil/src/runnables.rs`), writing
//! real files under the case's `BASIL_OUTPUT_BASE`.
//!
//! The stand-in daemon is what `bazel info server_pid` reports, as in
//! `exec_log_event.rs`: the BES reader asks that pid whether more bytes are
//! coming, so it has to be alive for the whole run.

mod common;

use common::{aspect_cli, base_env, basil_bin};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Bound on one `aspect` run: it turns a target that never settles into a
/// failure. A healthy run takes a few seconds.
const RUN_TIMEOUT: Duration = Duration::from_secs(120);

/// The arguments the task appends to every target's `args` attribute.
const EXTRA: &[&str] = &["--extra one", "--last"];

/// The script every runnable target runs: each argument, a variable its
/// `RunEnvironmentInfo` sets, and the runfile that names (`DATA`, relative to
/// the main repository) read through `RUNFILES_DIR` and through the working
/// directory `bazel run` starts it in.
const SCRIPT: &str = r#"#!/bin/sh
for a in "$@"; do echo "arg=$a"; done
echo "env=$FROM_RULE"
echo "rundir=$(cat "$RUNFILES_DIR/_main/$DATA")"
echo "cwd=$(cat "$DATA")"
"#;

struct Case {
    dir: tempfile::TempDir,
    daemon: Child,
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

/// What one run of the task produced.
struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Run {
    /// The lines the task wrote for `label`, its prefix stripped.
    fn lines(&self, label: &str) -> Vec<&str> {
        let prefix = format!("{label} | ");
        self.stdout
            .lines()
            .filter_map(|l| l.strip_prefix(prefix.as_str()))
            .collect()
    }

    fn context(&self) -> String {
        format!(
            "exit {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
            self.code, self.stdout, self.stderr
        )
    }
}

impl Case {
    /// A workspace whose task runs `targets`, with `fixture` as basil's
    /// `BASIL_RUNNABLES`.
    fn new(targets: &[&str], fixture: &str) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        std::fs::write(root.join("MODULE.bazel"), "").expect("MODULE.bazel");
        std::fs::create_dir(root.join(".aspect")).expect(".aspect");
        std::fs::write(root.join(".aspect/runnables.axl"), task(targets)).expect("task file");
        std::fs::write(root.join("runnables.json"), fixture).expect("fixture");
        let daemon = Command::new("/bin/sleep")
            .arg("600")
            .spawn()
            .expect("spawning the daemon stand-in");
        Self { dir, daemon }
    }

    /// Run `aspect runnables` to completion, killing it at [`RUN_TIMEOUT`].
    fn run(&self) -> Run {
        let root = self.dir.path();
        let (out, err) = (root.join("stdout.txt"), root.join("stderr.txt"));
        let file = |p: &Path| std::fs::File::create(p).expect("output file");
        let mut child = Command::new(aspect_cli())
            .arg("runnables")
            .current_dir(root)
            .env_clear()
            .envs(base_env())
            .env("BAZEL_REAL", basil_bin())
            .env("BASIL_SERVER_PID", self.daemon.id().to_string())
            .env("BASIL_OUTPUT_BASE", root.join("output_base"))
            .env("BASIL_RUNNABLES", root.join("runnables.json"))
            .env("ASPECT_CREDENTIALS_FILE", root.join("credentials.json"))
            .env("ASPECT_HISTORY_DIR", root.join("history"))
            .stdin(Stdio::null())
            .stdout(file(&out))
            .stderr(file(&err))
            .spawn()
            .expect("spawning aspect");
        let deadline = Instant::now() + RUN_TIMEOUT;
        let status = loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                break Some(status);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let run = Run {
            code: status.and_then(|s| s.code()),
            stdout: std::fs::read_to_string(&out).unwrap_or_default(),
            stderr: std::fs::read_to_string(&err).unwrap_or_default(),
        };
        assert!(
            status.is_some(),
            "`aspect runnables` did not finish within {RUN_TIMEOUT:?}\n{}",
            run.context()
        );
        run
    }
}

/// The task file: build `targets` with `run_all`, spawn each one that
/// resolves with [`EXTRA`], and report what it printed.
fn task(targets: &[&str]) -> String {
    let list = |items: &[&str]| {
        items
            .iter()
            .map(|t| format!("{t:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!(
        r#""""Test fixture: run every target `run_all` resolves."""

load("@std//time.axl", "sleep_iter")

_TARGETS = [{targets}]
_EXTRA = [{extra}]

def _impl(ctx):
    out = ctx.std.io.stdout
    rc = ctx.bazel.new_rc(startup_flags = ["--nosystem_rc", "--nohome_rc"], flags = ["--keep_going"])
    runs = ctx.bazel.run_all(_TARGETS, rc = rc)
    for _ in sleep_iter(20):
        popped = runs.try_pop()
        if popped:
            label, fut = popped
            err, r = fut.catch(bazel.run.BuildError, bazel.run.NotBuilt, bazel.run.NotRunnable).block()
            if err:
                out.write("%s error: %s\n" % (label, err.message))
                continue
            result = r.command(args = _EXTRA).stdout("piped").spawn().wait_with_output()
            for line in result.stdout.splitlines():
                out.write("%s | %s\n" % (label, line))
            out.write("%s | exit=%s\n" % (label, result.status.code))
        elif runs.done:
            break
    status = runs.wait()
    out.write("build success=%s code=%s\n" % (status.success, status.code))
    return 0

runnables = task(summary = "Test fixture.", implementation = _impl)
"#,
        targets = list(targets),
        extra = list(EXTRA),
    )
}

/// A fixture entry for a target running [`SCRIPT`], whose one runfile is
/// `<package>/data.txt` holding `data`.
fn runnable(label: &str, args: &[&str], from_rule: &str, data: &str) -> String {
    let package = label
        .trim_start_matches("//")
        .split(':')
        .next()
        .unwrap_or("");
    let path = format!("{package}/data.txt");
    format!(
        r#"{label:?}: {{"executable": {script:?}, "args": {args:?}, "env": {{"FROM_RULE": {from_rule:?}, "DATA": {path:?}}}, "runfiles": {{"_main/{path}": {data:?}}}}}"#,
        script = SCRIPT,
    )
}

#[test]
fn a_resolved_target_runs_with_its_args_env_and_runfiles() {
    let case = Case::new(
        &["//tools:echo", "//tools/lint:other"],
        &format!(
            "{{{}, {}}}",
            runnable(
                "//tools:echo",
                &["--from-attr", "two words"],
                "echo-env",
                "echo data"
            ),
            runnable("//tools/lint:other", &[], "other-env", "other data"),
        ),
    );
    let run = case.run();
    assert_eq!(run.code, Some(0), "{}", run.context());
    assert_eq!(
        run.lines("//tools:echo"),
        vec![
            "arg=--from-attr",
            "arg=two words",
            "arg=--extra one",
            "arg=--last",
            "env=echo-env",
            "rundir=echo data",
            "cwd=echo data",
            "exit=0",
        ],
        "the args attribute comes first, then the extra args, in order\n{}",
        run.context()
    );
    assert_eq!(
        run.lines("//tools/lint:other"),
        vec![
            "arg=--extra one",
            "arg=--last",
            "env=other-env",
            "rundir=other data",
            "cwd=other data",
            "exit=0",
        ],
        "{}",
        run.context()
    );
    assert!(
        run.stdout.contains("build success=True code=0"),
        "{}",
        run.context()
    );
}

/// A label the build ends without reporting settles as `NotBuilt` once the
/// stream closes, rather than leaving its future pending.
#[test]
fn a_target_the_build_never_reports_is_not_built() {
    let case = Case::new(
        &["//tools:echo", "//tools:missing"],
        &format!(
            "{{{}}}",
            runnable("//tools:echo", &[], "echo-env", "echo data")
        ),
    );
    let run = case.run();
    assert_eq!(run.code, Some(0), "{}", run.context());
    assert!(
        run.lines("//tools:echo").contains(&"exit=0"),
        "a target the build reported still runs\n{}",
        run.context()
    );
    assert!(
        run.stdout
            .contains("//tools:missing error: //tools:missing was not built"),
        "{}",
        run.context()
    );
    assert!(
        run.stdout.contains("build success=True code=0"),
        "{}",
        run.context()
    );
}

/// A target whose own completion failed is a `BuildError` carrying Bazel's
/// exit code. Once the build has failed, a label it never reported is too:
/// the failure is the likeliest reason it was not built.
#[test]
fn a_failed_build_settles_its_targets_as_build_errors() {
    let case = Case::new(
        &["//tools:echo", "//tools:broken", "//tools:missing"],
        &format!(
            r#"{{{}, "//tools:broken": {{"fail": true}}}}"#,
            runnable("//tools:echo", &[], "echo-env", "echo data"),
        ),
    );
    let run = case.run();
    assert_eq!(run.code, Some(0), "{}", run.context());
    assert!(
        run.lines("//tools:echo").contains(&"exit=0"),
        "under --keep_going a target that built still runs\n{}",
        run.context()
    );
    for label in ["//tools:broken", "//tools:missing"] {
        assert!(
            run.stdout.contains(&format!(
                "{label} error: the build of {label} failed with exit code 1"
            )),
            "{}",
            run.context()
        );
    }
    assert!(
        run.stdout.contains("build success=False code=1"),
        "{}",
        run.context()
    );
}
