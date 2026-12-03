//! `BazelTrait.exec_log_event` fires, for real, from every built-in task that
//! drives Bazel.
//!
//! The hook's lifecycle is three calls a task has to make in the right places —
//! `open` before the spawn, `pump` in the drain loop, `close` before `wait()`
//! (see `builtins/aspect/bazel/exec_log.axl`) — hand-written at ten call sites
//! across eight files, two of them (`run.axl`, `delivery.axl`) wiring more than
//! one. Each one fails *quietly*: a missing `open` leaves the log off, a missing
//! `pump` means hooks only fire at the end of the build, and a missing `close` or
//! one moved after `wait()` loses entries. Nothing about the AXL unit tests,
//! which exercise the dispatcher against synthetic handles, would notice any of
//! that.
//!
//! So each case here runs the real CLI against a scratch workspace whose
//! `.aspect/config.axl` registers an `exec_log_event` hook, with basil standing
//! in for Bazel, and asserts on what the hook actually received:
//!
//!   * **every entry, in order** — basil's log is 3000 entries, past the decoded
//!     channel's 1000-entry capacity, so a handle that was never opened (0) or
//!     a drain that stopped early (< 3000) is distinguishable from a complete
//!     one.
//!   * **during the build, not after it** — `BASIL_EXECLOG_PUMP_HANDSHAKE` makes
//!     basil hold back the final build event until the hook has seen its first
//!     entry, so `pumped` in the status file means the dispatch happened inside
//!     the task's drain loop. A task that only drains after the event stream
//!     closes cannot get there, and the status reads `timeout`.
//!   * **under a phase that names the invocation** — every call-site case
//!     asserts the `ctx.task.current_phase().name` the hook read, because that
//!     is the only thing telling a hook which of a task's Bazel invocations it
//!     is in, and it is live-task state no unit test can produce. `delivery`
//!     contributes a case per wired phase (`build`, `deliver`), and
//!     `a_hook_tells_one_invocation_of_a_task_from_the_next` pins two
//!     invocations apart inside one task. `cache diff` is the exception and
//!     asserts `<none>`: it opens no phase at all, so a hook has nothing there
//!     to name its one invocation with.
//!
//! The retry case covers the third seam: a hook registered by a `build_start`
//! hook must still see attempt 0's entries (the ordering bug `open`-before-
//! `build_start` would reintroduce), and every attempt must get a handle of its
//! own, since a handle binds to one build.
//!
//! Whether a task *succeeds* is beside the point and deliberately not asserted:
//! basil builds nothing, so `run`, `lint`, `format`, `gazelle`, `delivery` and
//! `cache diff` all fail once they look for an output or for a log only a real
//! Bazel writes. They fail after their Bazel invocation, which is the part under
//! test.

mod common;

use common::{base_env, basil_bin};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Entries per log basil writes for the scenarios used here, from its
/// `execlog_entries`. Each attempt numbers its own log from 1.
const BLOCK: u32 = 3000;

/// Filename, under a case's directory, of the `compact_file` sink
/// [`Fixture::trait_sink`] registers.
const TRAIT_SINK: &str = "trait-sink.binpb.zst";

/// Placeholder a case's `.bazelrc` can use for its own workspace root, which does
/// not exist until [`Case::new`] creates it.
const CASE_DIR: &str = "{case_dir}";

/// Filename, under a case's directory, of the execution log a case's `.bazelrc`
/// asks Bazel for.
const RC_LOG: &str = "rc-log.binpb.zst";

/// Filename, under a case's directory, of basil's argv record — every invocation
/// the CLI made, one line each. What the CLI asked Bazel for is only legible here.
const ARGV_LOG: &str = "argv.log";

/// The case's history root, so no case writes to the user's cache.
const HISTORY: &str = "history";

/// Bound on a single `aspect` invocation. Generous: it is here to turn a hang
/// (a `close` that waits on a producer joined by `wait()`) into a failure, not
/// to bound a healthy run, which takes under two seconds.
const RUN_TIMEOUT: Duration = Duration::from_secs(120);

/// What the fixture hook recorded, parsed from its report file.
struct Report {
    /// Entries dispatched to the hook across the whole task.
    total: u32,
    /// Entries whose `id` was not the next one expected within its attempt.
    /// Non-zero means a gap, a repeat or a reorder.
    gaps: u32,
    /// The distinct `ctx.task.current_phase().name` values the hook saw, in
    /// first-seen order — how a hook tells one Bazel invocation of a task from
    /// the next. `<none>` stands in for a phase the site never opens: under
    /// `cache diff` it is what a hook reads for the whole invocation.
    phases: Vec<String>,
    /// `ctx.task.name`, the other half of the answer: which task's invocation
    /// this was, for a hook several tasks registered.
    task: String,
    /// The trait's `build_event` hooks as the last whole log arrived: with
    /// none (and no status surface asking for events), `bazel/invocation.axl`
    /// has no event iterator, so no drain loop to pump from.
    bes_hooks: u32,
    /// basil's side of the pump handshake: `pumped`, `timeout`, or `None` for
    /// a scenario or case that runs none ([`Fixture::no_bes`]) or a build with
    /// no stream.
    handshake: Option<String>,
}

