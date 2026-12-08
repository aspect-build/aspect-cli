//! `aspect tips silence|unsilence|list` against a real CLI: where a silence
//! comes from (the user's `~/.aspect/config.json`, the repository's
//! `.aspect/config.json`, a `config.axl`, `--tips:silence`), and that
//! concurrent `silence` processes lose no id.
//!
//! Each test builds its own repository and `$HOME` in a temp folder, so the
//! developer's real home is never read or written.

mod common;

use common::{aspect_cli, base_env};
use std::path::Path;
use std::process::{Command, Output};

const CONFIG_AXL: &str = r#"
load("@aspect//feature/tips.axl", "Tips")

def config(ctx):
    ctx.features[Tips].args.silence = ["from-config"]
"#;

/// A repository in `dir` with `config.axl` (none when empty) and, when given, a
/// `.aspect/config.json`; `$HOME` is `dir/home`.
fn repo(dir: &Path, config_axl: &str, repo_json: Option<&str>) {
    std::fs::write(dir.join("MODULE.aspect"), "").unwrap();
    let aspect = dir.join(".aspect");
    std::fs::create_dir_all(&aspect).unwrap();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    if !config_axl.is_empty() {
        std::fs::write(aspect.join("config.axl"), config_axl).unwrap();
    }
    if let Some(json) = repo_json {
        std::fs::write(aspect.join("config.json"), json).unwrap();
    }
}

fn run(dir: &Path, cache: &str, args: &[&str]) -> Output {
    Command::new(aspect_cli())
        .args(args)
        .current_dir(dir)
        .env_clear()
        .envs(base_env())
        .env("ASPECT_CLI_CACHE", dir.join(cache))
        .env("HOME", dir.join("home"))
        .output()
        .unwrap_or_else(|e| panic!("running `aspect {}`: {e}", args.join(" ")))
}

fn ok(output: &Output, what: &str) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(0), "{what}:\n{stderr}");
    stderr
}

/// The `aspect tips list --output=json` document.
fn list_doc(dir: &Path, extra: &[&str]) -> serde_json::Value {
    let mut args = vec!["tips", "list", "--output=json"];
    args.extend_from_slice(extra);
    let output = run(dir, "cache", &args);
    ok(&output, "tips list");
    serde_json::from_slice(&output.stdout).unwrap()
}

/// `aspect tips list --output=json` as `{id: [sources]}`.
fn listed(dir: &Path, extra: &[&str]) -> serde_json::Value {
    let doc = list_doc(dir, extra);
    let mut out = serde_json::Map::new();
    for entry in doc["silenced"].as_array().unwrap() {
        out.insert(
            entry["id"].as_str().unwrap().to_owned(),
            entry["sources"].clone(),
        );
    }
    out.into()
}

#[test]
fn list_names_every_source_and_the_commands_write_only_the_users_file() {
    let dir = tempfile::tempdir().unwrap();
    let repo_json = r#"{"tips": {"silence": ["from-repo", "shared"]}}"#;
    repo(dir.path(), CONFIG_AXL, Some(repo_json));

    let output = run(dir.path(), "cache", &["tips", "silence", "mine", "shared"]);
    let err = ok(&output, "tips silence");
    assert!(err.contains("aspect tips unsilence mine"), "{err}");
    let user = dir.path().join("home/.aspect/config.json");
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&user).unwrap()).unwrap();
    assert_eq!(
        written,
        serde_json::json!({"tips": {"silence": ["mine", "shared"]}})
    );

    assert_eq!(
        listed(dir.path(), &[]),
        serde_json::json!({
            "from-config": ["config_axl"],
            "mine": ["user_json"],
            "shared": ["user_json", "repo_json"],
            "from-repo": ["repo_json"],
        })
    );
    // The command line's ids join config.axl's rather than replacing them.
    let with_flag = listed(
        dir.path(),
        &["--tips:silence=typed", "--tips:silence=from-config"],
    );
    assert_eq!(
        with_flag,
        serde_json::json!({
            "typed": ["flag"],
            "from-config": ["flag", "config_axl"],
            "mine": ["user_json"],
            "shared": ["user_json", "repo_json"],
            "from-repo": ["repo_json"],
        })
    );

    // The document's own keys, beside `silenced`.
    let doc = list_doc(dir.path(), &[]);
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["enabled"], true);
    assert_eq!(doc["user_config_path"], user.to_str().unwrap());

    // One bad id writes none of them, and the run ends on its verdict.
    let output = run(dir.path(), "cache", &["tips", "silence", "a", "b c", "d"]);
    assert_eq!(output.status.code(), Some(1));
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("\"b c\" is not a tip id"), "{err}");
    assert!(
        err.trim_end()
            .lines()
            .last()
            .unwrap_or("")
            .contains("Failed tips silence task"),
        "ends on the verdict:\n{err}"
    );
    let after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&user).unwrap()).unwrap();
    assert_eq!(after, written, "nothing written");

    let output = run(dir.path(), "cache", &["tips", "unsilence", "shared"]);
    let err = ok(&output, "tips unsilence");
    assert!(err.contains("still silenced by the repository's"), "{err}");
    let output = run(dir.path(), "cache", &["tips", "unsilence", "from-repo"]);
    let err = ok(&output, "tips unsilence, never the user's");
    assert!(
        err.contains("Tip 'from-repo' is not silenced in ~/.aspect/config.json.\n  It is silenced by the repository's"),
        "{err}"
    );
    assert_eq!(
        listed(dir.path(), &[])["shared"],
        serde_json::json!(["repo_json"])
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".aspect/config.json")).unwrap(),
        repo_json,
        "the repository's file is never written"
    );
}

