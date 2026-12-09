//! `aspect settings` against a real CLI: what each subcommand writes (under
//! `"settings"` in the user's `~/.aspect/config.json`, or with `--repo` the
//! repository's `.aspect/config.json`), what it refuses, where `show` says a
//! setting comes from (the `config.json` files, top level or not, a
//! `config.axl`, the environment, a flag, the default), and that concurrent
//! writers lose nothing.
//!
//! Each test builds its own repository and `$HOME` in a temp folder, so the
//! developer's real home is never read or written.

mod common;

use common::{aspect_cli, base_env};
use serde_json::{Value, json};
use std::path::Path;
use std::process::{Command, Output};

const CONFIG_AXL: &str = r#"
load("@aspect//feature/tips.axl", "Tips")

def config(ctx):
    ctx.features[Tips].args.silence = ["from-config"]
"#;

/// A repository in `dir` with `config.axl` (none when empty) and, when given, a
/// `.aspect/config.json`; `$HOME` is `dir/home`.
fn repo(dir: &Path, config_axl: &str, repo_config: Option<&str>) {
    std::fs::write(dir.join("MODULE.aspect"), "").unwrap();
    let aspect = dir.join(".aspect");
    std::fs::create_dir_all(&aspect).unwrap();
    std::fs::create_dir_all(dir.join("home")).unwrap();
    if !config_axl.is_empty() {
        std::fs::write(aspect.join("config.axl"), config_axl).unwrap();
    }
    if let Some(json) = repo_config {
        std::fs::write(aspect.join("config.json"), json).unwrap();
    }
}

fn run_in(cwd: &Path, home: &Path, cache: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(aspect_cli())
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(base_env())
        .env("ASPECT_CLI_CACHE", cache)
        .env("HOME", home)
        .envs(env.iter().copied())
        .output()
        .unwrap_or_else(|e| panic!("running `aspect {}`: {e}", args.join(" ")))
}

fn run(dir: &Path, cache: &str, args: &[&str]) -> Output {
    run_env(dir, cache, args, &[])
}

fn run_env(dir: &Path, cache: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
    run_in(dir, &dir.join("home"), &dir.join(cache), args, env)
}

fn ok(output: &Output, what: &str) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(0), "{what}:\n{stderr}");
    stderr
}

/// The run failed with exit 1, ending on its verdict; its `ERROR:` line.
fn refused(output: &Output, what: &str) -> String {
    let err = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{what}:\n{err}");
    assert!(
        err.trim_end()
            .lines()
            .last()
            .unwrap_or("")
            .contains("Failed settings"),
        "{what} ends on the verdict:\n{err}"
    );
    err.lines()
        .find(|l| l.starts_with("ERROR:"))
        .unwrap_or_else(|| panic!("{what}: no error:\n{err}"))
        .to_owned()
}

fn read_json(path: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn user_file(dir: &Path) -> std::path::PathBuf {
    dir.join("home/.aspect/config.json")
}

/// The `aspect settings show --output=json` document.
fn show_doc(dir: &Path, extra: &[&str], env: &[(&str, &str)]) -> Value {
    let mut args = vec!["settings", "show", "--output=json"];
    args.extend_from_slice(extra);
    let output = run_env(dir, "cache", &args, env);
    ok(&output, "settings show");
    serde_json::from_slice(&output.stdout).unwrap()
}

/// `key`'s entry in a `show` document.
fn entry<'a>(doc: &'a Value, key: &str) -> &'a Value {
    doc["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["key"] == key)
        .unwrap_or_else(|| panic!("no {key}: {doc}"))
}

/// `tips.silence` in `aspect settings show --output=json`, as `{id: [sources]}`.
fn silenced(dir: &Path, extra: &[&str]) -> Value {
    let doc = show_doc(dir, extra, &[]);
    let mut out = serde_json::Map::new();
    for source in entry(&doc, "tips.silence")["sources"].as_array().unwrap() {
        for id in source["value"].as_array().unwrap() {
            let ids = out
                .entry(id.as_str().unwrap().to_owned())
                .or_insert_with(|| json!([]));
            ids.as_array_mut().unwrap().push(source["source"].clone());
        }
    }
    out.into()
}