/// How a case's fixture config differs from the default one.
#[derive(Clone, Copy, Default)]
struct Fixture {
    /// Register the hook from a `build_start` hook instead of at config time,
    /// which is the shape the attempt-0 ordering bug needed: `open` has to read
    /// the trait after `build_start`, not before.
    late: bool,
    /// Clear the trait's `build_event` hooks from `build_start`, leaving
    /// `bazel/invocation.axl` with no BES event iterator to loop over; basil
    /// then runs no pump handshake, as nothing pumps (the build still streams
    /// its events, for the task history, and `close` alone would satisfy it).
    no_bes: bool,
    /// Register a `compact_file` sink on `BazelTrait.execution_log_sinks`, at
    /// [`TRAIT_SINK`] under the case's directory. Whether that file exists
    /// afterwards records which invocations Bazel was told to write it for.
    trait_sink: bool,
}

/// The `.aspect/config.axl` a case runs under: one `exec_log_event` hook that
/// checks each entry's `id` against the next one expected, notes the task phase
/// the entry arrived under, and republishes a one-line report whenever a whole
/// log has arrived.
///
/// The report is written from the hook rather than from `build_end`, because
/// `run --watch` never reaches a `build_end` and the point is to cover it too.
/// Writing it per completed log (rather than per entry) keeps 3000 dispatches
/// from becoming 3000 file writes.
///
/// The phase is read from the hook's own `TaskContext` — not the config-time
/// `ctx` closed over for `fs` — because that is the context a real hook gets and
/// the only one carrying a live task.
fn fixture(report: &Path, handshake: &Path, scenario: &str, f: Fixture) -> String {
    let mut setup = String::new();
    if f.trait_sink {
        let path = report.with_file_name(TRAIT_SINK);
        setup.push_str(&format!(
            "    t.execution_log_sinks.append(bazel.execution_log.compact_file(path = {:?}))\n",
            path.display().to_string(),
        ));
    }
    if f.no_bes {
        // Runs before `_do_spawn` reads `bool(trait.build_event)`, which is what
        // decides whether there is an event iterator at all. Something always
        // registers one in practice — the Artifact Upload feature does,
        // unconditionally — so this is how a task with no BES consumer is reached.
        setup.push_str("    t.build_start.append(lambda _ctx: t.build_event.clear())\n");
        // Keeping action and test logs (failed ones by default) reads the
        // stream too.
        setup.push_str("    t.keep_action_logs = \"none\"\n");
        setup.push_str("    t.keep_test_logs = \"none\"\n");
    }
    setup.push_str(if f.late {
        // `build_start` fires on attempt 0 only, so this appends exactly once.
        "    t.build_start.append(lambda _ctx: t.exec_log_event.append(_hook()))\n"
    } else {
        "    t.exec_log_event.append(_hook())\n"
    });
    format!(
        r#""""Test fixture: record every execution log entry the task dispatches."""

load("@aspect//traits.axl", "BazelTrait", "ExecLogHook")

_BLOCK = {block}
_REPORT = "{report}"
_HANDSHAKE = "{handshake}"

def config(ctx: ConfigContext):
    state = {{"total": 0, "gaps": 0, "phases": []}}

    def _on_entry(task_ctx, entry):
        if entry.id != (state["total"] % _BLOCK) + 1:
            state["gaps"] += 1
        state["total"] += 1
        phase = task_ctx.task.current_phase()
        name = phase.name if phase else "<none>"
        if name not in state["phases"]:
            state["phases"].append(name)
        if state["total"] == 1:
            # basil is holding back the last build event until this appears.
            ctx.std.fs.create(_HANDSHAKE).write("x")
        if state["total"] % _BLOCK == 0:
            ctx.std.fs.create(_REPORT).write("total=%d gaps=%d phases=%s task=%s bes_hooks=%d\n" % (
                state["total"],
                state["gaps"],
                ",".join(state["phases"]),
                task_ctx.task.name,
                len(t.build_event),
            ))

    def _hook():
        return ExecLogHook(on_entry = _on_entry)

    t = ctx.traits[BazelTrait]
{setup}    t.extra_flags.append("--scenario={scenario}")
"#,
        block = BLOCK,
        report = report.display(),
        handshake = handshake.display(),
        scenario = scenario,
        setup = setup,
    )
}

/// A scratch workspace plus the live process that stands in for the Bazel
/// daemon, dropped together when the case ends.
///
/// The stand-in is what keeps the execution log readable: the reader asks the
/// pid `bazel info server_pid` reported whether more bytes are coming, and
/// basil's own `info` process is already reaped by then — a dead holder reads a
/// not-yet-created log as "the writer is gone" and ends the stream empty. A
/// live process that holds nothing open is the right answer, and passing its pid
/// through the child's environment (rather than this test process's) is what
/// lets the cases run in parallel.
struct Case {
    dir: tempfile::TempDir,
    /// Whether basil runs the pump handshake (not with [`Fixture::no_bes`]).
    handshake: bool,
    /// The CLI's temp dir, outside the workspace a `run --watch` watches, so
    /// what a killed `run --watch` leaves there goes with the case.
    tmp: tempfile::TempDir,
    daemon: Child,
}

impl Drop for Case {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

impl Case {
    fn new(scenario: &str, f: Fixture, bazelrc: Option<&str>) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path();
        std::fs::write(root.join("MODULE.bazel"), "").expect("MODULE.bazel");
        std::fs::write(root.join("MODULE.aspect"), "").expect("MODULE.aspect");
        if let Some(rc) = bazelrc {
            let rc = rc.replace(CASE_DIR, &root.display().to_string());
            std::fs::write(root.join(".bazelrc"), rc).expect(".bazelrc");
        }
        std::fs::create_dir(root.join(".aspect")).expect(".aspect");
        std::fs::write(
            root.join(".aspect/config.axl"),
            fixture(&root.join("report.txt"), &root.join("pumped"), scenario, f),
        )
        .expect("config.axl");

