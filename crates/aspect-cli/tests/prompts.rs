//! The builtins' one prompt rule, end to end: a task asks only when stdin and
//! stderr are terminals, and asks on stderr, so stdout can go to a file while
//! a person at the terminal answers. Each case runs the CLI with stderr on a
//! pty, and stdin from `/dev/null` (nobody to answer) or stdout to a file.

#![cfg(unix)]

mod common;
mod pty;

use common::base_env;
use std::path::Path;
use std::process::{Command, ExitStatus};

/// A scratch workspace: `MODULE.aspect`, `MODULE.bazel`, the Aspect
/// `tools/bazel` wrapper, and a project template of two presets under
/// `template-repo`, so the preset is a choice to prompt for.
fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    std::fs::write(root.join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::write(root.join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::create_dir_all(root.join("tools")).expect("tools");
    std::fs::write(
        root.join("tools/bazel"),
        "#!/bin/sh\n# aspect-build/tools-bazel-wrapper\n",
    )
    .expect("tools/bazel");
    std::fs::create_dir_all(root.join("template-repo/template")).expect("template dir");
    std::fs::write(
        root.join("template-repo/template-config.json"),
        r#"{"presets": {"alpha": {}, "beta": {}}, "rules": []}"#,
    )
    .expect("template-config.json");
    dir
}

/// `aspect <args>` in `dir` with its streams on a pty but for `redirect`, a
/// shell redirection (`< /dev/null`, `> out.txt`), typing `answer.1` once the
/// pty shows `answer.0`: its exit status and what the pty showed.
fn aspect(
    dir: &Path,
    redirect: &str,
    args: &[&str],
    answer: Option<(&str, &str)>,
) -> (ExitStatus, String) {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(format!(r#"exec "$0" "$@" {redirect}"#))
        .arg(common::aspect_cli())
        .args(args)
        .current_dir(dir)
        .env_clear()
        .envs(base_env())
        .env("HOME", dir.join("home"));
    pty::run_answering(cmd, (120, 40), answer)
}

fn template(dir: &Path) -> String {
    format!("--template=file:{}", dir.join("template-repo").display())
}

#[test]
fn init_asks_for_no_name_when_stdin_is_not_a_terminal() {
    let dir = workspace();
    let (status, out) = aspect(
        dir.path(),
        "< /dev/null",
        &["init", "--preset", "alpha"],
        None,
    );
    assert_eq!(status.code(), Some(1), "{out}");
    assert!(!out.contains("Project name"), "prompted: {out}");
    assert!(out.contains("No project name given; pass a name"), "{out}");
}

#[test]
fn init_asks_for_no_preset_when_stdin_is_not_a_terminal() {
    let dir = workspace();
    let template = template(dir.path());
    let args = ["init", "proj", &template, "--skip-repin"];
    let (status, out) = aspect(dir.path(), "< /dev/null", &args, None);
    assert_eq!(status.code(), Some(1), "{out}");
    assert!(!out.contains("Enter a number"), "prompted: {out}");
    assert!(
        out.contains(
            "No --preset given and stdin or stderr is not a terminal; pass --preset=<name>."
        ),
        "{out}"
    );
}

#[test]
fn init_asks_for_the_name_on_stderr_with_stdout_in_a_file() {
    let dir = workspace();
    let template = template(dir.path());
    let args = ["init", "--preset", "alpha", &template, "--skip-repin"];
    let answer = Some((
        "Project name (or '.' for the current directory): ",
        "proj\n",
    ));
    let (status, out) = aspect(dir.path(), "> out.txt", &args, answer);
    let stdout = std::fs::read_to_string(dir.path().join("out.txt")).expect("out.txt");
    assert!(status.success(), "{out}\nstdout: {stdout}");
    assert!(
        !stdout.contains("Project name"),
        "asked on stdout: {stdout}"
    );
    assert!(stdout.contains("Scaffolded 0 files into proj"), "{stdout}");
    assert!(dir.path().join("proj").is_dir(), "{out}");
}

#[test]
fn wrapper_uninstall_needs_yes_when_it_cannot_ask() {
    let dir = workspace();
    let args = ["setup", "tools-bazel-wrapper", "--uninstall"];
    let (status, out) = aspect(dir.path(), "< /dev/null", &args, None);
    assert_eq!(status.code(), Some(1), "{out}");
    assert!(!out.contains("[y/N]"), "prompted: {out}");
    assert!(out.contains("refusing to remove "), "{out}");
    assert!(out.contains("Pass --yes to proceed"), "{out}");
    assert!(dir.path().join("tools/bazel").exists(), "deleted: {out}");

    let args = ["setup", "tools-bazel-wrapper", "--uninstall", "--yes"];
    let (status, out) = aspect(dir.path(), "< /dev/null", &args, None);
    assert!(status.success(), "{out}");
    assert!(!dir.path().join("tools/bazel").exists(), "kept: {out}");
}

#[test]
fn wrapper_uninstall_asks_on_stderr_with_stdout_in_a_file() {
    let dir = workspace();
    let args = ["setup", "tools-bazel-wrapper", "--uninstall"];
    let answer = Some(("Remove tools/bazel? [y/N] ", "y\n"));
    let (status, out) = aspect(dir.path(), "> out.txt", &args, answer);
    assert!(status.success(), "{out}");
    assert!(
        out.contains("Remove tools/bazel? [y/N] "),
        "not asked: {out}"
    );
    assert!(!dir.path().join("tools/bazel").exists(), "kept: {out}");
}

#[test]
fn axl_add_needs_yes_for_the_latest_release_when_it_cannot_ask() {
    let dir = workspace();
    let args = ["axl", "add", "gh:example/nothing"];
    let (status, out) = aspect(dir.path(), "< /dev/null", &args, None);
    assert_eq!(status.code(), Some(1), "{out}");
    assert!(
        out.contains("refusing to add the latest release of example/nothing to "),
        "{out}"
    );
    assert!(out.contains("Pass --yes to proceed."), "{out}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("MODULE.aspect")).unwrap(),
        "",
        "{out}"
    );
}