#[test]
fn show_names_every_silence_source_and_add_writes_only_the_users_file() {
    let dir = tempfile::tempdir().unwrap();
    let repo_config = r#"{"tips": {"silence": ["from-repo", "shared"]}}"#;
    repo(dir.path(), CONFIG_AXL, Some(repo_config));

    let output = run(
        dir.path(),
        "cache",
        &["settings", "add", "tips.silence", "mine", "shared"],
    );
    let err = ok(&output, "settings add");
    assert!(
        err.contains("`aspect settings remove tips.silence mine`"),
        "{err}"
    );
    let user = user_file(dir.path());
    let written = read_json(&user);
    assert_eq!(
        written,
        json!({"settings": {"tips": {"silence": ["mine", "shared"]}}})
    );

    assert_eq!(
        silenced(dir.path(), &[]),
        json!({
            "from-config": ["config_axl"],
            "mine": ["user_config"],
            "shared": ["user_config", "repo_config"],
            "from-repo": ["repo_config"],
        })
    );
    // The command line's ids join config.axl's rather than replacing them.
    assert_eq!(
        silenced(
            dir.path(),
            &["--tips:silence=typed", "--tips:silence=from-config"]
        ),
        json!({
            "typed": ["flag"],
            "from-config": ["flag", "config_axl"],
            "mine": ["user_config"],
            "shared": ["user_config", "repo_config"],
            "from-repo": ["repo_config"],
        })
    );

    // One bad id writes none of them, and the run ends on its verdict.
    let output = run(
        dir.path(),
        "cache",
        &["settings", "add", "tips.silence", "a", "b c", "d"],
    );
    let error = refused(&output, "a bad id");
    assert!(
        error.contains("\"b c\" is not a tip id; nothing written"),
        "{error}"
    );
    assert_eq!(read_json(&user), written, "nothing written");

    let output = run(
        dir.path(),
        "cache",
        &["settings", "remove", "tips.silence", "shared"],
    );
    let err = ok(&output, "settings remove");
    assert!(
        err.contains("It is still in tips.silence from the repository's"),
        "{err}"
    );
    let output = run(
        dir.path(),
        "cache",
        &["settings", "remove", "tips.silence", "from-repo"],
    );
    let err = ok(&output, "settings remove, never the user's");
    assert!(
        err.contains("\"from-repo\" is not in tips.silence in ~/.aspect/config.json.\n  It is in tips.silence from the repository's"),
        "{err}"
    );
    assert_eq!(silenced(dir.path(), &[])["shared"], json!(["repo_config"]));
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".aspect/config.json")).unwrap(),
        repo_config,
        "the repository's file is written only with --repo"
    );
}

/// What the list commands print: each value typed once, the undo command
/// ready to paste, the user's file under `~`, and what is already so said
/// as such; and no verdict on a passing run (the `answer` preset).
#[test]
fn the_list_commands_say_what_they_did() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    let add = |ids: &[&str]| {
        let mut args = vec!["settings", "add", "tips.silence"];
        args.extend_from_slice(ids);
        run(dir.path(), "cache", &args)
    };
    let err = ok(&add(&["x", "x", "a$b"]), "settings add");
    assert_eq!(
        err.matches("Added \"x\" to tips.silence in ~/.aspect/config.json.")
            .count(),
        1,
        "{err}"
    );
    assert!(
        err.contains("`aspect settings remove tips.silence 'a$b'`"),
        "{err}"
    );
    assert!(!err.contains("Passed"), "no verdict on a pass: {err}");

    let err = ok(&add(&["x"]), "settings add again");
    assert!(
        err.contains("\"x\" is already in tips.silence in ~/.aspect/config.json."),
        "{err}"
    );

    let err = ok(&add(&["--", "-dash"]), "settings add -- -dash");
    assert!(
        err.contains("`aspect settings remove tips.silence -- -dash`"),
        "{err}"
    );

    let output = run(
        dir.path(),
        "cache",
        &["settings", "remove", "tips.silence", "x", "y"],
    );
    let err = ok(&output, "settings remove");
    assert!(
        err.contains("Removed \"x\" from tips.silence in ~/.aspect/config.json."),
        "{err}"
    );
    assert!(
        err.contains("\"y\" is not in tips.silence in ~/.aspect/config.json."),
        "{err}"
    );

    let output = run(dir.path(), "cache", &["settings", "get", "tips.silence"]);
    ok(&output, "settings get");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "[\"a$b\",\"-dash\"]\n"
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
    std::fs::write(user_file(dir.path()), r#"{"tips": {"silence": "nope"}}"#).unwrap();
    let output = run(dir.path(), "cache", &["settings", "show"]);
    let err = ok(&output, "settings show");
    let warnings: Vec<&str> = err
        .lines()
        .filter(|l| l.contains("WARNING") && l.contains("\"tips\""))
        .collect();
    assert_eq!(warnings.len(), 1, "warned once:\n{err}");
    assert!(warnings[0].contains("home/.aspect/config.json"), "{err}");
    assert!(
        err.contains("tips.silence  [\"from-repo\"]"),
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
    let args = [
        "settings",
        "show",
        "--tips:silence=a,b",
        "--tips:silence=a,b",
    ];
    let output = run(dir.path(), "cache", &args);
    let err = ok(&output, "settings show");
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
        err.contains("tips.silence  [\"kept\"]"),
        "the file's valid id counts:\n{err}"
    );
}

