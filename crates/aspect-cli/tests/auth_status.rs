//! `aspect auth status` must render every row it asks for.
//!
//! The `auth` AXL reads a `DeploymentSummary` field by field, but the summary is
//! a Rust Starlark value whose attributes are declared separately from the struct
//! itself. Adding a field without its `#[starlark(attribute)]` accessor compiles,
//! passes every unit test, and then fails at runtime with "has no attribute" the
//! first time the row is printed.
//!
//! Neither suite covers that contract: the Rust tests never evaluate AXL, and
//! `auth_test.axl` substitutes a plain Starlark struct for the summary, which has
//! whatever fields the test gives it. Running the real command is the only thing
//! that reads the real value, so this does exactly that.
//!
//! Deliberately assertion-light about *what* is rendered — that is `auth_test.axl`'s
//! job, where it can be checked without a subprocess. This asserts the command
//! completes, which is the part only an end-to-end run can tell us.

mod common;

use common::base_env;

/// Run `auth status` against an empty credential store.
///
/// `$ASPECT_CREDENTIALS_FILE` forces the file backend, so the test never reaches
/// the developer's real keyring — which on macOS would block on an authorization
/// dialog, and which must not be read or written by a test either way.
///
/// `$HOME` is left alone, so any deployments in the developer's own
/// `config.json` are listed too. The assertions are about the built-in Aspect
/// Cloud entry, which is present whatever else is configured; overriding `$HOME`
/// would isolate them at the cost of re-extracting the AXL bundle on every run.
fn auth_status(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    common::aspect_command()
        .args(["auth", "status"])
        .args(args)
        .env("ASPECT_CREDENTIALS_FILE", dir.join("credentials.json"))
        // Keep the run off any ambient profile selection.
        .env_remove("ASPECT_AUTH_PROFILE")
        .env_remove("ASPECT_API_TOKEN")
        .output()
        .expect("running `aspect auth status`")
}

/// Assert the run succeeded, and return `(stdout, stderr)`.
///
/// Both matter, and they carry different things: the aligned table is written by
/// AXL `print()`, which goes through starlark's print handler to **stderr**, while
/// the JSON document is written to stdout through `ctx.std.io.stdout`. A test that
/// looks only at stdout sees nothing at all for the text output.
fn assert_ok(output: &std::process::Output, what: &str) -> (String, String) {
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "{what} exited {:?}\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}",
        output.status.code()
    );
    // A Starlark failure does not always change the exit code, so look for it.
    assert!(
        !stderr.contains("has no attribute"),
        "{what} hit a missing Starlark attribute:\n{stderr}"
    );
    (stdout, stderr)
}

/// The logged-out path renders every row, including the `Log in` block whose
/// options name the deployment's API-token variable.
#[test]
fn auth_status_renders_a_logged_out_store() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (_, rendered) = assert_ok(&auth_status(dir.path(), &[]), "auth status");

    // Aspect Cloud is always listed, logged in or not, and always carries the
    // marker saying whether `--remote` targets it. That marker is drawn by the
    // section heading rather than by `_print_deployment`, so nothing else here
    // would notice it going missing.
    assert!(
        rendered.contains("● Aspect Cloud") || rendered.contains("○ Aspect Cloud"),
        "expected a marked Aspect Cloud heading in:\n{rendered}"
    );
    // The rows that read the attributes this test exists to guard.
    assert!(
        rendered.contains("ASPECT_API_TOKEN"),
        "expected the API-token variable in:\n{rendered}"
    );
    assert!(
        rendered.contains("Log in"),
        "expected the login options in:\n{rendered}"
    );
}

/// The JSON document goes through a different builder than the text table, so it
/// reads its own set of attributes.
#[test]
fn auth_status_renders_json() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (stdout, _) = assert_ok(
        &auth_status(dir.path(), &["--output", "json"]),
        "auth status --output json",
    );

    let start = stdout.find('{').expect("a JSON document on stdout");
    let doc: serde_json::Value =
        serde_json::from_str(&stdout[start..]).expect("stdout parses as JSON");
    let cloud = doc["account"]
        .as_array()
        .and_then(|rows| rows.first())
        .expect("an Aspect Cloud row");
    assert_eq!(cloud["api_token_env"], "ASPECT_API_TOKEN");
    assert_eq!(cloud["login_command"], "aspect auth login");
}

/// An empty `~/.aspect/config.json` reads as `{}`: no deployments, no error.
/// The environment is cleared to `base_env` (no ambient `ASPECT_*` or CI
/// variables) and `$HOME` is a temp folder, so the file is the test's own.
#[test]
fn auth_status_reads_an_empty_user_config() {
    let dir = tempfile::tempdir().expect("temp dir");
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join(".aspect")).unwrap();
    std::fs::write(home.join(".aspect/config.json"), "").unwrap();
    let output = common::aspect_command()
        .args(["auth", "status"])
        .current_dir(dir.path())
        .env_clear()
        .envs(base_env())
        .env("HOME", &home)
        .env("ASPECT_CLI_CACHE", dir.path().join("cache"))
        .env(
            "ASPECT_CREDENTIALS_FILE",
            dir.path().join("credentials.json"),
        )
        .output()
        .expect("running `aspect auth status`");
    let (_, rendered) = assert_ok(&output, "auth status with an empty config.json");
    assert!(rendered.contains("Aspect Cloud"), "{rendered}");
}

/// `auth status` declares the `answer` preset: on success it prints its
/// listing and nothing around it, and with `--output json` its stdout is the document
/// alone and its stderr empty. The environment is cleared to `base_env` and
/// `$HOME` is a temp folder, so no repository or user config frames it.
#[test]
fn auth_status_prints_no_framing() {
    let dir = tempfile::tempdir().expect("temp dir");
    let run = |args: &[&str]| {
        common::aspect_command()
            .args(["auth", "status"])
            .args(args)
            .current_dir(dir.path())
            .env_clear()
            .envs(base_env())
            .env("HOME", dir.path().join("home"))
            .env("ASPECT_CLI_CACHE", dir.path().join("cache"))
            .env(
                "ASPECT_CREDENTIALS_FILE",
                dir.path().join("credentials.json"),
            )
            .output()
            .expect("running `aspect auth status`")
    };
    let (_, rendered) = assert_ok(&run(&[]), "auth status");
    assert!(rendered.starts_with("● Aspect Cloud"), "{rendered}");
    for framing in ["Running", "Passed", "TIP"] {
        assert!(!rendered.contains(framing), "{framing} in:\n{rendered}");
    }

    let (stdout, stderr) = assert_ok(&run(&["--output", "json"]), "auth status --output json");
    assert_eq!(stderr, "");
    let doc: serde_json::Value =
        serde_json::from_str(&stdout).expect("stdout is the document alone");
    assert_eq!(doc["account"][0]["login_command"], "aspect auth login");
}
