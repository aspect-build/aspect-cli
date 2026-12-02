//! `aspect configure` loads the Orion languages its modules declare with
//! `use_orion_language` and generates BUILD files with them: it writes them,
//! prints a diff and exits 1 when one would change, or prints them. An API
//! version the CLI cannot run, an unknown `--lang` and `--watch` fail with a
//! message instead. A task of the repository's own can run the pipeline with
//! a driver of its own through `ctx.aspect.orion.run(driver = ...)`.
//!
//! Spawns the real CLI in a scratch workspace whose `ext/example` module holds
//! the toy extension of `orion/extensions/example`.

mod common;

use common::{aspect_cli, base_env};
use std::process::{Command, Output};

const EXAMPLE: &[(&str, &str)] = &[
    (
        "ext/example/MODULE.aspect",
        include_str!("../../../orion/extensions/example/MODULE.aspect"),
    ),
    (
        "ext/example/example.axl",
        include_str!("../../../orion/extensions/example/example.axl"),
    ),
    (
        "ext/example/naming.axl",
        include_str!("../../../orion/extensions/example/naming.axl"),
    ),
];

const USE_EXAMPLE: &str =
    "axl_local_dep(name = \"orion_example\", path = \"ext/example\", auto_use_tasks = True)\n";

/// Run `aspect <args>` in a scratch workspace holding `files`, under an empty
/// `$HOME` so no user-level configuration applies.
fn run(files: &[(&str, &str)], args: &[&str]) -> Output {
    run_reading(files, args, &[]).0
}

/// [`run`], returning too the content of each of `read` after the run, or
/// `None` for a file that does not exist.
fn run_reading(
    files: &[(&str, &str)],
    args: &[&str],
    read: &[&str],
) -> (Output, Vec<Option<String>>) {
    let dir = tempfile::tempdir().expect("temp dir");
    for (path, content) in files {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).expect("parent dir");
        std::fs::write(path, content).expect("write file");
    }
    let output = Command::new(aspect_cli())
        .args(args)
        .current_dir(dir.path())
        .env_clear()
        .envs(base_env())
        .env("ASPECT_CLI_CACHE", dir.path().join("cache"))
        .env("HOME", dir.path().join("home"))
        .output()
        .unwrap_or_else(|e| panic!("running `aspect {}`: {e}", args.join(" ")));
    let contents = read
        .iter()
        .map(|p| std::fs::read_to_string(dir.path().join(p)).ok())
        .collect();
    dir.close().expect("removing temp dir");
    (output, contents)
}

fn with_example(extra: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
    let mut files = vec![("MODULE.aspect", USE_EXAMPLE)];
    files.extend_from_slice(EXAMPLE);
    files.extend_from_slice(extra);
    files
}

/// The run exited 1 and its stderr contains every one of `want`.
fn assert_exit_1_with(output: &Output, want: &[&str]) {
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{err}");
    for w in want {
        assert!(err.contains(w), "want {w:?} in:\n{err}");
    }
}

const LIBRARY_BUILD: &str =
    "load(\"@example_rules//:defs.bzl\", \"example_library\", \"example_test\")