/// With tips off for the task, `show` says so and still lists what the
/// `config.json` files silence: a `config.axl`'s list is not read while off.
#[test]
fn show_with_tips_off_says_so_and_reads_the_config_json_files() {
    let dir = tempfile::tempdir().unwrap();
    repo(
        dir.path(),
        CONFIG_AXL,
        Some(r#"{"tips": {"silence": ["from-repo"]}}"#),
    );
    ok(
        &run(
            dir.path(),
            "cache",
            &["settings", "add", "tips.silence", "mine"],
        ),
        "settings add",
    );
    let doc = show_doc(dir.path(), &["--tips=false"], &[]);
    assert_eq!(entry(&doc, "tips.silence")["feature_enabled"], false);
    assert_eq!(entry(&doc, "editor")["feature_enabled"], true);
    assert_eq!(
        silenced(dir.path(), &["--tips=false"]),
        json!({"mine": ["user_config"], "from-repo": ["repo_config"]})
    );
    let output = run(dir.path(), "cache", &["settings", "show", "--tips=false"]);
    let err = ok(&output, "settings show --tips=false");
    assert!(
        err.contains("The Tips feature is off for this task"),
        "{err}"
    );
}

/// With tips off, `show` is the one reader of the `config.json` files'
/// lists, so it warns of a broken one itself, once.
#[test]
fn show_with_tips_off_warns_of_a_broken_file() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", Some("{"));
    let output = run(dir.path(), "cache", &["settings", "show", "--tips=false"]);
    let err = ok(&output, "settings show --tips=false");
    let warnings: Vec<&str> = err
        .lines()
        .filter(|l| l.contains("WARNING") && l.contains(".aspect/config.json"))
        .collect();
    assert_eq!(warnings.len(), 1, "warned once:\n{err}");
    assert!(warnings[0].contains("failed to parse"), "{err}");
}

/// Writing to a file that is not JSON fails and writes nothing, the error
/// giving the whole reason, as the TUI's `s` shows it with no warning above.
#[test]
fn a_write_into_a_broken_file_fails_with_the_parse_error() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
    std::fs::write(user_file(dir.path()), "{").unwrap();
    for args in [
        &["settings", "add", "tips.silence", "x"][..],
        &["settings", "set", "editor", "none"],
    ] {
        let error = refused(&run(dir.path(), "cache", args), &args.join(" "));
        assert!(
            error.contains("failed to parse") && error.contains("home/.aspect/config.json"),
            "{error}"
        );
        assert!(error.ends_with("; not writing it"), "{error}");
        assert_eq!(
            std::fs::read_to_string(user_file(dir.path())).unwrap(),
            "{",
            "nothing written"
        );
    }
}

/// A comma in a value says how to give several, naming the command typed.
#[test]
fn a_comma_id_says_to_give_each_as_its_own_argument() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    for verb in ["add", "remove"] {
        let output = run(
            dir.path(),
            "cache",
            &["settings", verb, "tips.silence", "a,b"],
        );
        let error = refused(&output, verb);
        assert!(
            error.contains(&format!(
                "give each value as its own argument (`aspect settings {verb} tips.silence a b`)"
            )),
            "{verb}: {error}"
        );
    }
}

/// A file that is not JSON is one warning, though every setting of it is
/// read.
#[test]
fn a_broken_file_warns_once() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
    std::fs::write(user_file(dir.path()), "{").unwrap();
    let output = run(dir.path(), "cache", &["settings", "show"]);
    let err = ok(&output, "settings show");
    let warnings: Vec<&str> = err
        .lines()
        .filter(|l| l.contains("WARNING") && l.contains("home/.aspect/config.json"))
        .collect();
    assert_eq!(warnings.len(), 1, "warned once:\n{err}");
    assert!(warnings[0].contains("failed to parse"), "{err}");
}