/// What the commands print: each id typed once, the undo command ready to
/// paste, the user's file under `~`, and what is already so said as such.
#[test]
fn the_commands_say_what_they_did() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    let output = run(dir.path(), "cache", &["tips", "silence", "x", "x", "a$b"]);
    let err = ok(&output, "tips silence");
    assert_eq!(
        err.matches("Silenced tip 'x' in ~/.aspect/config.json.")
            .count(),
        1,
        "{err}"
    );
    assert!(err.contains("`aspect tips unsilence 'a$b'`"), "{err}");

    let output = run(dir.path(), "cache", &["tips", "silence", "x"]);
    let err = ok(&output, "tips silence again");
    assert!(
        err.contains("Tip 'x' is already silenced in ~/.aspect/config.json."),
        "{err}"
    );

    let output = run(dir.path(), "cache", &["tips", "list"]);
    let err = ok(&output, "tips list");
    assert!(err.contains("x    user_json\na$b  user_json\n"), "{err}");
    assert!(
        err.contains("Undo one of yours (user_json) with `aspect tips unsilence <id>`."),
        "{err}"
    );
    assert!(output.stdout.is_empty(), "text goes to stderr");

    let output = run(dir.path(), "cache", &["tips", "silence", "--", "-dash"]);
    let err = ok(&output, "tips silence -- -dash");
    assert!(err.contains("`aspect tips unsilence -- -dash`"), "{err}");

    let output = run(dir.path(), "cache", &["tips", "unsilence", "x", "y"]);
    let err = ok(&output, "tips unsilence");
    assert!(
        err.contains("Unsilenced tip 'x' in ~/.aspect/config.json."),
        "{err}"
    );
    assert!(
        err.contains("Tip 'y' is not silenced in ~/.aspect/config.json."),
        "{err}"
    );
}

#[test]
fn an_invalid_user_value_warns_and_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    repo(
        dir.path(),
        "",
        Some(r#"{"tips": {"silence": ["from-repo"]}}"#),
    );
    std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
    std::fs::write(
        dir.path().join("home/.aspect/config.json"),
        r#"{"tips": {"silence": "nope"}}"#,
    )
    .unwrap();
    let output = run(dir.path(), "cache", &["tips", "list"]);
    let err = ok(&output, "tips list");
    let warnings: Vec<&str> = err
        .lines()
        .filter(|l| l.contains("WARNING") && l.contains("\"tips\""))
        .collect();
    assert_eq!(warnings.len(), 1, "warned once:\n{err}");
    assert!(warnings[0].contains("home/.aspect/config.json"), "{err}");
    assert!(
        err.contains("from-repo  repo_json"),
        "the rest kept:\n{err}"
    );
}

