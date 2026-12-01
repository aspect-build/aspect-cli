//! `aspect orion` loads the Orion languages its modules declare with
//! `use_orion_language`, reports what it would run, and exits 1 because
//! generation is not implemented yet. A broken extension, an API version the
//! CLI cannot run, and an unknown `--lang` fail with a message instead.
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
    dir.close().expect("removing temp dir");
    output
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

#[test]
fn reports_what_it_would_run_and_exits_not_implemented() {
    assert_exit_1_with(
        &run(
            &with_example(&[]),
            &["orion", "--mode=diff", "--lang=example", "a/b"],
        ),
        &[
            "mode: diff",
            "index: all",
            "recursive: false (auto)",
            "directories: a/b",
            "Languages (1 configured, 1 selected):",
            "example (api 0) from example.axl in module `orion_example`",
            "kinds: example_library, example_test",
            "callbacks: generate",
            "aspect orion does not generate BUILD files yet",
        ],
    );
}

#[test]
fn the_root_module_declares_languages_too() {
    let lang = "load(\"@orion//orion.axl\", \"orion\")\nlocal = orion.language(name = \"local\", api = 0)\n";
    let files = [
        (
            "MODULE.aspect",
            "use_orion_language(\"tools/local.axl\", \"local\")\n",
        ),
        ("tools/local.axl", lang),
    ];
    assert_exit_1_with(
        &run(&files, &["orion"]),
        &[
            "recursive: true (auto)",
            "directories: the whole repository",
            "local (api 0) from tools/local.axl in module `root`",
        ],
    );
}

#[test]
fn with_no_languages_it_says_how_to_declare_one() {
    assert_exit_1_with(
        &run(&[("MODULE.aspect", "")], &["orion"]),
        &["No Orion languages are configured", "use_orion_language"],
    );
}

#[test]
fn an_unknown_lang_is_refused_naming_the_configured_ones() {
    assert_exit_1_with(
        &run(&with_example(&[]), &["orion", "--lang=go"]),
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
        &run(&files, &["orion"]),
        &["needs Orion extension API 1", "Upgrade the Aspect CLI"],
    );
}

#[test]
fn a_mode_outside_its_values_is_a_usage_error() {
    let output = run(&with_example(&[]), &["orion", "--mode=update"]);
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{err}");
    assert!(err.contains("update"), "{err}");
}