/// Processes, not threads: each CLI takes the lock and writes on its own,
/// to the user's file or, with `--repo`, the repository's, which is written
/// under the user's lock.
#[test]
fn concurrent_writers_lose_no_id() {
    for repo_flag in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        repo(dir.path(), "", None);
        let ids: Vec<String> = (0..8).map(|i| format!("tip-{i}")).collect();
        std::thread::scope(|s| {
            for (i, id) in ids.iter().enumerate() {
                let dir = dir.path();
                s.spawn(move || {
                    let cache = format!("cache-{i}");
                    let mut args = vec!["settings", "add"];
                    if repo_flag {
                        args.push("--repo");
                    }
                    args.extend(["tips.silence", id.as_str()]);
                    ok(&run(dir, &cache, &args), id);
                });
            }
        });
        let file = if repo_flag {
            dir.path().join(".aspect/config.json")
        } else {
            user_file(dir.path())
        };
        let mut got: Vec<String> = read_json(&file)["settings"]["tips"]["silence"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        got.sort();
        assert_eq!(got, ids, "repo={repo_flag}");
        if repo_flag {
            assert!(!user_file(dir.path()).exists(), "the user's file untouched");
            assert!(
                !dir.path().join(".aspect/.config.json.lock").exists(),
                "no lock file in the checkout"
            );
        }
    }
}

/// `set editor none` from no `~/.aspect/config.json` at all makes one with
/// the setting under `"settings"`; a top-level copy earlier releases wrote
/// is dropped when the key is written, every other key kept.
#[test]
fn set_writes_under_settings_and_drops_the_top_level_copy() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    let user = user_file(dir.path());
    let err = ok(
        &run(dir.path(), "cache", &["settings", "set", "editor", "none"]),
        "settings set",
    );
    assert!(
        err.contains("Set editor to \"none\" in ~/.aspect/config.json."),
        "{err}"
    );
    assert_eq!(read_json(&user), json!({"settings": {"editor": "none"}}));

    std::fs::write(
        &user,
        r#"{"deployments": {"d": {"url": "https://x"}}, "editor": "zed", "tui": "auto"}"#,
    )
    .unwrap();
    let doc = show_doc(dir.path(), &[], &[]);
    let editor = entry(&doc, "editor");
    assert_eq!(editor["value"], "zed", "the top level is still read");
    assert_eq!(editor["sources"][0]["top_level"], true);
    ok(
        &run(
            dir.path(),
            "cache",
            &["settings", "set", "editor", "cursor"],
        ),
        "settings set over a top-level copy",
    );
    assert_eq!(
        read_json(&user),
        json!({
            "deployments": {"d": {"url": "https://x"}},
            "tui": "auto",
            "settings": {"editor": "cursor"},
        })
    );
    let err = ok(
        &run(dir.path(), "cache", &["settings", "unset", "tui"]),
        "settings unset",
    );
    assert!(
        err.contains("It is now \"off\", from the default."),
        "{err}"
    );
    let err = ok(
        &run(dir.path(), "cache", &["settings", "unset", "tui"]),
        "settings unset again",
    );
    assert!(
        err.contains("tui is not set in ~/.aspect/config.json."),
        "{err}"
    );
    let output = run(
        dir.path(),
        "cache",
        &["settings", "set", "color_depth", "256"],
    );
    ok(&output, "settings set color_depth");
    assert_eq!(read_json(&user)["settings"]["color_depth"], 256, "a number");
}

/// An unknown key or a bad value names the valid ones, with a "did you
/// mean" for a near miss, and writes nothing.
#[test]
fn a_bad_key_or_value_names_the_valid_ones_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    for (args, wanted) in [
        (
            &["settings", "set", "color-depth", "256"][..],
            "unknown setting \"color-depth\"; did you mean \"color_depth\"?",
        ),
        (
            &["settings", "set", "edtor", "none"][..],
            "unknown setting \"edtor\"; did you mean \"editor\"? The settings are editor, tui,",
        ),
        (
            &["settings", "set", "tui", "aut"],
            "tui: \"aut\" is neither off nor auto; did you mean \"auto\"? Nothing written.",
        ),
        (
            &["settings", "set", "editor", "vscod"],
            "did you mean \"vscode\"? Nothing written.",
        ),
        (
            &["settings", "set", "appearance", "dim"],
            "\"appearance\" is \"auto\", \"light\" or \"dark\"",
        ),
        (
            &["settings", "set", "theme", "colorblnd"],
            "did you mean \"colorblind\"? Nothing written.",
        ),
        (
            &["settings", "set", "tips.silence", "x"],
            "tips.silence is a list: add to it with `aspect settings add tips.silence <value>`",
        ),
        (&["settings", "set", "themes", "{}"], "themes is an object"),
        (
            &["settings", "add", "editor", "x"],
            "editor is no list: set it with `aspect settings set editor <value>`",
        ),
        (
            &["settings", "set", "deployments", "x"],
            "deployments is no setting",
        ),
        (
            &["settings", "get", "thme"],
            "unknown setting \"thme\"; did you mean \"theme\"?",
        ),
    ] {
        let error = refused(&run(dir.path(), "cache", args), &args.join(" "));
        assert!(error.contains(wanted), "{}: {error}", args.join(" "));
    }
    assert!(!user_file(dir.path()).exists(), "nothing written");
}