/// `--tips:silence=a,b` is one id, which no tip has: a warning, once
/// however often it is given, says to repeat the flag, and nothing is
/// silenced. A `config.json` entry like it is dropped alone, the file's
/// other ids kept.
#[test]
fn a_comma_id_warns_once_and_silences_nothing() {
    let dir = tempfile::tempdir().unwrap();
    repo(
        dir.path(),
        "",
        Some(r#"{"tips": {"silence": ["kept", "x,y"]}}"#),
    );
    let args = ["tips", "list", "--tips:silence=a,b", "--tips:silence=a,b"];
    let output = run(dir.path(), "cache", &args);
    let err = ok(&output, "tips list");
    let flag: Vec<&str> = err
        .lines()
        .filter(|l| l.contains("--tips:silence \"a,b\" is not a tip id"))
        .collect();
    assert_eq!(flag.len(), 1, "warned once:\n{err}");
    assert!(flag[0].contains("repeat the flag"), "{err}");
    let repo_line = err
        .lines()
        .find(|l| l.contains("\"x,y\" is not a tip id"))
        .unwrap_or_else(|| panic!("no repo warning:\n{err}"));
    assert!(repo_line.contains(".aspect/config.json"), "{repo_line}");
    assert!(
        repo_line.contains("split it into list items"),
        "{repo_line}"
    );
    assert!(
        err.contains("kept  repo_json"),
        "the file's valid id counts:\n{err}"
    );
}

/// With tips off for the task, `list` says so and still lists what the
/// `config.json` files silence, read for it alone: a `config.axl`'s list
/// is not read while off.
#[test]
fn list_with_tips_off_says_so_and_reads_the_config_json_files() {
    let dir = tempfile::tempdir().unwrap();
    repo(
        dir.path(),
        CONFIG_AXL,
        Some(r#"{"tips": {"silence": ["from-repo"]}}"#),
    );
    ok(
        &run(dir.path(), "cache", &["tips", "silence", "mine"]),
        "tips silence",
    );
    let doc = list_doc(dir.path(), &["--tips=false"]);
    assert_eq!(doc["enabled"], false);
    assert_eq!(
        listed(dir.path(), &["--tips=false"]),
        serde_json::json!({"mine": ["user_json"], "from-repo": ["repo_json"]})
    );
    let output = run(dir.path(), "cache", &["tips", "list", "--tips=false"]);
    let err = ok(&output, "tips list --tips=false");
    assert!(err.contains("Tips are off for this task"), "{err}");
    assert!(err.contains("mine       user_json"), "{err}");
}

/// With tips off, `list` is the one reader of the `config.json` files, so
/// it warns of a broken one itself, once; with nothing silenced it says
/// tips are off and nothing more.
#[test]
fn list_with_tips_off_warns_of_a_broken_file() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", Some("{"));
    let output = run(dir.path(), "cache", &["tips", "list", "--tips=false"]);
    let err = ok(&output, "tips list --tips=false");
    let warnings: Vec<&str> = err
        .lines()
        .filter(|l| l.contains("WARNING") && l.contains(".aspect/config.json"))
        .collect();
    assert_eq!(warnings.len(), 1, "warned once:\n{err}");
    assert!(warnings[0].contains("failed to parse"), "{err}");
    assert!(err.contains("Tips are off for this task"), "{err}");
    assert!(!err.contains("No tips are silenced"), "said once:\n{err}");
}

/// Writing to a file that is not JSON fails and writes nothing, the error
/// giving the whole reason, as the TUI's `s` shows it with no warning above.
#[test]
fn silencing_into_a_broken_file_fails_with_the_parse_error() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
    std::fs::write(dir.path().join("home/.aspect/config.json"), "{").unwrap();
    let output = run(dir.path(), "cache", &["tips", "silence", "x"]);
    assert_eq!(output.status.code(), Some(1));
    let err = String::from_utf8_lossy(&output.stderr);
    let error = err
        .lines()
        .find(|l| l.starts_with("ERROR:"))
        .unwrap_or_else(|| panic!("no error:\n{err}"));
    assert!(
        error.contains("failed to parse") && error.contains("home/.aspect/config.json"),
        "{error}"
    );
    assert!(error.ends_with("; not writing it"), "{error}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("home/.aspect/config.json")).unwrap(),
        "{",
        "nothing written"
    );
}

/// A comma in an id says how to give several, naming the command typed.
#[test]
fn a_comma_id_says_to_give_each_as_its_own_argument() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    for verb in ["silence", "unsilence"] {
        let output = run(dir.path(), "cache", &["tips", verb, "a,b"]);
        assert_eq!(output.status.code(), Some(1), "{verb}");
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(
            err.contains(&format!(
                "give each id as its own argument (`aspect tips {verb} a b`)"
            )),
            "{verb}: {err}"
        );
    }
}

/// A file that is not JSON is one warning, though both its `editor` and its
/// `tips` are read.
#[test]
fn a_broken_file_warns_once() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
    std::fs::write(dir.path().join("home/.aspect/config.json"), "{").unwrap();
    let output = run(dir.path(), "cache", &["tips", "list"]);
    let err = ok(&output, "tips list");
    let warnings: Vec<&str> = err
        .lines()
        .filter(|l| l.contains("WARNING") && l.contains("home/.aspect/config.json"))
        .collect();
    assert_eq!(warnings.len(), 1, "warned once:\n{err}");
    assert!(warnings[0].contains("failed to parse"), "{err}");
}

/// Processes, not threads: each CLI takes the lock and writes on its own.
#[test]
fn concurrent_silence_processes_lose_no_id() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    let ids: Vec<String> = (0..8).map(|i| format!("tip-{i}")).collect();
    std::thread::scope(|s| {
        for (i, id) in ids.iter().enumerate() {
            let dir = dir.path();
            s.spawn(move || {
                let cache = format!("cache-{i}");
                ok(&run(dir, &cache, &["tips", "silence", id]), id);
            });
        }
    });
    let user = dir.path().join("home/.aspect/config.json");
    let written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&user).unwrap()).unwrap();
    let mut got: Vec<String> = written["tips"]["silence"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    got.sort();
    assert_eq!(got, ids);
}