        let daemon = Command::new("/bin/sleep")
            .arg("600")
            .spawn()
            .expect("spawning the daemon stand-in");
        let tmp = tempfile::tempdir().expect("temp dir");
        Self {
            dir,
            handshake: !f.no_bes,
            tmp,
            daemon,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let root = self.dir.path();
        let mut cmd = common::aspect_command();
        cmd.args(args)
            .current_dir(root)
            .env_clear()
            .envs(base_env())
            .env("BAZEL_REAL", basil_bin())
            .env("BASIL_SERVER_PID", self.daemon.id().to_string())
            .env("TMPDIR", self.tmp.path())
            .env("BASIL_ARGV_LOG", root.join(ARGV_LOG))
            .env("ASPECT_CREDENTIALS_FILE", root.join("credentials.json"))
            .env("ASPECT_HISTORY_DIR", root.join(HISTORY))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if self.handshake {
            cmd.env("BASIL_EXECLOG_PUMP_HANDSHAKE", root.join("pumped"));
        }
        cmd
    }

    /// Run to completion and hand back the process output, for a case whose
    /// subject is what the CLI said rather than what the hook received.
    fn raw(&self, args: &[&str]) -> std::process::Output {
        self.command(args)
            .output()
            .unwrap_or_else(|e| panic!("running `aspect {}`: {e}", args.join(" ")))
    }

    /// Run to completion and report what the hook saw.
    fn run(&self, args: &[&str]) -> Report {
        let output = self
            .command(args)
            .output()
            .unwrap_or_else(|e| panic!("running `aspect {}`: {e}", args.join(" ")));
        self.report(args, Some(&output))
    }

    /// Run until the hook has published a report, then stop the CLI.
    ///
    /// For `run --watch`, whose session ends only on Ctrl-C: there is no exit to
    /// wait for, so the report is the completion signal.
    fn run_until_reported(&self, args: &[&str]) -> Report {
        let mut child = self
            .command(args)
            .spawn()
            .unwrap_or_else(|e| panic!("spawning `aspect {}`: {e}", args.join(" ")));
        let deadline = Instant::now() + RUN_TIMEOUT;
        // The hook creates the file before writing its line, so the report is
        // whole only once that line has ended.
        let reported = || {
            std::fs::read_to_string(self.dir.path().join("report.txt"))
                .is_ok_and(|text| text.ends_with('\n'))
        };
        while Instant::now() < deadline && !reported() {
            if child.try_wait().expect("try_wait").is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
        self.report(args, None)
    }

    fn report(&self, args: &[&str], output: Option<&std::process::Output>) -> Report {
        let root = self.dir.path();
        let context = || match output {
            Some(o) => format!(
                "`aspect {}` exited with {:?}\n--- stdout ---\n{}\n--- stderr ---\n{}",
                args.join(" "),
                o.status.code(),
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr),
            ),
            None => format!("`aspect {}`", args.join(" ")),
        };
        let text = std::fs::read_to_string(root.join("report.txt")).unwrap_or_else(|_| {
            panic!(
                "the exec_log_event hook never received a whole log; it reports once per \
                 {BLOCK} entries.\n{}",
                context()
            )
        });
        let raw = |name: &str| -> &str {
            text.split_whitespace()
                .find_map(|f| f.strip_prefix(name))
                .unwrap_or_else(|| panic!("no {name} field in report {text:?}"))
        };
        let field = |name: &str| -> u32 {
            raw(name)
                .parse()
                .unwrap_or_else(|_| panic!("unparseable {name} field in report {text:?}"))
        };
        Report {
            total: field("total="),
            gaps: field("gaps="),
            phases: raw("phases=").split(',').map(str::to_string).collect(),
            task: raw("task=").to_string(),
            bes_hooks: field("bes_hooks="),
            handshake: std::fs::read_to_string(root.join("pumped.status"))
                .ok()
                .map(|s| s.trim().to_string()),
        }
    }

    /// The argv of the case's `bazel build`/`bazel test` invocation, split into
    /// tokens. Panics if the CLI never got that far.
    fn bazel_argv(&self) -> Vec<String> {
        let log = self.dir.path().join(ARGV_LOG);
        let text = std::fs::read_to_string(&log)
            .unwrap_or_else(|e| panic!("reading {}: {e}", log.display()));
        text.lines()
            .map(|line| line.split(' ').map(str::to_string).collect::<Vec<String>>())
            .find(|argv| argv.iter().any(|a| a == "build" || a == "test"))
            .unwrap_or_else(|| panic!("no bazel build/test invocation in {text:?}"))
    }