/// `--repo` writes the repository's `.aspect/config.json` alone, under
/// `"settings"`, and says to commit it; it takes only the keys that file is
/// read for, and for `editor` no URL template.
#[test]
fn repo_writes_the_repositorys_file_and_only_its_keys() {
    let dir = tempfile::tempdir().unwrap();
    repo(
        dir.path(),
        "",
        Some(r#"{"editor": "zed", "deployments": {}}"#),
    );
    let repo_file = dir.path().join(".aspect/config.json");
    let err = ok(
        &run(
            dir.path(),
            "cache",
            &["settings", "set", "--repo", "editor", "none"],
        ),
        "settings set --repo",
    );
    assert!(
        err.contains("Set editor to \"none\" in the repository's .aspect/config.json."),
        "{err}"
    );
    assert!(
        err.contains("commit it to share the change with everyone"),
        "{err}"
    );
    let err = ok(
        &run(
            dir.path(),
            "cache",
            &["settings", "add", "--repo", "tips.silence", "server-crash"],
        ),
        "settings add --repo",
    );
    assert!(
        err.contains("`aspect settings remove --repo tips.silence server-crash`"),
        "{err}"
    );
    assert_eq!(
        read_json(&repo_file),
        json!({
            "deployments": {},
            "settings": {"editor": "none", "tips": {"silence": ["server-crash"]}},
        })
    );
    assert!(!user_file(dir.path()).exists(), "the user's file untouched");
    let doc = show_doc(dir.path(), &[], &[]);
    assert_eq!(
        doc["repo_config_path"],
        repo_file.canonicalize().unwrap().to_str().unwrap()
    );
    let editor = entry(&doc, "editor");
    assert_eq!(editor["value"], "none");
    assert_eq!(editor["sources"][0]["source"], "repo_config");

    let before = std::fs::read_to_string(&repo_file).unwrap();
    for (args, wanted) in [
        (
            &["settings", "set", "--repo", "tui", "auto"][..],
            "tui is yours alone; drop --repo",
        ),
        (
            &["settings", "set", "--repo", "theme", "ansi"],
            "theme is yours alone; drop --repo",
        ),
        (
            &[
                "settings",
                "set",
                "--repo",
                "editor",
                "myeditor://open?f={path}",
            ],
            "a URL template belongs in your own ~/.aspect/config.json",
        ),
    ] {
        let error = refused(&run(dir.path(), "cache", args), &args.join(" "));
        assert!(error.contains(wanted), "{}: {error}", args.join(" "));
    }
    assert_eq!(
        std::fs::read_to_string(&repo_file).unwrap(),
        before,
        "nothing written"
    );
    assert!(!user_file(dir.path()).exists(), "the user's file untouched");

    let err = ok(
        &run(
            dir.path(),
            "cache",
            &["settings", "unset", "--repo", "editor"],
        ),
        "settings unset --repo",
    );
    assert!(
        err.contains("Unset editor in the repository's .aspect/config.json."),
        "{err}"
    );
    assert_eq!(
        read_json(&repo_file),
        json!({"deployments": {}, "settings": {"tips": {"silence": ["server-crash"]}}})
    );
    assert!(!user_file(dir.path()).exists(), "the user's file untouched");
}

/// A repository's `.aspect/config.json` that is a symbolic link is not
/// written through: a cloned repository could point it anywhere.
#[cfg(unix)]
#[test]
fn repo_refuses_a_symlinked_file() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    let elsewhere = dir.path().join("elsewhere.json");
    std::fs::write(&elsewhere, "{}").unwrap();
    std::os::unix::fs::symlink(&elsewhere, dir.path().join(".aspect/config.json")).unwrap();
    let error = refused(
        &run(
            dir.path(),
            "cache",
            &["settings", "set", "--repo", "editor", "none"],
        ),
        "settings set --repo through a link",
    );
    assert!(error.contains("is a symbolic link"), "{error}");
    assert_eq!(std::fs::read_to_string(&elsewhere).unwrap(), "{}");
}