example_library(
    name = \"strings\",
    srcs = [
        \"a.ex\",
        \"b.ex\",
    ],
    visibility = [\"//visibility:public\"],
)

example_test(
    name = \"strings_test\",
    srcs = [\"a_test.ex\"],
    deps = [\":strings\"],
)
";

const SOURCES: &[(&str, &str)] = &[
    ("MODULE.bazel", ""),
    ("lib/strings/a.ex", ""),
    ("lib/strings/b.ex", ""),
    ("lib/strings/a_test.ex", ""),
];

#[test]
fn generates_build_files_with_the_configured_languages() {
    let (output, files) = run_reading(
        &with_example(SOURCES),
        &["configure"],
        &["lib/strings/BUILD.bazel", "lib/BUILD.bazel"],
    );
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert_eq!(files[0].as_deref(), Some(LIBRARY_BUILD));
    assert_eq!(
        files[1], None,
        "a directory with no sources gets no BUILD file"
    );
}

#[test]
fn diff_mode_prints_the_change_and_exits_1() {
    let (output, files) = run_reading(
        &with_example(SOURCES),
        &["configure", "--mode=diff", "lib/strings"],
        &["lib/strings/BUILD.bazel"],
    );
    let out = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        out.contains(
            "--- /dev/null\t1970-01-01 00:00:00.000000001 +0000\n+++ lib/strings/BUILD.bazel"
        ),
        "{out}"
    );
    assert!(out.contains("+    name = \"strings_test\","), "{out}");
    assert_eq!(files[0], None, "diff mode writes nothing");
}

#[test]
fn a_tree_already_generated_has_no_diff() {
    let mut files = with_example(SOURCES);
    files.push(("lib/strings/BUILD.bazel", LIBRARY_BUILD));
    let output = run(&files, &["configure", "--mode=diff"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
}

#[test]
fn watch_is_refused_as_not_implemented() {
    assert_exit_1_with(
        &run(&with_example(SOURCES), &["configure", "--watch"]),
        &["aspect configure --watch is not implemented yet"],
    );
}

#[test]
fn the_root_module_declares_languages_too() {
    let lang = "load(\"@orion//orion.axl\", \"orion\")\ndef _generate(ctx):\n    if ctx.rel == \"pkg\":\n        ctx.targets.add(\"filegroup\", \"all\", attrs = {\"srcs\": ctx.files.regular})\nlocal = orion.language(name = \"local\", api = 0, kinds = [orion.kind(name = \"filegroup\", mergeable = [\"srcs\"])], generate = _generate)\n";
    let files = [
        (
            "MODULE.aspect",
            "use_orion_language(\"tools/local.axl\", \"local\")\n",
        ),
        ("MODULE.bazel", ""),
        ("tools/local.axl", lang),
        ("pkg/x.txt", ""),
    ];
    let (output, files) = run_reading(&files, &["configure"], &["pkg/BUILD.bazel"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        files[0].as_deref(),
        Some("filegroup(\n    name = \"all\",\n    srcs = [\"x.txt\"],\n)\n")
    );
}

#[test]
fn with_no_languages_it_only_formats_build_files() {
    let (output, files) = run_reading(
        &[
            ("MODULE.aspect", ""),
            ("MODULE.bazel", ""),
            ("BUILD.bazel", "filegroup(name='x',srcs=['b','a'])"),
        ],
        &["configure"],
        &["BUILD.bazel"],
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        files[0].as_deref(),
        Some(
            "filegroup(\n    name = \"x\",\n    srcs = [\n        \"a\",\n        \"b\",\n    ],\n)\n"
        )
    );
}

#[test]
fn an_unknown_lang_is_refused_naming_the_configured_ones() {
    assert_exit_1_with(
        &run(&with_example(&[]), &["configure", "--lang=go"]),
        &["no configured Orion language is named `go` (configured: example)"],
    );
}

#[test]
fn a_newer_extension_api_is_refused() {
    let lang =
        "load(\"@orion//orion.axl\", \"orion\")\nnext = orion.language(name = \"next\", api = 1)\n";
    let files = [
        (
            "MODULE.aspect",
            "use_orion_language(\"next.axl\", \"next\")\n",
        ),
        ("next.axl", lang),
    ];
    assert_exit_1_with(
        &run(&files, &["configure"]),
        &["needs Orion extension API 1", "Upgrade the Aspect CLI"],
    );
}

#[test]
fn a_mode_outside_its_values_is_a_usage_error() {
    let output = run(&with_example(&[]), &["configure", "--mode=update"]);
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{err}");
    assert!(err.contains("update"), "{err}");
}

const DRIVER_TASK: &str = r#"def _impl(ctx: TaskContext) -> int:
    result = ctx.aspect.orion.run(mode = "fix", index = "lazy", recursive = "auto", driver = "tools/driver.axl:run")
    ctx.std.io.stderr.write(result.stderr)
    return result.exit_code

regen = task(implementation = _impl, summary = "Orion with a report stage.")
"#;

const DRIVER: &str = r#"load("@orion//orion.axl", "orion")
load("@orion//driver.axl", "fix_update")

def run(r: orion.Run) -> None:
    fix_update(r)
    r.report("info", "the report stage ran")
"#;

#[test]
fn a_task_can_run_a_driver_of_its_own() {
    let mut files = with_example(SOURCES);
    files.push((".aspect/report.axl", DRIVER_TASK));
    files.push(("tools/driver.axl", DRIVER));
    let (output, built) = run_reading(&files, &["regen"], &["lib/strings/BUILD.bazel"]);
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(err.contains("orion: the report stage ran\n"), "{err}");
    assert_eq!(built[0].as_deref(), Some(LIBRARY_BUILD));
}