    /// Every execution-log path the Bazel command line names, in order, counting
    /// both forms the CLI renders flags in: a literal caller flag, and the
    /// `--default_override=0:<section>=…` it wraps an rc-file entry in.
    ///
    /// Collected together on purpose — the two forms are one request, so a test
    /// that could see only literals would be blind to exactly the bug.
    fn execution_log_paths(&self) -> Vec<String> {
        let argv = self.bazel_argv();
        let mut paths = Vec::new();
        for (i, token) in argv.iter().enumerate() {
            let payload = token
                .strip_prefix("--default_override=")
                .and_then(|body| body.split_once('='))
                .map(|(_section, option)| option)
                .unwrap_or(token.as_str());
            if let Some(path) = payload.strip_prefix("--execution_log_compact_file=") {
                paths.push(path.to_string());
            } else if payload == "--execution_log_compact_file" {
                paths.push(argv.get(i + 1).cloned().unwrap_or_default());
            }
        }
        paths
    }
}

/// Assert the hook saw `logs` whole logs, each entry once and in order.
fn assert_complete(case: &str, report: &Report, logs: u32) {
    assert_eq!(
        report.total,
        BLOCK * logs,
        "{case}: the hook should have received {} entries",
        BLOCK * logs,
    );
    assert_eq!(
        report.gaps, 0,
        "{case}: every entry should arrive once, in order, numbered from 1 per attempt",
    );
}

/// Every site, under both halves of the lifecycle.
///
/// The two scenarios differ only in *when* basil publishes the log, which is
/// what separates the two verbs that read it. Published before the event stream
/// ends, only `pump` can see it during the build — and basil holds the last
/// event back until it does, so `pumped` is proof rather than a race. Published
/// after the stream ends, nothing in the drain loop can reach it and only
/// `close` can, so an empty hook means the end-of-build drain is gone or runs
/// after the `wait()` that releases its handle.
///
/// `phase` is the task phase every entry of this site must arrive under. It is
/// asserted at each site rather than once, because the phase is what a hook has
/// to identify the invocation with, and a site that opened no phase before
/// spawning Bazel would hand it `<none>` — readable only here, where a live task
/// is driving the hook.
fn assert_site(name: &str, args: &[&str], bazelrc: Option<&str>, watch: bool, phase: &str) {
    let drive = |case: &Case| -> Report {
        if watch {
            case.run_until_reported(args)
        } else {
            case.run(args)
        }
    };

    let pumped = Case::new("execlog_beyond_capacity", Fixture::default(), bazelrc);
    let report = drive(&pumped);
    assert_complete(name, &report, 1);
    assert_ne!(
        report.bes_hooks, 0,
        "{name}: a build_event hook to loop for"
    );
    assert_eq!(
        report.handshake.as_deref(),
        Some("pumped"),
        "{name}: the first entry must reach the hook before the build ends, which is \
         what calling `exec_log.pump` in the task's drain loop does",
    );
    assert_eq!(
        report.phases,
        vec![phase.to_string()],
        "{name}: every entry should arrive under the `{phase}` phase, which is what \
         `ctx.task.current_phase()` has to give a hook that needs to know which \
         invocation it is in",
    );

    let drained = Case::new("execlog_after_bes", Fixture::default(), bazelrc);
    let report = drive(&drained);
    assert_complete(name, &report, 1);
    assert_eq!(
        report.phases,
        vec![phase.to_string()],
        "{name}: the entries `exec_log.close` carries after the event stream ends are \
         still inside the phase that spawned Bazel",
    );
}

/// `bazel/invocation.axl`, the call site `build` and `test` share.
#[test]
fn the_build_task_dispatches_every_entry() {
    assert_site("build", &["build", "//..."], None, false, "build");
}

#[test]
fn the_test_task_dispatches_every_entry() {
    assert_site("test", &["test", "//..."], None, false, "test");
}

/// `run.axl`'s `_run_impl`.
#[test]
fn the_run_task_dispatches_every_entry() {
    assert_site("run", &["run", "//fixture:target"], None, false, "build");
}

/// `run.axl`'s `_build_once`, the second of that file's two call sites, reached
/// only by the watch session's first build. A watch session ends on Ctrl-C, so
/// the hook's report is what this one waits for instead of an exit.
#[test]
fn the_run_watch_task_dispatches_every_entry() {
    assert_site(
        "run --watch",
        &["run", "--watch", "//fixture:target"],
        None,
        true,
        "build",
    );
}

#[test]
fn the_lint_task_dispatches_every_entry() {
    // No change set here (no git base), and hold-the-line fails without one.
    assert_site(
        "lint",
        &["lint", "--strategy=hard", "//..."],
        None,
        false,
        "lint",
    );
}

#[test]
fn the_format_task_dispatches_every_entry() {
    // No change set here (no git base), and `--scope=changed` fails without one.
    assert_site("format", &["format", "--scope=all"], None, false, "build");
}

#[test]
fn the_gazelle_task_dispatches_every_entry() {
    assert_site("gazelle", &["gazelle"], None, false, "build");
}

#[test]
fn the_warming_task_dispatches_every_entry() {
    assert_site(
        "ci warming",
        &["ci", "warming", "//..."],
        None,
        false,
        "populate",
    );
}

/// `delivery.axl`'s `_get_output_shas` — the phase-1 build, which runs only
/// when there is a remote cache to read digests from and change detection or a
/// dry run to read them for. Its phase-2 build has no hook handle, so the hook
/// still sees exactly one log; phase 3 is skipped by a bare `--dry-run` and gets
/// its own case below.
#[test]
fn the_delivery_task_dispatches_every_entry() {
    assert_site(
        "delivery",
        &[
            "delivery",
            "--mode=always",
            "--dry-run",
            "--track-state=false",
            "--commit-sha=0000000000000000000000000000000000000000",
            "//fixture:target",
        ],
        Some("build --remote_cache=grpc://127.0.0.1:1\n"),
        false,
        "build",
    );
}

/// `delivery.axl`'s phase 3, the release build the dispatch reads its artifacts
/// from — a second call site in the same file, and the one a per-file wiring
/// check cannot distinguish from phase 1.
///
/// Reaching it without a remote cache is what makes the case a single log:
/// `--mode=always --dry-run=build --track-state=false` is the one combination
/// that drops phases 1 and 2 when no cache is configured (see the combination
/// matrix in `delivery.axl`) while `=build` keeps the delivery build. So the
/// 3000 entries here are phase 3's own, and `deliver` is the phase they arrived
/// under — not `build`, which would mean phase 1 had run after all.
#[test]
fn the_delivery_release_build_dispatches_every_entry() {
    assert_site(
        "delivery --dry-run=build",
        &[
            "delivery",
            "--mode=always",
            "--dry-run=build",
            "--track-state=false",
            "--commit-sha=0000000000000000000000000000000000000000",
            "//fixture:target",
        ],
        None,
        false,
        "deliver",
    );
}

/// `cache_diff.axl`'s `--mode=precise` pre-pass — the tenth wired call site, and
/// the only one that has to get past a loading-only selection pass to be reached
/// at all (hence the scenario's `json_bep_tests`).
///
/// It is also the one site with no `pump`: it asks for no event stream
/// (`build_events = False`), so it has no drain loop to put one in and every
/// entry arrives from `close`. The absent handshake is what records that, and it
/// matches the `pumps: 0` the DEVIATIONS row in `builtins/exec_log_wiring.rs`
/// carries. `cache diff` opens no task phase either, which makes it the one site
/// where `ctx.task.current_phase()` cannot name the invocation, worth pinning
/// rather than leaving to be discovered.
///
/// The probe passes after the pre-pass need a `--remote_grpc_log` no fake Bazel
/// writes, so the task fails after the part under test, exactly as `delivery`
/// does.
#[test]
fn the_cache_diff_precise_pre_pass_dispatches_every_entry() {
    let case = Case::new(
        "cache_diff_precise",
        Fixture::default(),
        Some("build --remote_cache=grpc://127.0.0.1:1\ntest --remote_cache=grpc://127.0.0.1:1\n"),
    );
    let report = case.run(&["cache", "diff", "--mode=precise", "--", "//..."]);
    assert_complete("cache diff --mode=precise", &report, 1);
    assert_eq!(
        report.handshake, None,
        "the pre-pass asks for no event stream, so there is no drain loop to pump \
         from and the whole log must come from `exec_log.close`",
    );
    assert_eq!(
        report.phases,
        vec!["<none>".to_string()],
        "`cache diff` opens no phase, so this is the one wired site where a hook \
         cannot name the invocation from `ctx.task.current_phase()`",
    );
    assert!(
        report.task.starts_with("diff-"),
        "the hook should be able to name the task it fired for; got {:?}",
        report.task,
    );
}

/// A hook can tell one Bazel invocation of a task from the next.
///
/// This is the question a hook has to answer before it can attribute anything:
/// `aspect delivery` drives Bazel three times, and `build` retries drive it up
/// to three, so "which invocation am I in" is not answerable from an entry —
/// entries carry no invocation of their own. `ctx.task.current_phase().name` is
/// the answer, and a retry is the sharpest case for it: two invocations, one
/// task, one hook, no `build_start` in between.
///
/// The two names are the contract, not just two different strings: the phase the
/// task opens per attempt is `build` then `build_retry_2`
/// (`private/lib/bazel_results.axl` builds the second from the attempt index), so
/// a hook aggregating per invocation keys on exactly this. `ctx.task.name` is
/// the other half, for a hook that several tasks registered; its suffix is
/// generated per run, so only the prefix is assertable.
#[test]
fn a_hook_tells_one_invocation_of_a_task_from_the_next() {
    let case = Case::new("execlog_retryable_failure", Fixture::default(), None);
    let report = case.run(&["build", "--bazel-retry-attempts=2", "//..."]);
    assert_complete("build --bazel-retry-attempts=2", &report, 2);
    assert_eq!(
        report.phases,
        vec!["build".to_string(), "build_retry_2".to_string()],
        "each attempt opens its own phase before spawning Bazel, so the phase name is \
         what separates attempt 0's entries from attempt 1's",
    );
    assert!(
        report.task.starts_with("build-"),
        "the hook should also be able to name the task it fired for; got {:?}",
        report.task,
    );
}

/// With no BES event loop, every entry still arrives, at the end of the
/// build rather than during it.
///
/// `bazel/invocation.axl` pumps from `on_event`, so its loop runs only when
/// there is an event iterator to loop over, and an `exec_log_event` hook does
/// not create one. Today something always does (the Artifact Upload feature
/// registers a `build_event` hook unconditionally, which is why every case above
/// reports `pumped`), but that is a coincidence of the default feature set, not
/// a guarantee this hook can rely on — so the contract is completeness, not
/// timeliness, and this pins the half that has to hold either way.
///
/// The build still streams its events, the runtime's own stream for the task
/// history (the one build event file on Bazel's command line), but the trait
/// has no `build_event` hook when the log arrives (`bes_hooks`), so the task
/// has no event loop to pump from: the 3000 entries are what `close` carried
/// on its own.
#[test]
fn entries_arrive_without_a_bes_event_loop_to_pump_from() {
    let case = Case::new(
        "execlog_beyond_capacity",
        Fixture {
            no_bes: true,
            ..Fixture::default()
        },
        None,
    );
    let report = case.run(&["build", "//..."]);
    assert_complete("build with no BES event loop", &report, 1);
    assert_eq!(
        report.bes_hooks, 0,
        "no build_event hook, so no event iterator and no drain loop"
    );
    let argv = case.bazel_argv();
    let files: std::collections::BTreeSet<&String> = argv
        .windows(2)
        .filter(|w| w[0] == "--build_event_binary_file")
        .map(|w| &w[1])
        .collect();
    assert!(
        files.len() == 1 && files.iter().all(|f| f.contains("build-event-out-")),
        "one build event file, the runtime's own for the history, and none of an \
         iterator's: {argv:?}"
    );
}

/// An execution log path set in the user's own `.bazelrc` is written, whole,
/// whichever section it was written in.
///
/// Running Bazel with `--ignore_all_rc_files` means the CLI restates rc content
/// itself, wrapping each entry in `--default_override=0:<section>=…` under the
/// section it was written in. The CLI's own request follows it, outranks it,
/// and names a file in the task invocation's history, which stays there; the
/// rc file's path is written from the stream. All three sections are asserted
/// together because sameness is the claim.
#[test]
fn an_rc_set_execution_log_path_is_written() {
    for section in ["always", "common", "build"] {
        let rc = format!("{section} --execution_log_compact_file={CASE_DIR}/{RC_LOG}\n");
        let case = Case::new("execlog_beyond_capacity", Fixture::default(), Some(&rc));
        let report = case.run(&["build", "//..."]);
        let want = case.dir.path().join(RC_LOG);

        let paths = case.execution_log_paths();
        assert_eq!(
            paths.first().map(String::as_str),
            Some(want.to_str().unwrap()),
            "`{section}`: the rc file's request should reach Bazel: {paths:?}",
        );
        let own = paths.last().unwrap();
        assert_ne!(
            own,
            &want.display().to_string(),
            "`{section}`: the CLI's own request comes last"
        );
        assert_complete(&format!("`{section}`-scoped rc log"), &report, 1);
        assert!(
            std::fs::metadata(&want).is_ok_and(|m| m.len() > 0),
            "`{section}`: the log should be at the path the rc file named, {}",
            want.display(),
        );
        assert!(
            own.starts_with(case.dir.path().join(HISTORY).to_str().unwrap())
                && std::fs::metadata(own).is_ok_and(|m| m.len() > 0),
            "`{section}`: Bazel's own log should stay in the task's history: {own}",
        );
    }
}

/// The value Bazel takes for `--name` from the case's `bazel build`/`bazel test`
/// argv: the last literal `--name=VALUE`, else the last `--default_override`
/// payload, since Bazel applies rc content (which the CLI renders as overrides)
/// ahead of the whole command line. `None` when neither sets it.
fn effective_flag(argv: &[String], name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    let literal = argv
        .iter()
        .filter_map(|t| t.strip_prefix(prefix.as_str()))
        .last();
    let from_rc = argv
        .iter()
        .filter_map(|t| t.strip_prefix("--default_override="))
        .filter_map(|body| body.split_once('=').map(|(_section, option)| option))
        .filter_map(|option| option.strip_prefix(prefix.as_str()))
        .last();
    literal.or(from_rc).map(str::to_string)
}

/// The gRPC keepalive the CLI injects for a hand-set Workflows cache is a
/// default: a repository whose rc sets its own interval keeps it.
///
/// Every other injected flag is a plain command-line option and so beats the rc.
/// The keepalive used to be one too, which overrode a repository's
/// `common:ci --grpc_keepalive_time=30s` with the CLI's 330s; on a CI host whose
/// NAT drops idle flows sooner than that, builds stalled for the whole timeout.
/// The rc entry here sits under a config, the shape that was overridden, so the
/// CLI has to read the config-expanded rc to see it.
///
/// The no-rc and omit cases pin the other two halves: with nothing set, both
/// flags still arrive; and `--bazel-flags:omit` still drops a deferred flag even
/// though it no longer travels through `extra_flags`.
#[test]
fn an_rc_set_grpc_keepalive_is_the_one_used() {
    let run = |rc: Option<&str>, extra: &[&str]| -> Vec<String> {
        let case = Case::new("success", Fixture::default(), rc);
        let mut args = vec!["build"];
        args.extend_from_slice(extra);
        args.push("//...");
        let output = case
            .command(&args)
            .env("ASPECT_WORKFLOWS_REMOTE_CACHE", "grpc://127.0.0.1:1")
            .output()
            .expect("running `aspect build`");
        assert!(
            case.dir.path().join(ARGV_LOG).exists(),
            "`aspect {}` never reached Bazel\n--- stderr ---\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr),
        );
        case.bazel_argv()
    };

    let rc = "common:ci --grpc_keepalive_time=30s\ncommon --config=ci\n";
    let argv = run(Some(rc), &[]);
    assert_eq!(
        effective_flag(&argv, "--grpc_keepalive_time").as_deref(),
        Some("30s"),
        "the repository's own keepalive interval should win over the CLI's: {argv:?}",
    );
    assert_eq!(
        effective_flag(&argv, "--grpc_keepalive_timeout").as_deref(),
        Some("30s"),
        "a keepalive option the rc leaves unset is still injected: {argv:?}",
    );

    let argv = run(None, &[]);
    assert_eq!(
        effective_flag(&argv, "--grpc_keepalive_time").as_deref(),
        Some("330s"),
        "with nothing in the rc, the CLI's interval applies: {argv:?}",
    );

    let argv = run(None, &["--bazel-flags:omit=--grpc_keepalive_time"]);
    assert_eq!(
        effective_flag(&argv, "--grpc_keepalive_time"),
        None,
        "`--bazel-flags:omit` should drop a deferred flag too: {argv:?}",
    );
    assert_eq!(
        effective_flag(&argv, "--grpc_keepalive_timeout").as_deref(),
        Some("30s"),
        "omitting one keepalive flag leaves the other: {argv:?}",
    );
}

/// The one shape worth warning about: bazel succeeded and produced no log.
///
/// Every hook fires zero times, every sink writes nothing, and without the
/// warning the build is indistinguishable from one whose actions were all cached.
///
/// A dead nominated holder no longer produces this shape: the reader looks once
/// more after the stream ends, so a log bazel did write is still read. The shape
/// left is bazel never writing one, which `success` models.
#[test]
fn a_successful_build_that_produced_no_log_warns() {
    let case = Case::new("success", Fixture::default(), None);
    let out = case.raw(&["build", "//..."]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "the build itself should still succeed\n{stderr}",
    );
    assert!(
        stderr.contains("wrote no execution log"),
        "a successful build that delivered no entries must say so:\n{stderr}",
    );
}

/// And the shape that must stay quiet: a failed invocation.
///
/// Bazel writes the compact log only once a command gets past target-pattern
/// parsing and package loading, so a mistyped target or an unparseable BUILD file
/// leaves none — nonzero exit, nothing wrong with the CLI, and Bazel has already
/// printed the reason. Warning there put a line about a temp path the user cannot
/// act on *after* bazel's own error, reading as though the CLI had broken.
#[test]
fn a_failed_build_without_a_log_stays_quiet() {
    let case = Case::new("rejects_command_line", Fixture::default(), None);
    let out = case.raw(&["build", "//..."]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(
        out.status.code(),
        Some(0),
        "this scenario models bazel rejecting the command line\n{stderr}",
    );
    assert!(
        !stderr.contains("wrote no execution log"),
        "a failed invocation writes no log by design; warning about it crowds out \
         bazel's own error:\n{stderr}",
    );
}

/// The trait's execution-log file sinks are written by whichever delivery build
/// `build_end` then reads them from — and phase 3 is that build when phases 1
/// and 2 are skipped.
///
/// Sinks and hook handle travel together everywhere else (`exec_log.open`
/// returns both in one list), and delivery is the task where a build spawning
/// after the run's *final* `build_end` must not be handed the sinks. "One task,
/// several invocations" in `builtins/aspect/bazel/exec_log.axl` is the canonical
/// account of what writing them there would cost.
///
/// Which build that is depends on the run, which is why phase 3 reads
/// `phase_1_2_runs` rather than deciding once. `--mode=always --dry-run=build
/// --track-state=false` with no remote cache is the combination that drops
/// phases 1 and 2 (see the matrix in `delivery.axl`) while `=build` keeps the
/// delivery build, so phase 3 is the only build here and delivery fires
/// `build_end` *after* its `wait()`. The sinks are therefore phase 3's to write,
/// and withholding them is what made `--upload-exec-log` under exactly this
/// invocation upload nothing at all, silently.
#[test]
fn the_delivery_release_build_writes_the_traits_sinks_when_it_is_the_only_build() {
    let case = Case::new(
        "execlog_beyond_capacity",
        Fixture {
            trait_sink: true,
            ..Fixture::default()
        },
        None,
    );
    let report = case.run(&[
        "delivery",
        "--mode=always",
        "--dry-run=build",
        "--track-state=false",
        "--commit-sha=0000000000000000000000000000000000000000",
        "//fixture:target",
    ]);
    assert_complete("delivery phase 3", &report, 1);
    assert_eq!(
        report.phases,
        vec!["deliver".to_string()],
        "this case is meant to reach phase 3 and nothing else, which is what makes \
         phase 3 the build `build_end` reads the trait's sinks from",
    );

    let sink = case.dir.path().join(TRAIT_SINK);
    assert!(
        sink.exists(),
        "phase 3 is this run's only Bazel invocation, so nothing else can have \
         written the trait's execution-log sink at {} — and `build_end`, which is \
         where `--upload-exec-log` uploads it from, has not run yet.",
        sink.display(),
    );
}

/// The other branch of the same condition: with phases 1 and 2 running, phase 1
/// writes the trait's sinks and phase 3 must not write them again.
///
/// A remote cache is all it takes to keep `phase_1_2_runs` true under the same
/// flags, so phase 1 runs and its entries arrive under `build`. Phase 3 is not
/// reached here and cannot be: it is gated behind phase 2 succeeding, and phase 2
/// needs a real remote cache and a real `--remote_grpc_log`, neither of which a
/// fake Bazel produces. So what this pins is the reachable half — the sink on
/// disk is phase 1's, written before the `build_end` that consumes it — while
/// the case above pins the arm phase 3 takes when phase 1 never ran.
#[test]
fn the_delivery_phase_1_build_writes_the_traits_sinks() {
    let case = Case::new(
        "execlog_beyond_capacity",
        Fixture {
            trait_sink: true,
            ..Fixture::default()
        },
        Some("build --remote_cache=grpc://127.0.0.1:1\n"),
    );
    let report = case.run(&[
        "delivery",
        "--mode=always",
        "--dry-run=build",
        "--track-state=false",
        "--commit-sha=0000000000000000000000000000000000000000",
        "//fixture:target",
    ]);
    assert_complete("delivery phase 1", &report, 1);
    assert_eq!(
        report.phases,
        vec!["build".to_string()],
        "a remote cache keeps phases 1/2 in the run, so these entries are phase 1's",
    );

    let sink = case.dir.path().join(TRAIT_SINK);
    assert!(
        sink.exists(),
        "phase 1 must write the trait's execution-log sink at {}; it is the build \
         whose log `build_end` uploads when phases 1/2 run.",
        sink.display(),
    );
}

/// Retries, the seam `_test_open_is_fresh_per_call` covers only in the unit.
///
/// The hook is registered by a `build_start` hook, which fires on attempt 0
/// only, so the 3000 entries of the first log are the ones an `open` resolved
/// before `build_start` would have missed — it would see 3000 in total, from
/// attempt 1, rather than 6000. The second 3000 are numbered from 1 again,
/// which a reused handle could not deliver: it is bound to the first build.
#[test]
fn every_retry_attempt_dispatches_its_own_log_to_a_build_start_hook() {
    let case = Case::new(
        "execlog_retryable_failure",
        Fixture {
            late: true,
            ..Fixture::default()
        },
        None,
    );
    let report = case.run(&["build", "--bazel-retry-attempts=2", "//..."]);
    assert_complete("build --bazel-retry-attempts=2", &report, 2);
    assert_eq!(
        report.handshake.as_deref(),
        Some("pumped"),
        "the hook a build_start hook registered must receive attempt 0's entries \
         during attempt 0, not only once the build is over",
    );
}

/// A task ID names one run: a second run passing an ID already in this
/// machine's history is refused before it starts, naming the earlier run.
#[test]
fn a_task_id_already_in_the_history_is_refused() {
    let case = Case::new("execlog_beyond_capacity", Fixture::default(), None);
    let id = "8f9c7d0e-1111-4222-8333-444455556666";
    let flag = format!("--task:id={id}");
    let first = case.raw(&["build", &flag, "//..."]);
    assert!(
        first.status.success(),
        "the first run: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let second = case.raw(&["build", &flag, "//..."]);
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(!second.status.success(), "a reused task ID must be refused");
    assert!(
        stderr.contains("already used by an earlier run") && stderr.contains(id),
        "{stderr}"
    );
}

/// A task that keeps no history is not checked against it: an ID an earlier
/// kept run used is no clash, since the task makes no entry under it.
#[test]
fn a_task_without_history_may_reuse_a_kept_runs_task_id() {
    let case = Case::new("execlog_beyond_capacity", Fixture::default(), None);
    std::fs::write(
        case.dir.path().join(".aspect/own.axl"),
        "def _impl(ctx):\n    return 0\n\nown = task(implementation = _impl, summary = \"x\", keep_history = False)\n",
    )
    .expect("own.axl");
    let flag = "--task:id=9a9c7d0e-1111-4222-8333-444455556666";
    let first = case.raw(&["build", flag, "//..."]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let second = case.raw(&["own", flag]);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
}

/// The builtin `build` and a repo's own task that builds each keep their
/// record in the task history by default; one that sets `keep_history =
/// False` keeps nothing there, and its failure summary names no `aspect
/// history info`.
#[test]
fn every_task_keeps_a_history_unless_it_declines() {
    let case = Case::new("execlog_beyond_capacity", Fixture::default(), None);
    let history = case.dir.path().join(HISTORY);
    let entries = || -> Vec<PathBuf> { common::history_entries(&history) };
    let task = |name: &str, kwarg: &str| {
        format!(
            "def _impl(ctx):\n    return 0 if ctx.bazel.build(\"//...\").wait().success else 1\n\n{name} = task(implementation = _impl, summary = \"x\"{kwarg})\n"
        )
    };
    std::fs::write(
        case.dir.path().join(".aspect/own.axl"),
        task("own", ", keep_history = False") + &task("kept", ""),
    )
    .expect("own.axl");

    let own = case.raw(&["own"]);
    let stderr = String::from_utf8_lossy(&own.stderr);
    assert!(own.status.success(), "{stderr}");
    assert_eq!(entries(), Vec::<PathBuf>::new(), "a task that declines");
    assert!(!stderr.contains("aspect history info"), "{stderr}");

    for (args, kind) in [(&["build", "//..."][..], "build"), (&["kept"][..], "kept")] {
        let before = entries().len();
        let out = case.raw(args);
        assert!(
            out.status.success(),
            "{kind}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let now = entries();
        assert_eq!(now.len(), before + 1, "{kind}: one more entry");
        let recorded = now.iter().any(|dir| {
            std::fs::read_to_string(dir.join("task.json"))
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .is_some_and(|r| r["task"]["kind"] == kind)
        });
        assert!(recorded, "{kind}: a task.json naming it in {now:?}");
    }
}

/// The caller's own binary execution log, beside a hook: Bazel takes one log
/// format, so the CLI adds no compact one for the hook (which then gets no
/// entries) rather than have Bazel refuse the build.
#[test]
fn a_callers_binary_log_beside_a_hook_adds_no_compact_one() {
    let case = Case::new("execlog_beyond_capacity", Fixture::default(), None);
    let binary = case.dir.path().join("own.binlog");
    let flag = format!("--execution_log_binary_file={}", binary.display());
    let output = case
        .command(&["build", "//...", &flag])
        .output()
        .expect("running the CLI");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        case.bazel_argv().iter().any(|a| a == &flag),
        "the caller's flag reaches Bazel"
    );
    assert_eq!(
        case.execution_log_paths(),
        Vec::<String>::new(),
        "no compact log beside it"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("gets no entries"),
        "a hook's handle ends quietly: {stderr}"
    );
}

/// A task's own iterator beside the caller's binary log ends with no
/// entries, and the CLI says why, once.
#[test]
fn a_tasks_own_iterator_beside_a_callers_binary_log_is_told() {
    let case = Case::new("execlog_beyond_capacity", Fixture::default(), None);
    let binary = case.dir.path().join("own.binlog");
    std::fs::write(
        case.dir.path().join(".aspect/own.axl"),
        format!(
            "def _impl(ctx):\n    it = bazel.execution_log.iterator()\n    b = ctx.bazel.build(\"//...\", flags = [\"--execution_log_binary_file={}\"], execution_log = [it])\n    n = 0\n    for _ in it:\n        n += 1\n    b.wait()\n    print(\"ENTRIES %d\" % n)\n    return 0\n\nown = task(implementation = _impl, summary = \"x\")\n",
            binary.display()
        ),
    )
    .expect("own.axl");
    let output = case.command(&["own"]).output().expect("running the CLI");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("ENTRIES 0"), "{stderr}");
    assert_eq!(stderr.matches("gets no entries").count(), 1, "{stderr}");
}