/// Run from the home directory, outside any repository, `show` lists the
/// user's file once, as the user's.
#[test]
fn show_from_home_lists_the_users_file_once() {
    let dir = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(home.join(".aspect")).unwrap();
    std::fs::write(
        home.join(".aspect/config.json"),
        r#"{"settings": {"editor": "myeditor://open?f={path}"}}"#,
    )
    .unwrap();
    let output = run_in(
        &home,
        &home,
        &dir.path().join("cache"),
        &["settings", "show", "--output=json"],
        &[],
    );
    ok(&output, "settings show from home");
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    let editor = entry(&doc, "editor");
    assert_eq!(editor["value"], "myeditor://open?f={path}");
    let kinds: Vec<&str> = editor["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["source"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["user_config", "default"]);
}

/// Outside any repository, `--repo` has no file to write and says why.
#[test]
fn repo_outside_a_repository_fails() {
    // Under /tmp: a scratch root may sit inside a checkout (Bazel's
    // execroot), whose markers would make it a repository.
    let dir = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let home = dir.path().join("home");
    let cwd = dir.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    for args in [
        &["settings", "set", "--repo", "editor", "none"][..],
        &["settings", "add", "--repo", "tips.silence", "x"],
        &["settings", "path", "--repo"],
    ] {
        let output = run_in(&cwd, &home, &dir.path().join("cache"), args, &[]);
        let error = refused(&output, &args.join(" "));
        assert!(error.contains("is in none"), "{}: {error}", args.join(" "));
    }
    assert!(!cwd.join(".aspect").exists(), "nothing written");
    let output = run_in(
        &cwd,
        &home,
        &dir.path().join("cache"),
        &["settings", "set", "editor", "none"],
        &[],
    );
    ok(&output, "the user's file needs no repository");
}

/// `show` gives each setting's value and every source that sets it, highest
/// first: a flag, the environment, the `config.json` files (the top-level
/// spelling marked), a `config.axl` and the default.
#[test]
fn show_gives_every_source_highest_first() {
    let dir = tempfile::tempdir().unwrap();
    let config = r#"
load("@aspect//feature/console.axl", "Console")

def config(ctx):
    ctx.features[Console].args.file_hyperlink_format = "zed"
    ctx.theme.select(appearance = "light")
"#;
    repo(
        dir.path(),
        config,
        Some(r#"{"settings": {"editor": "idea"}}"#),
    );
    std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
    std::fs::write(user_file(dir.path()), r#"{"editor": "cursor"}"#).unwrap();
    let env = [("ASPECT_FILE_HYPERLINK_FORMAT", "vscode")];
    let doc = show_doc(dir.path(), &[], &env);
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(
        doc["user_config_path"],
        user_file(dir.path()).to_str().unwrap()
    );
    let editor = entry(&doc, "editor");
    assert_eq!(editor["value"], "vscode");
    let sources: Vec<(&str, &str)> = editor["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["source"].as_str().unwrap(), s["value"].as_str().unwrap()))
        .collect();
    assert_eq!(
        sources,
        [
            ("env", "vscode"),
            ("user_config", "cursor"),
            ("repo_config", "idea"),
            ("config_axl", "zed"),
            ("default", "auto"),
        ]
    );
    assert_eq!(editor["sources"][1]["top_level"], true);
    assert_eq!(editor["sources"][2]["top_level"], false);
    assert_eq!(
        editor["sources"][3]["name"],
        "ctx.features[Console].args.file_hyperlink_format"
    );
    let appearance = entry(&doc, "appearance");
    assert_eq!(appearance["value"], "light");
    assert_eq!(appearance["sources"][0]["source"], "config_axl");

    let output = run_env(
        dir.path(),
        "cache",
        &["settings", "show", "--console:file-hyperlink-format=none"],
        &env,
    );
    let err = ok(&output, "settings show with the flag");
    assert!(
        err.contains("editor        \"none\"\n  takes auto, none, an editor's name (vscode,"),
        "the value, then what it takes:\n{err}"
    );
    assert!(
        err.contains("\n  flag         \"none\""),
        "the flag first:\n{err}"
    );
    assert!(
        err.contains("your ~/.aspect/config.json (top level)"),
        "{err}"
    );
    assert!(output.stdout.is_empty(), "text goes to stderr");

    let output = run_env(dir.path(), "cache", &["settings", "get", "editor"], &env);
    let err = ok(&output, "settings get");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "vscode\n");
    assert!(
        err.contains("from ASPECT_FILE_HYPERLINK_FORMAT in the environment"),
        "{err}"
    );

    let output = run(dir.path(), "cache", &["settings", "path"]);
    ok(&output, "settings path");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("{}\n", user_file(dir.path()).display())
    );
}

/// `set theme` and `unset theme` over a theme selection change its `name`
/// alone, keeping its roles, and say so.
#[test]
fn set_and_unset_theme_keep_a_selections_roles() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    let user = user_file(dir.path());
    std::fs::create_dir_all(user.parent().unwrap()).unwrap();
    std::fs::write(
        &user,
        r#"{"theme": {"name": "ansi", "roles": {"error": 160}}}"#,
    )
    .unwrap();
    let err = ok(
        &run(dir.path(), "cache", &["settings", "set", "theme", "mono"]),
        "settings set theme",
    );
    assert!(
        err.contains("Set theme to \"mono\" in ~/.aspect/config.json."),
        "{err}"
    );
    assert!(!err.contains("does not apply"), "{err}");
    assert_eq!(
        read_json(&user),
        json!({"settings": {"theme": {"name": "mono", "roles": {"error": 160}}}})
    );
    let err = ok(
        &run(dir.path(), "cache", &["settings", "unset", "theme"]),
        "settings unset theme",
    );
    assert!(
        err.contains("Unset theme in ~/.aspect/config.json."),
        "{err}"
    );
    assert!(
        err.contains("It is now \"aspect\", from the default."),
        "{err}"
    );
    assert_eq!(
        read_json(&user),
        json!({"settings": {"theme": {"roles": {"error": 160}}}})
    );

    // A selection's own field still sets a plain key after it is unset,
    // and unset says so.
    std::fs::write(
        &user,
        r#"{"settings": {"appearance": "light", "theme": {"appearance": "dark"}}}"#,
    )
    .unwrap();
    let err = ok(
        &run(dir.path(), "cache", &["settings", "unset", "appearance"]),
        "settings unset appearance",
    );
    assert!(
        err.contains(
            "It is now \"dark\", from your ~/.aspect/config.json theme.appearance; edit the file to change that."
        ),
        "{err}"
    );
    assert!(!err.contains("still sets it"), "said once: {err}");

    // The plain key already gone, the selection's field kept: the note
    // names it.
    let err = ok(
        &run(dir.path(), "cache", &["settings", "unset", "appearance"]),
        "settings unset appearance again",
    );
    assert!(
        err.contains("theme.appearance still sets it; edit the file to change that."),
        "{err}"
    );

    // A field its reader ignores sets nothing, so no note.
    std::fs::write(
        &user,
        r#"{"settings": {"appearance": "light", "theme": {"appearance": "bogus"}}}"#,
    )
    .unwrap();
    let err = ok(
        &run(dir.path(), "cache", &["settings", "unset", "appearance"]),
        "settings unset appearance over an ignored field",
    );
    assert!(!err.contains("still sets it"), "{err}");
}

/// A top-level copy that `"settings"` shadows shows in `show`, ignored;
/// `add` joins a shadowed list into the one it writes rather than dropping
/// its ids, and says which it moved; `remove` of an id only there removes
/// it.
#[test]
fn a_shadowed_top_level_copy_shows_and_add_keeps_its_ids() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    let user = user_file(dir.path());
    std::fs::create_dir_all(user.parent().unwrap()).unwrap();
    std::fs::write(
        &user,
        r#"{"editor": "zed", "tips": {"silence": ["old"]},
            "settings": {"editor": "none", "tips": {"silence": ["new"]}}}"#,
    )
    .unwrap();
    let doc = show_doc(dir.path(), &[], &[]);
    for (key, hidden) in [("editor", json!("zed")), ("tips.silence", json!(["old"]))] {
        let shadowed = entry(&doc, key)["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["top_level"] == true)
            .unwrap_or_else(|| panic!("{key}: no top-level source: {doc}"))
            .clone();
        assert_eq!(shadowed["value"], hidden, "{key}");
        assert!(
            shadowed["ignored"]
                .as_str()
                .unwrap()
                .starts_with("shadowed by"),
            "{key}: {shadowed}"
        );
    }
    assert_eq!(entry(&doc, "tips.silence")["value"], json!(["new"]));
    let err = ok(
        &run(
            dir.path(),
            "cache",
            &["settings", "add", "tips.silence", "more"],
        ),
        "settings add",
    );
    assert!(
        err.contains("Also moved \"old\" from the file's top level"),
        "{err}"
    );
    assert!(
        !err.contains("\"new\""),
        "an id already in effect is not moved: {err}"
    );
    assert_eq!(
        read_json(&user)["settings"]["tips"]["silence"],
        json!(["new", "old", "more"])
    );

    // An id only in the shadowed copy, removed, is removed, and says so.
    std::fs::write(
        &user,
        r#"{"tips": {"silence": ["old", "kept", "new"]}, "settings": {"tips": {"silence": ["new"]}}}"#,
    )
    .unwrap();
    let err = ok(
        &run(
            dir.path(),
            "cache",
            &["settings", "remove", "tips.silence", "old"],
        ),
        "settings remove of a shadowed id",
    );
    assert!(
        err.contains("Removed \"old\" from tips.silence in ~/.aspect/config.json."),
        "{err}"
    );
    assert!(
        err.contains("Also moved \"kept\" from the file's top level"),
        "only the id not already in effect: {err}"
    );
    assert_eq!(
        read_json(&user),
        json!({"settings": {"tips": {"silence": ["new", "kept"]}}})
    );

    // An id only in the shadowed copy, added, is added: it applies now.
    std::fs::write(
        &user,
        r#"{"tips": {"silence": ["old"]}, "settings": {"tips": {"silence": ["new"]}}}"#,
    )
    .unwrap();
    let err = ok(
        &run(
            dir.path(),
            "cache",
            &["settings", "add", "tips.silence", "old"],
        ),
        "settings add of a shadowed id",
    );
    assert!(err.contains("Added \"old\" to tips.silence"), "{err}");
    assert!(!err.contains("Also moved"), "{err}");
}

