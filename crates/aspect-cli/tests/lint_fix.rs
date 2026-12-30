//! `aspect lint --fix` applies a rules_lint fix patch to the file it names in
//! the workspace, wherever in the workspace the CLI is run from.
//!
//! rules_lint names a patch's files relative to the workspace root. Each case
//! runs the real CLI against basil, whose `lint_fix_patch` scenario reports
//! one patch to `pkg/hello.sh` by a `file://` URI, and whose
//! `lint_fix_patch_remote` and `lint_fix_patch_exec_root` report it by a
//! `bytestream://` URI with its path in the output tree, as Bazel reports a
//! downloaded remote output: the first under the workspace's `bazel-out`, the
//! second under the exec root Bazel names, with no `bazel-out` in the
//! workspace (`--symlink_prefix=/`). A run from `pkg/` must fix
//! `pkg/hello.sh`, never `pkg/pkg/hello.sh`, which the workspace also holds so
//! that a patch read from the wrong directory has a file to change.

#![cfg(unix)]

mod common;

use std::path::Path;
use std::process::{Command, Output, Stdio};

use common::{aspect_cli, base_env, basil_bin};

const BEFORE: &str = "echo $1\n";
const AFTER: &str = "echo \"$1\"\n";

/// A workspace whose builds run basil's `scenario`, holding `pkg/hello.sh`
/// and the decoy `pkg/pkg/hello.sh`, both as the patch expects them.
fn workspace(scenario: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    std::fs::write(root.join("MODULE.bazel"), "").expect("MODULE.bazel");
    std::fs::write(root.join("MODULE.aspect"), "").expect("MODULE.aspect");
    std::fs::create_dir_all(root.join(".aspect")).expect(".aspect");
    std::fs::create_dir_all(root.join("pkg/pkg")).expect("pkg/pkg");
    std::fs::create_dir_all(root.join("scratch")).expect("scratch");
    std::fs::write(root.join("pkg/hello.sh"), BEFORE).expect("pkg/hello.sh");
    std::fs::write(root.join("pkg/pkg/hello.sh"), BEFORE).expect("pkg/pkg/hello.sh");
    std::fs::write(
        root.join(".aspect/config.axl"),
        format!(
            r#"load("@aspect//traits.axl", "BazelTrait")

def config(ctx: ConfigContext):
    ctx.traits[BazelTrait].extra_flags.extend(["--scenario={scenario}", "--basil-scratch={}"])
"#,
            root.join("scratch").display()
        ),
    )
    .expect("config.axl");
    dir
}

/// Runs `aspect lint --fix --strategy=hard //...` from `cwd` against basil.
fn lint_fix(root: &Path, cwd: &Path) -> Output {
    Command::new(aspect_cli())
        .args(["lint", "--fix", "--strategy=hard", "//..."])
        .current_dir(cwd)
        .env_clear()
        .envs(base_env())
        .env("BAZEL_REAL", basil_bin())
        .env("ASPECT_CREDENTIALS_FILE", root.join("credentials.json"))
        .env("HOME", root.join("home"))
        .env("GIT_CEILING_DIRECTORIES", root)
        .env("DO_NOT_TRACK", "1")
        .stdin(Stdio::null())
        .output()
        .expect("running aspect")
}

/// Runs `scenario` from `sub` under the workspace and asserts the patch fixed
/// `pkg/hello.sh` alone.
fn fixes_the_named_file(scenario: &str, sub: &str) {
    let dir = workspace(scenario);
    let root = dir.path();
    let out = lint_fix(root, &root.join(sub));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let read = |rel: &str| std::fs::read_to_string(root.join(rel)).expect(rel);
    assert_eq!(read("pkg/hello.sh"), AFTER, "{stderr}");
    assert_eq!(read("pkg/pkg/hello.sh"), BEFORE, "{stderr}");
}

#[test]
fn a_patch_applies_from_the_workspace_root() {
    fixes_the_named_file("lint_fix_patch", "");
}

#[test]
fn a_patch_applies_from_a_subdirectory() {
    fixes_the_named_file("lint_fix_patch", "pkg");
}

#[test]
fn a_downloaded_remote_patch_applies_from_a_subdirectory() {
    fixes_the_named_file("lint_fix_patch_remote", "pkg");
}

#[test]
fn a_downloaded_patch_applies_without_a_bazel_out_symlink() {
    fixes_the_named_file("lint_fix_patch_exec_root", "pkg");
}
