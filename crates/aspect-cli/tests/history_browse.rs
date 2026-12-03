//! `aspect history browse` off a terminal: refused with the error that names
//! `aspect history list --output=json`, no verdict line after it, no run of
//! its own kept in the history, and no `--mouse` flag. On a terminal, a
//! signal ends it with the shell's code for that signal. `aspect history list`
//! and `show` print only what they show, and say when a newer aspect wrote a
//! run they cannot read, or its record does not read; `list` reads the
//! workspace it runs in, or the directory's folder outside one, `--workspace`
//! takes a directory in a workspace however it is spelled, `--workspace=all`
//! reads every one, an empty list says why, and `show` finds a run in any,
//! or names the runs a start of IDs is ambiguous between, and lists a long
//! task's dropped builds as one line, the rest by their numbers, lined up.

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
/// of its own, `seed` given the history's folder for the scratch folder's
/// runs to put entries in.
fn scratch(workspace: bool, seed: impl FnOnce(&std::path::Path)) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    if workspace {
        std::fs::write(dir.path().join("MODULE.aspect"), "").expect("MODULE.aspect");
    }
    let folder = folder_of(dir.path(), dir.path());
    std::fs::create_dir_all(&folder).expect("history");
    seed(&folder);
    dir
}

/// The folder of `workspace`'s runs in the history of the scratch folder
/// `dir`.
fn folder_of(dir: &std::path::Path, workspace: &std::path::Path) -> std::path::PathBuf {
    let root = std::fs::canonicalize(workspace).expect("canonical");
    dir.join("history")
        .join(axl_runtime::engine::history::folder_name(&root))
}

/// `aspect history <args>` run in `dir` ([`scratch`]), with piped stdio.
fn history_in(dir: &std::path::Path, args: &[&str]) -> Output {
    history_of(dir, dir, args)
}

/// [`history_in`] run in `cwd`, reading the history of the scratch folder
/// `dir`.
fn history_of(dir: &std::path::Path, cwd: &std::path::Path, args: &[&str]) -> Output {
    Command::new(aspect_cli())
        .arg("history")
        .args(args)
        .current_dir(cwd)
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
    let kept: Vec<_> = common::history_entries(&dir.path().join("history"))
        .into_iter()
        .filter(|e| e.join("task.json").exists())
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
        folder_of(dir.path(), dir.path()).join(NEWER).display()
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
        stdout.starts_with("No runs that started Bazel in "),
        "the filter, in words: {stdout}"
    );
    assert!(
        !stderr.contains("history list task"),
        "no verdict line after list:\n{stderr}"
    );
}