/// `show` gives what each setting takes, and the repository's file path
/// wherever the readers read one, a repository marked by its
/// `.aspect/config.json` alone included.
#[test]
fn show_gives_what_each_setting_takes_and_the_repositorys_path() {
    let dir = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(work.join(".aspect")).unwrap();
    std::fs::write(
        work.join(".aspect/config.json"),
        r#"{"settings": {"editor": "zed"}}"#,
    )
    .unwrap();
    let output = run_in(
        &work,
        &home,
        &dir.path().join("cache"),
        &["settings", "show", "--output=json"],
        &[],
    );
    ok(&output, "settings show");
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        doc["repo_config_path"],
        work.join(".aspect/config.json")
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
    );
    assert_eq!(entry(&doc, "editor")["value"], "zed");
    assert!(
        entry(&doc, "tui")["accepts"]
            .as_str()
            .unwrap()
            .contains("off or auto"),
        "{doc}"
    );
}

/// `--repo` writes the repository's file though the user's `~/.aspect`
/// cannot be made, without the lock, saying so.
#[cfg(unix)]
#[test]
fn repo_writes_without_a_writable_home() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    let home = dir.path().join("home");
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o555)).unwrap();
    if std::fs::write(home.join("probe"), "").is_ok() {
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let output = run(
        dir.path(),
        "cache",
        &["settings", "set", "--repo", "editor", "none"],
    );
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = ok(&output, "settings set --repo with a read-only home");
    assert!(err.contains("was written without a lock"), "{err}");
    assert_eq!(
        read_json(&dir.path().join(".aspect/config.json")),
        json!({"settings": {"editor": "none"}})
    );
}

/// The moved-ids line names only ids that were in effect from no source:
/// one the repository's file already silences was not moved into effect.
#[test]
fn moved_ids_leave_out_one_in_effect_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    repo(
        dir.path(),
        "",
        Some(r#"{"settings":{"tips":{"silence":["x"]}}}"#),
    );
    let user = user_file(dir.path());
    std::fs::create_dir_all(user.parent().unwrap()).unwrap();
    std::fs::write(
        &user,
        r#"{"tips":{"silence":["old","both","x"]},"settings":{"tips":{"silence":["new","both"]}}}"#,
    )
    .unwrap();
    let err = ok(
        &run(
            dir.path(),
            "cache",
            &["settings", "remove", "tips.silence", "old"],
        ),
        "settings remove",
    );
    assert!(err.contains("Removed \"old\""), "{err}");
    assert!(
        !err.contains("Also moved"),
        "x was in effect from the repository's file: {err}"
    );
    assert_eq!(
        read_json(&user),
        json!({"settings": {"tips": {"silence": ["new", "both", "x"]}}})
    );
}
