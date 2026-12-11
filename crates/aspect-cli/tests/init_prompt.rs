//! `aspect init`'s prompts on a terminal whose stdin is not one: the CLI's
//! stdout and stderr are a pty and its stdin is `/dev/null`, as for
//! `aspect init < /dev/null` typed in a terminal. With nothing to read an answer
//! from, it asks nothing and says which argument to pass.

#![cfg(unix)]

mod common;
mod pty;

use common::base_env;
use std::process::{Command, ExitStatus};

/// `aspect init <args>` in a scratch workspace, its stdout and stderr a pty
/// and its stdin `/dev/null`: its exit status and what it wrote.
fn init_with_stdin_null(args: &[&str]) -> (ExitStatus, String) {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("MODULE.aspect"), "").expect("MODULE.aspect");
    // A template of two presets, so the preset is a choice to prompt for.
    let template = dir.path().join("template-repo");
    std::fs::create_dir_all(template.join("template")).expect("template dir");
    std::fs::write(
        template.join("template-config.json"),
        r#"{"presets": {"alpha": {}, "beta": {}}, "rules": []}"#,
    )
    .expect("template-config.json");
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(r#"exec "$0" "$@" < /dev/null"#)
        .arg(common::aspect_cli())
        .arg("init")
        .args(args.iter().map(|arg| {
            arg.replace(
                "{template}",
                &format!("file:{}", template.to_string_lossy()),
            )
        }))
        .current_dir(dir.path())
        .env_clear()
        .envs(base_env())
        .env("HOME", dir.path().join("home"));
    pty::run(cmd, (120, 40))
}

#[test]
fn no_project_name_prompt_when_stdin_is_not_a_terminal() {
    let (status, out) = init_with_stdin_null(&["--preset", "alpha"]);
    assert_eq!(status.code(), Some(1), "{out}");
    assert!(!out.contains("Project name"), "prompted: {out}");
    assert!(out.contains("No project name given; pass a name"), "{out}");
}

#[test]
fn no_preset_prompt_when_stdin_is_not_a_terminal() {
    let (status, out) = init_with_stdin_null(&["proj", "--template={template}", "--skip-repin"]);
    assert_eq!(status.code(), Some(1), "{out}");
    assert!(!out.contains("Enter a number"), "prompted: {out}");
    assert!(
        out.contains(
            "No --preset given and stdin or stdout is not a terminal; pass --preset=<name>."
        ),
        "{out}"
    );
}