/// A run of `aspect build` in the scratch workspace (the history's parent,
/// its links resolved, as the CLI records its root), in its folder.
fn seed_run(folder: &std::path::Path) {
    let history = folder.parent().unwrap();
    let workspace = std::fs::canonicalize(history.parent().unwrap()).expect("workspace");
    let entry = folder.join("20261102T000000000Z-00000000-0000-0000-0000-000000000006");
    std::fs::create_dir(&entry).expect("entry");
    let record = format!(
        r#"{{"schema": 1, "status": "ended", "cli_version": "", "task": {{"id": "00000000-0000-0000-0000-000000000006", "name": "build", "kind": "build"}}, "pid": 1, "argv": ["aspect", "build", "//..."], "argv_redacted": true, "cwd": {ws:?}, "workspace": {ws:?}, "started": "2026-11-02T00:00:00.000Z", "ended": "2026-11-02T00:00:01.000Z", "duration_ms": 1000, "exit_code": 0, "bazel": [{{"command": "build", "patterns": ["//..."], "flags": [], "started": "2026-11-02T00:00:00.000Z"}}]}}"#,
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
    std::fs::create_dir_all(dir.path().join("a/b")).expect("subdirectory");
    let sub = history_in(
        dir.path(),
        &["list", &format!("--workspace={}/a/b", dir.path().display())],
    );
    let stdout = String::from_utf8_lossy(&sub.stdout);
    assert!(stdout.contains("00000000"), "a subdirectory: {stdout}");
    let nowhere = history_in(dir.path(), &["list", "--workspace=/nowhere"]);
    let stdout = String::from_utf8_lossy(&nowhere.stdout);
    assert_eq!(stdout, "No runs in /nowhere.\n");
    let test = history_in(dir.path(), &["list", "--kind=test"]);
    let stdout = String::from_utf8_lossy(&test.stdout);
    let root = std::fs::canonicalize(dir.path()).expect("canonical");
    assert_eq!(stdout, format!("No runs of test in {}.\n", root.display()));
    for branch in ["feature/50%-off", "50%s", "fix%d"] {
        let output = history_in(dir.path(), &["list", &format!("--branch={branch}")]);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!(
                "No runs that started Bazel on {branch} in {}.\n",
                root.display()
            ),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let every = history_in(dir.path(), &["list", "--all-tasks", "--branch=fix%d"]);
    assert_eq!(
        String::from_utf8_lossy(&every.stdout),
        format!("No runs on fix%d in {}.\n", root.display()),
        "--all-tasks names no default listing: {}",
        String::from_utf8_lossy(&every.stderr)
    );
}

/// `list` reads one workspace at a time: the one it runs in, another by
/// `--workspace`, or every one with `--workspace=all`, each line then naming
/// its workspace; `show` finds a run in any.
#[test]
fn list_reads_one_workspace_and_show_any() {
    let dir = scratch(true, seed_run);
    let other = tempfile::tempdir().expect("temp dir");
    let other = other.path();
    let elsewhere = history_of(dir.path(), other, &["list"]);
    let stdout = String::from_utf8_lossy(&elsewhere.stdout);
    let here = std::fs::canonicalize(other).expect("canonical");
    assert_eq!(stdout, format!("No runs in {}.\n", here.display()));
    for args in [
        &["list", "--workspace=all"][..],
        &["list", &format!("--workspace={}", dir.path().display())],
        &["show", "00000000-0000-0000-0000-000000000006"],
    ] {
        let output = history_of(dir.path(), other, args);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("00000000") || stdout.contains("//..."),
            "{args:?}: {stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let every = history_of(dir.path(), other, &["list", "--workspace=all"]);
    let root = std::fs::canonicalize(dir.path()).expect("canonical");
    let name = root.file_name().unwrap().to_string_lossy().into_owned();
    let line = String::from_utf8_lossy(&every.stdout).into_owned();
    assert!(
        line.contains(&format!("  {name}  build")),
        "a workspace column, named: {line}"
    );
}

/// A run of task `kind` in `group`, ID `00000000-0000-0000-0000-<id>`,
/// started at `stamp`, that started no build, in `folder`.
fn seed_task(folder: &std::path::Path, id: &str, group: &[&str], kind: &str, stamp: &str) {
    let task_id = format!("00000000-0000-0000-0000-{id}");
    let entry = folder.join(format!("{stamp}-{task_id}"));
    std::fs::create_dir(&entry).expect("entry");
    let argv: Vec<&str> = ["aspect"]
        .into_iter()
        .chain(group.iter().copied())
        .chain([kind])
        .collect();
    let record = serde_json::json!({
        "schema": 1, "status": "ended", "cli_version": "",
        "task": {"id": task_id, "name": kind, "kind": kind, "group": group},
        "pid": 1, "argv": argv, "argv_redacted": true, "cwd": "/w",
        "started": "2026-11-03T00:00:00.000Z", "ended": "2026-11-03T00:00:01.000Z",
        "duration_ms": 1000, "exit_code": 0,
    });
    std::fs::write(entry.join("task.json"), record.to_string()).expect("task.json");
}

/// By default `list` shows the runs that started Bazel, or those of the
/// tasks the History feature's `default_tasks` names, from the command line
/// or `config.axl`; `--all-tasks` every run; `--kind` a task as typed. A
/// default task no run anywhere is a run of is said only when the list is
/// empty, in what it says, never above a list or in its JSON.
#[test]
fn list_shows_the_default_runs_unless_asked_for_all_tasks() {
    let dir = scratch(true, |folder| {
        seed_run(folder);
        seed_task(
            folder,
            "00000000000a",
            &["worktree"],
            "add",
            "20261103T000000000Z",
        );
    });
    let ids = |args: &[&str]| -> Vec<String> {
        let output = history_in(dir.path(), args);
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|l| l.starts_with("0000"))
            .map(|l| l[..8].to_owned())
            .collect()
    };
    assert_eq!(ids(&["list"]), ["00000000"], "the build only");
    assert_eq!(ids(&["list", "--all-tasks"]).len(), 2, "every run");
    let json = |args: &[&str]| -> String {
        let output = history_in(dir.path(), args);
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let grouped = json(&["list", "--kind=worktree add", "--output=json"]);
    assert!(
        grouped.contains("0000000a") && !grouped.contains("000000000006"),
        "--kind as typed: {grouped}"
    );
    let named = json(&[
        "list",
        "--history:default-tasks=worktree add",
        "--output=json",
    ]);
    assert!(
        named.contains("0000000a") && !named.contains("000000000006"),
        "{named}"
    );
    std::fs::create_dir_all(dir.path().join(".aspect")).expect(".aspect");
    std::fs::write(
        dir.path().join(".aspect/config.axl"),
        "load(\"@aspect//feature/history.axl\", \"History\")\n\ndef config(ctx: ConfigContext):\n    ctx.features[History].args.default_tasks = [\"worktree add\", \"deplyo\"]\n",
    )
    .expect("config.axl");
    let configured = history_in(dir.path(), &["list", "--output=json"]);
    let stdout = String::from_utf8_lossy(&configured.stdout);
    let stderr = String::from_utf8_lossy(&configured.stderr);
    assert!(
        stdout.contains("0000000a") && !stdout.contains("000000000006"),
        "from config.axl: {stdout}{stderr}"
    );
    assert!(
        !(stdout.to_string() + &stderr).contains("deplyo"),
        "{stdout}{stderr}"
    );
    std::fs::write(
        dir.path().join(".aspect/config.axl"),
        "load(\"@aspect//feature/history.axl\", \"History\")\n\ndef config(ctx: ConfigContext):\n    ctx.features[History].args.default_tasks = [\"deplyo\"]\n",
    )
    .expect("config.axl");
    let unseen = history_in(dir.path(), &["list"]);
    let root = std::fs::canonicalize(dir.path()).expect("canonical");
    assert_eq!(
        String::from_utf8_lossy(&unseen.stdout),
        format!(
            "No runs of deplyo in {} (no run of deplyo anywhere); --all-tasks lists 2 runs.\n",
            root.display()
        )
    );
}

/// An empty default listing says what it hid, and how many runs
/// `--all-tasks` lists.
#[test]
fn an_empty_default_listing_says_why() {
    let dir = scratch(true, |folder| {
        seed_task(
            folder,
            "00000000000b",
            &["worktree"],
            "add",
            "20261103T000000000Z",
        );
    });
    let output = history_in(dir.path(), &["list"]);
    let root = std::fs::canonicalize(dir.path()).expect("canonical");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!(
            "No runs that started Bazel in {}; --all-tasks lists 1 run.\n",
            root.display()
        )
    );
}

/// A run in an Aspect workspace's Bazel sub-workspace is filed with the
/// workspace's own: one folder, which `list` reads from either.
#[test]
fn a_bazel_sub_workspaces_runs_go_with_its_aspect_workspace() {
    let dir = scratch(true, |_| {});
    std::fs::create_dir_all(dir.path().join("e2e")).expect("e2e");
    std::fs::write(dir.path().join("e2e/MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::create_dir_all(dir.path().join(".aspect")).expect(".aspect");
    std::fs::write(
        dir.path().join(".aspect/tasks.axl"),
        "def _impl(ctx):\n    return 0\n\nnoop = task(implementation = _impl, summary = \"x\")\n",
    )
    .expect("tasks.axl");
    for cwd in [dir.path().to_path_buf(), dir.path().join("e2e")] {
        let out = Command::new(aspect_cli())
            .arg("noop")
            .current_dir(&cwd)
            .env_clear()
            .envs(base_env())
            .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
            .env("HOME", dir.path().join("home"))
            .stdin(Stdio::null())
            .output()
            .expect("aspect noop");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let entries = common::history_entries(&dir.path().join("history"));
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert!(
        entries
            .iter()
            .all(|e| e.parent() == Some(folder_of(dir.path(), dir.path()).as_path())),
        "one folder, the Aspect workspace's: {entries:?}"
    );
    let listed = history_of(
        dir.path(),
        &dir.path().join("e2e"),
        &["list", "--all-tasks"],
    );
    let stdout = String::from_utf8_lossy(&listed.stdout);
    assert_eq!(stdout.matches(" noop ").count(), 2, "{stdout}");
    // The cell before the task's: columns are padded to their widest cell,
    // so no fixed run of spaces separates them.
    let mut places: Vec<&str> = stdout
        .lines()
        .map(|l| {
            l.split_once(" noop ")
                .and_then(|(before, _)| before.split_whitespace().last())
                .unwrap_or("")
        })
        .collect();
    places.sort();
    assert_eq!(
        places,
        [".", "e2e"],
        "each run's Bazel sub-workspace: {stdout}"
    );
}

/// The start of several runs' IDs is refused, naming them.
#[test]
fn show_names_the_runs_an_ambiguous_start_matches() {
    let (output, _dir) = run_with(&["show", "00000000-0000"], |folder| {
        seed_run(folder);
        seed_task(folder, "00000000000c", &[], "deploy", "20261103T000000000Z");
    });
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("00000000-0000 is the start of 2 runs' IDs; give more of one: 00000000-0000-0000-0000-00000000000c, 00000000-0000-0000-0000-000000000006"),
        "{stderr}"
    );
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

/// Outside any workspace or git repository, `list` reads the folder of the
/// directory it runs in.
#[test]
fn list_outside_a_workspace_reads_its_directorys_runs() {
    let (output, _dir) = run_in(false, &["list", "--workspace=."], seed_run);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stdout.contains("00000000"), "{stdout}{stderr}");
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
        folder_of(dir.path(), dir.path()).join(entry).display()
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

/// A long task's dropped builds are shown as one line before the rest,
/// which go by their own numbers past 10, all their text lined up past the
/// widest label;
/// `--output=json` carries the dropped builds' summary and each build's
/// number and server pid.
#[test]
fn show_lists_a_long_tasks_dropped_builds_as_one() {
    let entry = "20261106T000000000Z-00000000-0000-0000-0000-00000000000a";
    let id = "00000000-0000-0000-0000-00000000000a";
    let seed = |h: &std::path::Path| {
        std::fs::create_dir_all(h.join(entry).join("bazel/15")).expect("entry");
        let build = |n: u32, exit: i32, summary: &str| {
            format!(
                r#"{{"number": {n}, "command": "build", "patterns": ["//..."], "flags": [], "folder": "bazel/{n}", "started": "2026-11-06T00:00:0{}.000Z", "ended": "2026-11-06T00:00:0{}.000Z", "exit_code": {exit}, "server_pid": 4242{summary}}}"#,
                n - 9,
                n - 8
            )
        };
        let failed = r#", "summary": {"invocation_id": "a", "targets_configured": 1, "targets_built": 0, "targets_failed": 1, "targets_skipped": 0, "tests_passed": 0, "tests_flaky": 0, "tests_failed": 0, "failures": [{"kind": "action", "label": "//a:b", "detail": "Genrule", "logs": ["bazel/14/actions/a.stderr"]}], "failures_not_listed": 0}"#;
        let record = format!(
            r#"{{"schema": 1, "status": "ended", "cli_version": "", "task": {{"id": "{id}", "name": "build", "kind": "build"}}, "pid": 1, "argv": ["aspect", "build", "--watch", "//..."], "argv_redacted": true, "cwd": "/w", "started": "2026-11-06T00:00:00.000Z", "ended": "2026-11-06T00:00:09.000Z", "duration_ms": 9000, "exit_code": 0, "bazel": [{}, {}], "dropped": {{"builds": 13, "first": 1, "last": 13, "started": "2026-11-06T00:00:00.000Z", "failed": 2, "targets_built": 7, "targets_failed": 0, "tests_passed": 0, "tests_failed": 0}}}}"#,
            build(14, 1, failed),
            build(15, 0, "")
        );
        std::fs::write(h.join(entry).join("task.json"), record).expect("task.json");
    };
    let (output, _dir) = run_with(&["show", id], seed);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stdout}{stderr}");
    assert!(
        stdout.contains(
            "\nBazel 1-13 dropped (13 builds, 2 failed): a task keeps its newest 10 builds\n\
             Bazel 14   build //... · exit 1\n           \
             targets 0 built, 1 failed, 0 skipped · tests 0 passed, 0 failed\n           \
             ✗ //a:b  Genrule\n               /"
        ),
        "{stdout}"
    );
    assert!(
        stdout.contains("\nBazel 15   build //... · exit 0\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\nBuilds    15 · targets 7 built, 1 failed"),
        "{stdout}"
    );

    let (output, _dir) = run_with(&["show", id, "--output=json"], seed);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let shown: serde_json::Value = serde_json::from_str(&stdout).expect("json");
    assert_eq!(shown["dropped"]["builds"], 13, "{stdout}");
    assert_eq!(shown["dropped"]["failed"], 2, "{stdout}");
    assert_eq!(shown["bazel"][0]["number"], 14, "{stdout}");
    assert_eq!(shown["bazel"][0]["server_pid"], 4242, "{stdout}");
    assert!(shown["bazel"][0].get("build_events").is_none(), "{stdout}");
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
    on_a_pty_in(scratch(true, |_| {}))
}

/// [`on_a_pty`] in the scratch folder `dir` ([`scratch`]).
#[cfg(unix)]
fn on_a_pty_in(
    dir: tempfile::TempDir,
) -> (
    std::process::Child,
    std::sync::mpsc::Receiver<Vec<u8>>,
    tempfile::TempDir,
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
    // openpty's descriptors are inherited across exec: a CLI another test
    // thread spawns before `slave` is dropped would hold the terminal open,
    // and the master would see no end of file until that CLI exits. The
    // spawn below gets its own copies, dup2'ed into place.
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        // SAFETY: F_SETFD on a descriptor this function owns.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            0,
            "FD_CLOEXEC"
        );
    }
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
    cmd.args(["history", "browse"])
        .current_dir(dir.path())
        .env_clear()
        .envs(base_env())
        .env("ASPECT_HISTORY_DIR", dir.path().join("history"))
        .env("HOME", dir.path().join("home"))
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
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = screen.read(&mut buf) {
            let _ = send.send(buf[..n].to_vec());
        }
    });
    (child, got, dir)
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

/// What the History screen on `got` shows once its header is drawn, waited
/// for at most a minute.
#[cfg(unix)]
fn first_screen(got: &std::sync::mpsc::Receiver<Vec<u8>>) -> String {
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
    String::from_utf8_lossy(&seen).into_owned()
}

/// Outside any workspace, `browse` opens on every workspace's runs.
#[cfg(unix)]
#[test]
fn browse_outside_a_workspace_lists_every_workspace() {
    let (mut child, got, _dir) = on_a_pty_in(scratch(false, seed_run));
    let mut screen = first_screen(&got);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !screen.contains("1 run kept") && std::time::Instant::now() < deadline {
        if let Ok(chunk) = got.recv_timeout(std::time::Duration::from_millis(200)) {
            screen.push_str(&String::from_utf8_lossy(&chunk));
        }
    }
    // SAFETY: a signal to the child this test started.
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    let status = exit_within(&mut child, 30);
    assert!(screen.contains("1 run kept"), "{screen}");
    assert_eq!(status.code(), Some(130));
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

reader = task(implementation = _impl, summary = "x", keep_history = False)
"#;
    let dir = scratch(true, seed_run);
    std::fs::create_dir_all(dir.path().join(".aspect")).expect(".aspect");
    std::fs::write(dir.path().join(".aspect/reader.axl"), task).expect("reader.axl");
    let entry = folder_of(dir.path(), dir.path())
        .join("20261102T000000000Z-00000000-0000-0000-0000-000000000006");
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
