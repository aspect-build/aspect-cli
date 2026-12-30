//! `aspect settings` against a real CLI: what each subcommand writes (under
//! `"settings"` in the user's `~/.aspect/config.json`, or with `--repo` the
//! repository's `.aspect/config.json`), what it refuses, where `show` says a
//! setting comes from (the `config.json` files under `"settings"`, a
//! `config.axl`, the environment, a flag, the default), that a top-level
//! key is not read, and that concurrent writers lose nothing.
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

/// `text` with each run of spaces read as one, so an assertion on `show`'s
/// columns does not depend on how wide the longest key pads them.
fn squeezed(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if !(c == ' ' && out.ends_with(' ')) {
            out.push(c);
        }
    }
    out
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
    silenced_in(&show_doc(dir, extra, &[]))
}

/// `tips.silence` in a `show` document, as `{id: [sources]}`.
fn silenced_in(doc: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for source in entry(doc, "tips.silence")["sources"].as_array().unwrap() {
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
    let repo_config = r#"{"settings": {"tips": {"silence": ["from-repo", "shared"]}}}"#;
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
        Some(r#"{"settings": {"tips": {"silence": ["from-repo"]}}}"#),
    );
    std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
    std::fs::write(
        user_file(dir.path()),
        r#"{"settings": {"tips": {"silence": "nope"}}}"#,
    )
    .unwrap();
    let output = run(dir.path(), "cache", &["settings", "show"]);
    let err = ok(&output, "settings show");
    let warnings: Vec<&str> = err
        .lines()
        .filter(|l| l.contains("WARNING") && l.contains("\"tips\""))
        .collect();
    assert_eq!(warnings.len(), 1, "warned once:\n{err}");
    assert!(warnings[0].contains("~/.aspect/config.json"), "{err}");
    assert!(
        err.lines()
            .any(|l| l.starts_with("tips.silence ") && l.ends_with(" [\"from-repo\"]")),
        "the rest kept:\n{err}"
    );
}

/// A task that prints, as JSON, what the run's theme applies: its `name`
/// and `show_logo` (`ctx.std.theme.info`) and each role's SGR parameters
/// (`ctx.std.theme.params`) of `error`, `info` and `warning`.
const THEME_PROBE: &str = r#"
def _impl(ctx):
    info = ctx.std.theme.info()
    roles = {r: ctx.std.theme.params(r) for r in ["error", "info", "warning"]}
    ctx.std.io.stdout.write(json.encode({"name": info["name"], "show_logo": info["show_logo"], "roles": roles}) + "\n")
    return 0

theme_probe = task(summary = "Print the applied theme.", implementation = _impl)
"#;

/// What [`THEME_PROBE`] prints in a repository whose `.aspect/config.json`
/// is `repo_config`, with colour forced at 24 bits.
fn applied_theme(repo_config: &str) -> Value {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", Some(repo_config));
    std::fs::write(dir.path().join(".aspect/theme_probe.axl"), THEME_PROBE).unwrap();
    let output = run_env(
        dir.path(),
        "cache",
        &["theme-probe"],
        &[("CLICOLOR_FORCE", "1"), ("COLORTERM", "truecolor")],
    );
    ok(&output, "theme-probe");
    serde_json::from_slice(&output.stdout).unwrap()
}

/// A number too large for a float (`1e400`), which AXL cannot hold, is
/// shown as its text, and every source holding one is judged as its reader
/// judges it: `console.tui` set to one is ignored; a role set to one is
/// left out of the theme, as any bad role value is, and the rest of its
/// object stands, whether `theme.roles`, a theme written in place or one of
/// `themes`, so `settings` says what the applied theme does. `unset` says
/// whether it removed anything from a file holding one, anywhere.
#[test]
fn a_number_too_large_for_a_float_is_shown_as_its_text() {
    let dir = tempfile::tempdir().unwrap();
    let roles = r##"{"settings": {"console": {"tui": 1e400},
        "theme": {"roles": {"error": 1, "info": -1E309, "warning": "#ff0000"}},
        "themes": {"bad": {"extends": "aspect-dark", "roles": {"info": 1e400}}}}}"##;
    repo(dir.path(), "", Some(roles));
    let doc = show_doc(dir.path(), &[], &[]);
    let repo_source = |key: &str| {
        let found = entry(&doc, key);
        found["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["source"] == "repo_config")
            .unwrap_or_else(|| panic!("{key}: no repo_config source: {found}"))
            .clone()
    };
    let tui = repo_source("console.tui");
    assert_eq!(tui["value"], "1e400", "{tui}");
    assert_eq!(tui["ignored"], "1e400 is neither off nor auto", "{tui}");
    assert_eq!(entry(&doc, "console.tui")["value"], "off");
    let theme_roles = repo_source("theme.roles");
    assert_eq!(
        theme_roles["value"],
        json!({"error": 1, "info": "-1E309", "warning": "#ff0000"}),
        "{theme_roles}"
    );
    assert!(theme_roles.get("ignored").is_none(), "{theme_roles}");
    assert_eq!(
        entry(&doc, "theme.roles")["value"],
        json!({"error": 1, "warning": "#ff0000"})
    );
    let themes = repo_source("themes");
    assert_eq!(
        themes["value"],
        json!({"bad": {"extends": "aspect-dark", "roles": {"info": "1e400"}}}),
        "{themes}"
    );
    assert!(themes.get("ignored").is_none(), "{themes}");

    let output = run(dir.path(), "cache", &["settings", "get", "console.tui"]);
    let err = ok(&output, "settings get console.tui");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "off\n");
    assert!(err.contains("from the default"), "{err}");
    let output = run(dir.path(), "cache", &["settings", "get", "theme.roles"]);
    let err = ok(&output, "settings get theme.roles");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "{\"error\":1,\"warning\":\"#ff0000\"}\n"
    );
    assert!(err.contains("merged from: "), "{err}");
    let err = ok(
        &run(dir.path(), "cache", &["settings", "show"]),
        "settings show",
    );
    assert!(
        err.contains("ignored: 1e400 is neither off nor auto"),
        "{err}"
    );
    let err = ok(
        &run(
            dir.path(),
            "cache",
            &["settings", "set", "console.tui", "off"],
        ),
        "settings set console.tui off",
    );
    assert!(err.contains("Set console.tui to \"off\""), "{err}");
    let applied = applied_theme(roles);
    assert_ne!(
        applied["roles"]["warning"],
        applied_theme("{}")["roles"]["warning"],
        "{applied}"
    );
    assert_eq!(
        applied,
        applied_theme(
            r##"{"settings": {"theme": {"roles": {"error": 1, "warning": "#ff0000"}}}}"##
        )
    );

    let dir = tempfile::tempdir().unwrap();
    let in_place = r##"{"settings": {"theme": {"extends": "aspect-light", "show_logo": true,
        "roles": {"warning": "#ff0000", "info": 1e400}}}}"##;
    repo(dir.path(), "", Some(in_place));
    let output = run(dir.path(), "cache", &["settings", "get", "theme.name"]);
    let err = ok(&output, "settings get theme.name");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"extends": "aspect-light", "show_logo": true,
            "roles": {"warning": "#ff0000", "info": "1e400"}})
    );
    assert!(err.contains("from the repository's"), "{err}");
    let output = run(dir.path(), "cache", &["settings", "get", "theme.show_logo"]);
    let err = ok(&output, "settings get theme.show_logo");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "true\n");
    assert!(err.contains("from your theme written in place"), "{err}");
    let applied = applied_theme(in_place);
    assert_eq!(applied["show_logo"], true, "{applied}");
    assert_eq!(applied["roles"]["warning"], "38;2;255;0;0", "{applied}");
    assert_eq!(
        applied,
        applied_theme(
            r##"{"settings": {"theme": {"extends": "aspect-light", "show_logo": true,
                "roles": {"warning": "#ff0000"}}}}"##
        )
    );

    let dir = tempfile::tempdir().unwrap();
    repo(
        dir.path(),
        "",
        Some(
            r#"{"settings": {"console": {"write_link_urls": "never"},
                "theme": {"roles": {"info": 1e400}}}, "other": -1E309}"#,
        ),
    );
    let user = user_file(dir.path());
    std::fs::create_dir_all(user.parent().unwrap()).unwrap();
    std::fs::write(
        &user,
        r#"{"settings": {"console": {"tui": "auto"},
            "theme": {"name": "mono", "appearance": "dark"}}, "telemetry": {"x": 1e400}}"#,
    )
    .unwrap();
    let repo_file = "the repository's .aspect/config.json";
    let user_said = |line: &str| vec![format!("{line} ~/.aspect/config.json.")];
    let repo_said = |line: &str| vec![format!("{line} {repo_file}.")];
    for (args, said) in [
        (
            &["unset", "console.tui"][..],
            vec![
                "Unset console.tui in ~/.aspect/config.json.".to_owned(),
                "It is now \"off\", from the default.".to_owned(),
            ],
        ),
        (
            &["unset", "console.tui"],
            user_said("console.tui is not set in"),
        ),
        (
            &["unset", "theme.appearance"],
            user_said("Unset theme.appearance in"),
        ),
        (&["unset", "theme"], user_said("Unset theme in")),
        (&["unset", "theme"], user_said("theme is not set in")),
        (
            &["unset", "--repo", "console.write_link_urls"],
            repo_said("Unset console.write_link_urls in"),
        ),
        (
            &["unset", "--repo", "console.write_link_urls"],
            repo_said("console.write_link_urls is not set in"),
        ),
        (&["unset", "--repo", "theme"], repo_said("Unset theme in")),
        (
            &["unset", "--repo", "theme"],
            repo_said("theme is not set in"),
        ),
    ] {
        let what = format!("settings {}", args.join(" "));
        let mut argv = vec!["settings"];
        argv.extend_from_slice(args);
        let err = ok(&run(dir.path(), "cache", &argv), &what);
        for line in said {
            assert!(err.contains(&line), "{what}: {line}\n{err}");
        }
    }
    let left = |path: &Path| {
        std::fs::read_to_string(path)
            .unwrap()
            .replace(char::is_whitespace, "")
    };
    assert_eq!(left(&user), r#"{"telemetry":{"x":1e400}}"#);
    assert_eq!(
        left(&dir.path().join(".aspect/config.json")),
        r#"{"other":-1E309}"#
    );
}

/// A key set to `null` is in the file, so `unset` removes it and says so.
#[test]
fn unset_removes_a_null_value() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    let user = user_file(dir.path());
    std::fs::create_dir_all(user.parent().unwrap()).unwrap();
    std::fs::write(&user, r#"{"settings": {"console": {"tui": null}}}"#).unwrap();
    let err = ok(
        &run(dir.path(), "cache", &["settings", "unset", "console.tui"]),
        "settings unset console.tui",
    );
    assert!(
        err.contains("Unset console.tui in ~/.aspect/config.json."),
        "{err}"
    );
    assert_eq!(read_json(&user), json!({}));
}

/// A `~/.aspect` linked to a repository's `.aspect` makes the repository's
/// file the user's own, which the readers read as the user's: `unset --repo`
/// says whether it removed the key from it all the same.
#[cfg(unix)]
#[test]
fn unset_repo_in_a_repository_the_users_folder_links_to() {
    let dir = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(work.join(".aspect")).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(work.join("MODULE.aspect"), "").unwrap();
    std::os::unix::fs::symlink(work.join(".aspect"), home.join(".aspect")).unwrap();
    let file = work.join(".aspect/config.json");
    std::fs::write(&file, r#"{"settings": {"console": {"tui": "auto"}}}"#).unwrap();
    for said in ["Unset console.tui in", "console.tui is not set in"] {
        let output = run_in(
            &work,
            &home,
            &dir.path().join("cache"),
            &["settings", "unset", "--repo", "console.tui"],
            &[],
        );
        let err = ok(&output, "settings unset --repo console.tui");
        assert!(
            err.contains(&format!("{said} the repository's .aspect/config.json.")),
            "{said}:\n{err}"
        );
    }
    assert_eq!(read_json(&file), json!({}));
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
        Some(r#"{"settings": {"tips": {"silence": ["kept", "x,y"]}}}"#),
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
        err.lines()
            .any(|l| l.starts_with("tips.silence ") && l.ends_with(" [\"kept\"]")),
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
        Some(r#"{"settings": {"tips": {"silence": ["from-repo"]}}}"#),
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
    assert_eq!(entry(&doc, "console.editor")["feature_enabled"], true);
    assert_eq!(
        silenced_in(&doc),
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

/// Writing to a file that is not JSON fails and writes nothing, the whole
/// reason said once: in the error, or in the warning it refers back to.
#[test]
fn a_write_into_a_broken_file_fails_with_the_parse_error() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
    for (text, said, brief) in [
        (
            "{",
            "failed to parse ~/.aspect/config.json",
            "is not valid JSON",
        ),
        (
            "[1]",
            "~/.aspect/config.json is not a JSON object; ignoring it",
            "is not a JSON object",
        ),
    ] {
        std::fs::write(user_file(dir.path()), text).unwrap();
        for args in [
            &["settings", "add", "tips.silence", "x"][..],
            &["settings", "set", "console.editor", "none"],
        ] {
            let output = run(dir.path(), "cache", args);
            let err = String::from_utf8_lossy(&output.stderr).into_owned();
            let error = refused(&output, &args.join(" "));
            assert_eq!(err.matches(said).count(), 1, "{text}: {err}");
            // The console's editor reader warned of the file at the task's
            // start, so the error refers back to it.
            assert_eq!(
                error,
                format!("ERROR: nothing written: ~/.aspect/config.json {brief}, as warned above"),
                "{text}"
            );
            assert_eq!(
                std::fs::read_to_string(user_file(dir.path())).unwrap(),
                text,
                "nothing written"
            );
        }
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
        .filter(|l| l.contains("WARNING") && l.contains("~/.aspect/config.json"))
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

/// `set console.editor none` from no `~/.aspect/config.json` at all makes
/// one with the setting under `"settings"`; a top-level copy is not read,
/// and is left as it is, every other key kept.
#[test]
fn set_writes_under_settings_and_leaves_the_top_level_alone() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    let user = user_file(dir.path());
    let err = ok(
        &run(
            dir.path(),
            "cache",
            &["settings", "set", "console.editor", "none"],
        ),
        "settings set",
    );
    assert!(
        err.contains("Set console.editor to \"none\" in ~/.aspect/config.json."),
        "{err}"
    );
    assert_eq!(
        read_json(&user),
        json!({"settings": {"console": {"editor": "none"}}})
    );

    std::fs::write(
        &user,
        r#"{"deployments": {"d": {"url": "https://x"}}, "editor": "zed", "settings": {"console": {"tui": "auto"}}}"#,
    )
    .unwrap();
    let doc = show_doc(dir.path(), &[], &[]);
    let editor = entry(&doc, "console.editor");
    assert_eq!(editor["value"], "auto", "the top level is not read");
    ok(
        &run(
            dir.path(),
            "cache",
            &["settings", "set", "console.editor", "cursor"],
        ),
        "settings set beside a top-level copy",
    );
    assert_eq!(
        read_json(&user),
        json!({
            "deployments": {"d": {"url": "https://x"}},
            "editor": "zed",
            "settings": {"console": {"tui": "auto", "editor": "cursor"}},
        })
    );
    let err = ok(
        &run(dir.path(), "cache", &["settings", "unset", "console.tui"]),
        "settings unset",
    );
    assert!(
        err.contains("It is now \"off\", from the default."),
        "{err}"
    );
    let err = ok(
        &run(dir.path(), "cache", &["settings", "unset", "console.tui"]),
        "settings unset again",
    );
    assert!(
        err.contains("console.tui is not set in ~/.aspect/config.json."),
        "{err}"
    );
}

/// A key under `"settings"` that no reader reads is warned about once a
/// run, after the command's own output starts, naming it as the file spells
/// it: a flat name with the setting it is now. Every setting is read from
/// the repository's file too. A top-level key is unsaid.
#[test]
fn a_key_no_reader_reads_is_warned_about_once() {
    let dir = tempfile::tempdir().unwrap();
    repo(
        dir.path(),
        "",
        Some(r#"{"settings": {"console": {"editor": "zed", "tui": "auto"}, "theme": "ansi"}}"#),
    );
    std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
    std::fs::write(
        user_file(dir.path()),
        r#"{"tui": "auto", "settings": {"editor": "zed", "appearance": "dark"}}"#,
    )
    .unwrap();
    let output = run(dir.path(), "cache", &["settings", "show", "--output=json"]);
    let err = ok(&output, "settings show");
    let doc: Value = serde_json::from_slice(&output.stdout).expect("stdout is the JSON alone");
    assert_eq!(
        entry(&doc, "console.editor")["value"],
        "zed",
        "the repository's"
    );
    assert_eq!(entry(&doc, "theme.appearance")["value"], "auto");
    assert_eq!(
        entry(&doc, "theme.name")["value"],
        "ansi",
        "the repository's"
    );
    assert_eq!(
        entry(&doc, "console.tui")["value"],
        "auto",
        "the repository's"
    );
    for said in [
        r#"~/.aspect/config.json "settings"."editor" is not a setting; did you mean "settings"."console"."editor"?"#,
        r#"~/.aspect/config.json "settings"."appearance" is not a setting; did you mean "settings"."theme"."appearance"?"#,
    ] {
        assert_eq!(err.matches(said).count(), 1, "{said}:\n{err}");
    }
    assert_eq!(
        err.matches("WARNING").count(),
        2,
        "these alone; a top-level key is unsaid:\n{err}"
    );
    // Piped, with colour off, before the task's own lines and its verdict.
    let at = |err: &str, what: &str| {
        err.find(what)
            .unwrap_or_else(|| panic!("no {what:?} in:\n{err}"))
    };
    let output = run(
        dir.path(),
        "cache",
        &["settings", "set", "console.tui", "auto"],
    );
    let err = ok(&output, "settings set");
    assert!(
        at(&err, "\"settings\".\"editor\" is not a setting") < at(&err, "Set console.tui"),
        "{err}"
    );
    let output = run(
        dir.path(),
        "cache",
        &["settings", "set", "console.tui", "aut"],
    );
    let err = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(output.status.code(), Some(1), "{err}");
    let warned = at(&err, "\"settings\".\"editor\" is not a setting");
    assert!(
        warned < at(&err, "ERROR:") && warned < at(&err, "Failed settings"),
        "{err}"
    );
}

/// `unset theme` over a `"theme"` no reader takes removes it, and says so.
#[test]
fn unset_theme_removes_a_theme_of_any_shape() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
    for theme in ["5", r#"{"foo": 1}"#] {
        std::fs::write(
            user_file(dir.path()),
            format!(r#"{{"settings": {{"theme": {theme}}}}}"#),
        )
        .unwrap();
        let err = ok(
            &run(dir.path(), "cache", &["settings", "unset", "theme"]),
            "settings unset theme",
        );
        assert!(
            err.contains("Unset theme in ~/.aspect/config.json."),
            "{theme}: {err}"
        );
        assert_eq!(read_json(&user_file(dir.path())), json!({}), "{theme}");
    }
}

/// An unknown key, an earlier build's name or a bad value is refused, with
/// a "did you mean" for a near miss, and writes nothing: one case per way
/// the command words it (`set`'s key, a value said with a question and one
/// without, `get`'s key, `add` to a setting that is no list). Which keys and
/// values each setting takes, and every message's words, are
/// `axl-runtime`'s `settings::tests`.
#[test]
fn a_bad_key_or_value_names_the_valid_ones_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    for (args, wanted) in [
        (
            &["settings", "set", "theme.color-depth", "256"][..],
            "unknown setting \"theme.color-depth\"; did you mean \"theme.color_depth\"?",
        ),
        (
            &["settings", "set", "console.tui", "aut"],
            "console.tui: \"aut\" is neither off nor auto; did you mean \"auto\"? Nothing \
             written.",
        ),
        (
            &["settings", "set", "theme.appearance", "dim"],
            "theme.appearance: \"dim\" is not auto, light or dark; nothing written",
        ),
        (
            &["settings", "add", "console.editor", "x"],
            "console.editor is not a list: set it with `aspect settings set console.editor <value>`",
        ),
        (
            &["settings", "get", "thme"],
            "unknown setting \"thme\"; did you mean \"theme\"?",
        ),
        (
            &["settings", "set", "tui", "auto"],
            "unknown setting \"tui\"; did you mean \"console.tui\"?",
        ),
    ] {
        let error = refused(&run(dir.path(), "cache", args), &args.join(" "));
        assert!(error.contains(wanted), "{}: {error}", args.join(" "));
    }
    assert!(!user_file(dir.path()).exists(), "nothing written");
}

/// `--repo` writes the repository's `.aspect/config.json` alone, under
/// `"settings"`, and says to commit it; for `console.editor` it takes no URL
/// template.
#[test]
fn repo_writes_the_repositorys_file_and_no_editor_template() {
    let dir = tempfile::tempdir().unwrap();
    repo(
        dir.path(),
        "",
        Some(r#"{"settings": {"console": {"editor": "zed"}}, "deployments": {}}"#),
    );
    let repo_file = dir.path().join(".aspect/config.json");
    let err = ok(
        &run(
            dir.path(),
            "cache",
            &["settings", "set", "--repo", "console.editor", "none"],
        ),
        "settings set --repo",
    );
    assert!(
        err.contains("Set console.editor to \"none\" in the repository's .aspect/config.json."),
        "{err}"
    );
    assert!(err.contains("to share it with everyone."), "{err}");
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
            "settings": {"console": {"editor": "none"}, "tips": {"silence": ["server-crash"]}},
            "deployments": {},
        })
    );
    assert!(!user_file(dir.path()).exists(), "the user's file untouched");
    let doc = show_doc(dir.path(), &[], &[]);
    assert_eq!(
        doc["repo_config_path"],
        repo_file.canonicalize().unwrap().to_str().unwrap()
    );
    let editor = entry(&doc, "console.editor");
    assert_eq!(editor["value"], "none");
    assert_eq!(editor["sources"][0]["source"], "repo_config");

    let before = std::fs::read_to_string(&repo_file).unwrap();
    // A refused value writes nothing.
    let args = [
        "settings",
        "set",
        "--repo",
        "console.editor",
        "myeditor://open?f={path}",
    ];
    let error = refused(&run(dir.path(), "cache", &args), &args.join(" "));
    assert!(
        error.contains("a URL template belongs in your own ~/.aspect/config.json"),
        "{error}"
    );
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
            &["settings", "unset", "--repo", "console.editor"],
        ),
        "settings unset --repo",
    );
    assert!(
        err.contains("Unset console.editor in the repository's .aspect/config.json."),
        "{err}"
    );
    assert_eq!(
        read_json(&repo_file),
        json!({"settings": {"tips": {"silence": ["server-crash"]}}, "deployments": {}})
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
            &["settings", "set", "--repo", "console.editor", "none"],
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
        r#"{"settings": {"console": {"editor": "myeditor://open?f={path}"}}}"#,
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
    let editor = entry(&doc, "console.editor");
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
        &["settings", "set", "--repo", "console.editor", "none"][..],
        &["settings", "add", "--repo", "tips.silence", "x"],
        &["settings", "path", "--repo"],
    ] {
        let output = run_in(&cwd, &home, &dir.path().join("cache"), args, &[]);
        let error = refused(&output, &args.join(" "));
        assert!(
            error.contains("is not inside one") && error.contains("or drop --repo"),
            "{}: {error}",
            args.join(" ")
        );
    }
    assert!(!cwd.join(".aspect").exists(), "nothing written");
    let output = run_in(
        &cwd,
        &home,
        &dir.path().join("cache"),
        &["settings", "set", "console.editor", "none"],
        &[],
    );
    ok(&output, "the user's file needs no repository");
}

/// The home directory is never the repository: with the launcher's
/// `~/.aspect/version.axl` there, from a plain folder under home, from home
/// itself, and with a Bazel workspace file in home that makes it a root,
/// `--repo` refuses and the user's file is left alone, and `show` reads it
/// as the user's alone.
#[test]
fn repo_never_names_the_home_directorys_file() {
    let dir = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let home = dir.path().join("home");
    let plain = home.join("plain/sub");
    std::fs::create_dir_all(&plain).unwrap();
    std::fs::create_dir_all(home.join(".aspect")).unwrap();
    std::fs::write(home.join(".aspect/version.axl"), "version(\"1.0.0\")\n").unwrap();
    let mine = r#"{"settings": {"tips": {"silence": ["mine"]}}}"#;
    let user = home.join(".aspect/config.json");
    std::fs::write(&user, mine).unwrap();
    let cache = dir.path().join("cache");
    for (cwd, bazel_root, says) in [
        (&plain, false, "is not inside one"),
        (&home, false, "is not inside one"),
        (&plain, true, "is the home directory"),
        (&home, true, "is the home directory"),
    ] {
        let module = home.join("MODULE.bazel");
        if bazel_root {
            std::fs::write(&module, "").unwrap();
        } else if module.exists() {
            std::fs::remove_file(&module).unwrap();
        }
        let what = format!(
            "from {} with a home MODULE.bazel {bazel_root}",
            cwd.display()
        );
        for args in [
            &["settings", "set", "--repo", "theme", "mono"][..],
            &["settings", "add", "--repo", "tips.silence", "x"],
            &["settings", "path", "--repo"],
        ] {
            let output = run_in(cwd, &home, &cache, args, &[]);
            let error = refused(&output, &format!("{} {what}", args.join(" ")));
            assert!(
                error.contains(says) && error.contains("or drop --repo"),
                "{} {what}: {error}",
                args.join(" ")
            );
        }
        assert_eq!(std::fs::read_to_string(&user).unwrap(), mine, "{what}");
        let output = run_in(
            cwd,
            &home,
            &cache,
            &["settings", "show", "--output=json"],
            &[],
        );
        ok(&output, &what);
        let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
        let repo = doc["repo_config_path"]
            .as_str()
            .map(std::path::PathBuf::from);
        assert!(
            repo.is_none_or(|repo| !repo.starts_with(home.join(".aspect"))
                && !repo.starts_with(home.canonicalize().unwrap().join(".aspect"))),
            "{what}: {}",
            doc["repo_config_path"]
        );
        let silence = entry(&doc, "tips.silence");
        assert_eq!(silence["value"], json!(["mine"]), "{what}");
        let kinds: Vec<&str> = silence["sources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["source"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["user_config"], "{what}");
    }
}

/// Under a `$HOME` set elsewhere, an account's home (the one
/// `ASPECT_TEST_ACCOUNT_HOME` adds), with the launcher's `.aspect/version.axl`,
/// is no repository: no reader reads its `config.json`, neither `show` nor a
/// run's warnings, `--repo` refuses as outside a repository, and `show`
/// names it, with or without one, from neither the home itself, which is
/// then the fallback root, nor a folder under it, which is its own.
#[test]
fn the_account_homes_file_is_never_the_repositorys() {
    let dir = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let home = dir.path().join("home");
    let account = dir.path().join("account");
    let sub = account.join("plain/sub");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(account.join(".aspect")).unwrap();
    std::fs::write(account.join(".aspect/version.axl"), "version(\"1.0.0\")\n").unwrap();
    let theirs = r#"{"settings": {"theme": "mono", "tips": {"silence": ["theirs"]}, "bogus": 1}}"#;
    let file = account.join(".aspect/config.json");
    let account_var = account.to_str().unwrap();
    let env = [("ASPECT_TEST_ACCOUNT_HOME", account_var)];
    let cache = dir.path().join("cache");
    let show = |cwd: &Path| {
        let output = run_in(
            cwd,
            &home,
            &cache,
            &["settings", "show", "--output=json"],
            &env,
        );
        let err = ok(&output, "settings show");
        let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
        (err, doc)
    };
    // The folder's own file, where the folder is the root.
    let named = |cwd: &Path| match cwd == account {
        true => Value::Null,
        false => Value::String(
            std::fs::canonicalize(cwd)
                .unwrap()
                .join(".aspect/config.json")
                .display()
                .to_string(),
        ),
    };
    for cwd in [&account, &sub] {
        std::fs::write(&file, theirs).unwrap();
        let (err, doc) = show(cwd);
        assert!(
            !err.contains("bogus"),
            "{cwd:?}: the account's file is not read:\n{err}"
        );
        assert_eq!(doc["repo_config_path"], named(cwd), "{cwd:?}: {doc}");
        for key in ["theme.name", "tips.silence"] {
            let sources: Vec<&str> = entry(&doc, key)["sources"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["source"].as_str().unwrap())
                .collect();
            assert!(!sources.contains(&"repo_config"), "{key}: {sources:?}");
        }
        let output = run_in(cwd, &home, &cache, &["version"], &env);
        let err = ok(&output, "version");
        assert!(
            !err.contains("bogus"),
            "{cwd:?}: a run reads no repository file:\n{err}"
        );
        let output = run_in(cwd, &home, &cache, &["settings", "path", "--repo"], &env);
        let error = refused(&output, "path --repo");
        assert!(error.contains("is not inside one"), "{cwd:?}: {error}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), theirs);
        std::fs::remove_file(&file).unwrap();
        let (_, doc) = show(cwd);
        assert_eq!(
            doc["repo_config_path"],
            named(cwd),
            "{cwd:?}: the account's home names no file, with none there: {doc}"
        );
    }
}

/// A repository whose `.aspect` is a symbolic link to `~/.aspect` has the
/// user's file as its own: `show` reads it once, as the user's, and names no
/// repository's file, whether or not the file exists yet.
#[cfg(unix)]
#[test]
fn a_repository_linked_to_the_users_file_reads_it_once() {
    for exists in [true, false] {
        let dir = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
        let home = dir.path().join("home");
        let work = dir.path().join("work");
        std::fs::create_dir_all(home.join(".aspect")).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("MODULE.aspect"), "").unwrap();
        std::os::unix::fs::symlink(home.join(".aspect"), work.join(".aspect")).unwrap();
        if exists {
            std::fs::write(
                home.join(".aspect/config.json"),
                r#"{"settings": {"tips": {"silence": ["mine"]}}}"#,
            )
            .unwrap();
        }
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
            Value::Null,
            "exists {exists}: {doc}"
        );
        if exists {
            let kinds: Vec<&str> = entry(&doc, "tips.silence")["sources"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["source"].as_str().unwrap())
                .collect();
            assert_eq!(kinds, ["user_config"]);
        }
    }
}

/// `show` gives each setting's value and every source that sets it, highest
/// first: a flag, the environment, the `config.json` files, a `config.axl`
/// and the default.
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
        Some(r#"{"settings": {"console": {"editor": "idea"}}}"#),
    );
    std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
    std::fs::write(
        user_file(dir.path()),
        r#"{"settings": {"console": {"editor": "cursor"}}}"#,
    )
    .unwrap();
    let env = [("ASPECT_FILE_HYPERLINK_FORMAT", "vscode")];
    let doc = show_doc(dir.path(), &[], &env);
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(
        doc["user_config_path"],
        user_file(dir.path()).to_str().unwrap()
    );
    let editor = entry(&doc, "console.editor");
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
    assert!(editor["sources"][1].get("top_level").is_none(), "{editor}");
    assert_eq!(
        editor["sources"][3]["name"],
        "ctx.features[Console].args.file_hyperlink_format"
    );
    let appearance = entry(&doc, "theme.appearance");
    assert_eq!(appearance["value"], "light");
    assert_eq!(appearance["sources"][0]["source"], "config_axl");

    let output = run_env(
        dir.path(),
        "cache",
        &["settings", "show", "--console:file-hyperlink-format=none"],
        &env,
    );
    let err = ok(&output, "settings show with the flag");
    let shown = err
        .lines()
        .skip_while(|l| !l.starts_with("console.editor "))
        .take(2)
        .collect::<Vec<_>>();
    assert!(
        shown.len() == 2
            && shown[0].ends_with(" \"none\"")
            && shown[1].starts_with("  takes auto, none, an editor's name (vscode,"),
        "the value, then what it takes:\n{err}"
    );
    assert!(
        squeezed(&err).contains("\n flag \"none\""),
        "the flag first:\n{err}"
    );
    assert!(err.contains("  your ~/.aspect/config.json\n"), "{err}");
    assert!(output.stdout.is_empty(), "text goes to stderr");

    let output = run_env(
        dir.path(),
        "cache",
        &["settings", "get", "console.editor"],
        &env,
    );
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

/// `console.write_link_urls` set with `--repo` goes in the repository's
/// file, and neither file warns that it is no setting; `show` lists every
/// source, highest first, as `console.editor`'s: the flag, the environment,
/// both files, a `config.axl` and the default. The value's rules and words
/// are `axl-runtime`'s `settings::tests`.
#[test]
fn write_link_urls_set_with_repo_and_shown_from_every_source() {
    let dir = tempfile::tempdir().unwrap();
    let config = r#"
load("@aspect//feature/console.axl", "Console")

def config(ctx):
    ctx.features[Console].args.write_link_urls = "never"
"#;
    repo(dir.path(), config, None);
    let repo_file = dir.path().join(".aspect/config.json");
    let err = ok(
        &run(
            dir.path(),
            "cache",
            &[
                "settings",
                "set",
                "--repo",
                "console.write_link_urls",
                "never",
            ],
        ),
        "settings set --repo console.write_link_urls",
    );
    assert!(
        err.contains(
            "Set console.write_link_urls to \"never\" in the repository's .aspect/config.json."
        ),
        "{err}"
    );
    assert_eq!(
        read_json(&repo_file),
        json!({"settings": {"console": {"write_link_urls": "never"}}})
    );

    std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
    std::fs::write(
        user_file(dir.path()),
        r#"{"settings": {"console": {"write_link_urls": "auto"}}}"#,
    )
    .unwrap();
    let output = run_env(
        dir.path(),
        "cache",
        &[
            "settings",
            "show",
            "--output=json",
            "--console:write-link-urls=never",
        ],
        &[("ASPECT_WRITE_LINK_URLS", "auto")],
    );
    // Both files hold it, and neither warns that it is no setting.
    let err = ok(&output, "settings show");
    assert!(!err.contains("WARNING"), "{err}");
    let doc: Value = serde_json::from_slice(&output.stdout).unwrap();
    let urls = entry(&doc, "console.write_link_urls");
    assert_eq!(urls["value"], "never");
    assert_eq!(
        urls["accepts"],
        "auto (each link's URL is written beside it in Terminal.app) or never"
    );
    let sources: Vec<(&str, &str)> = urls["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| (s["source"].as_str().unwrap(), s["value"].as_str().unwrap()))
        .collect();
    assert_eq!(
        sources,
        [
            ("flag", "never"),
            ("env", "auto"),
            ("user_config", "auto"),
            ("repo_config", "never"),
            ("config_axl", "never"),
            ("default", "auto"),
        ]
    );
    assert_eq!(urls["sources"][0]["name"], "--console:write-link-urls");
    assert_eq!(urls["sources"][1]["name"], "ASPECT_WRITE_LINK_URLS");
    assert_eq!(
        urls["sources"][4]["name"],
        "ctx.features[Console].args.write_link_urls"
    );
}

/// `set theme` and `unset theme` say what they did and what the theme is
/// now; `get` of a theme field prints it; `unset` of the last field but the
/// name says so and leaves the string shorthand. How each write shapes the
/// theme (the shorthand, an object kept, a theme written in place refused)
/// is `axl-runtime`'s `settings::tests`.
#[test]
fn set_and_unset_theme_keep_the_shorthand_and_the_object() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    let user = user_file(dir.path());
    std::fs::create_dir_all(user.parent().unwrap()).unwrap();
    std::fs::write(
        &user,
        r#"{"settings": {"theme": {"name": "ansi", "roles": {"error": 160}}}}"#,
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
    assert_eq!(read_json(&user), json!({}), "the whole theme");
    let err = ok(
        &run(dir.path(), "cache", &["settings", "unset", "theme"]),
        "settings unset theme again",
    );
    assert!(
        err.contains("theme is not set in ~/.aspect/config.json."),
        "{err}"
    );

    std::fs::write(
        &user,
        r#"{"settings": {"theme": {"name": "mono", "appearance": "dark"}}}"#,
    )
    .unwrap();
    let output = run(
        dir.path(),
        "cache",
        &["settings", "get", "theme.appearance"],
    );
    ok(&output, "settings get theme.appearance");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "dark\n");
    let err = ok(
        &run(
            dir.path(),
            "cache",
            &["settings", "unset", "theme.appearance"],
        ),
        "settings unset theme.appearance",
    );
    assert!(
        err.contains("Unset theme.appearance in ~/.aspect/config.json."),
        "{err}"
    );
    assert_eq!(
        read_json(&user),
        json!({"settings": {"theme": "mono"}}),
        "collapsed"
    );
}

/// `theme.show_icons` and `theme.show_logo` are each set, got and unset as
/// a field of the theme, a boolean in the file, the theme's own once unset;
/// `theme.icons` is refused, writing nothing (its words are `axl-runtime`'s
/// `settings::tests`).
#[test]
fn show_icons_is_set_got_and_unset() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    let user = user_file(dir.path());
    for field in ["show_icons", "show_logo"] {
        let name = format!("theme.{field}");
        let err = ok(
            &run(dir.path(), "cache", &["settings", "set", &name, "true"]),
            &format!("settings set {name}"),
        );
        assert!(
            err.contains(&format!("Set {name} to true in ~/.aspect/config.json.")),
            "{err}"
        );
        assert_eq!(
            read_json(&user),
            json!({"settings": {"theme": {field: true}}})
        );
        let output = run(dir.path(), "cache", &["settings", "get", &name]);
        ok(&output, &format!("settings get {name}"));
        assert_eq!(String::from_utf8_lossy(&output.stdout), "true\n");
        let err = ok(
            &run(dir.path(), "cache", &["settings", "unset", &name]),
            &format!("settings unset {name}"),
        );
        assert!(
            err.contains("It is now false, from the aspect theme's own."),
            "{err}"
        );
        assert_eq!(read_json(&user), json!({}));
    }
    let error = refused(
        &run(
            dir.path(),
            "cache",
            &["settings", "set", "theme.icons.lint", "x"],
        ),
        "settings set theme.icons.lint",
    );
    assert!(
        error.contains("is part of a theme, not a setting"),
        "{error}"
    );
    assert_eq!(read_json(&user), json!({}), "nothing written");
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
        r#"{"settings": {"console": {"editor": "zed"}}}"#,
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
    assert_eq!(entry(&doc, "console.editor")["value"], "zed");
    assert!(
        entry(&doc, "console.tui")["accepts"]
            .as_str()
            .unwrap()
            .contains("off or auto"),
        "{doc}"
    );
    assert!(
        entry(&doc, "theme.name")["accepts"]
            .as_str()
            .unwrap()
            .contains("mono, christmas,"),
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
        &["settings", "set", "--repo", "console.editor", "none"],
    );
    std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = ok(&output, "settings set --repo with a read-only home");
    assert!(err.contains("was written without a lock"), "{err}");
    assert_eq!(
        read_json(&dir.path().join(".aspect/config.json")),
        json!({"settings": {"console": {"editor": "none"}}})
    );
}

/// A run reads each `config.json` once, however many of its readers ask
/// (the console's editor, the TUI's mode, the theme with colour forced, the
/// tips, `show`'s every setting): `ASPECT_DEBUG` says each snapshot read
/// from disk.
#[test]
fn a_run_reads_each_config_json_once() {
    let dir = tempfile::tempdir().unwrap();
    repo(
        dir.path(),
        "",
        Some(r#"{"settings": {"console": {"editor": "zed"}}}"#),
    );
    std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
    std::fs::write(
        user_file(dir.path()),
        r#"{"settings": {"console": {"editor": "zed", "tui": "off"}, "theme": "ansi",
            "tips": {"silence": ["a"]}}}"#,
    )
    .unwrap();
    for args in [&["settings", "show"][..], &["settings", "get", "theme"]] {
        let output = run_env(
            dir.path(),
            "cache",
            args,
            &[
                ("ASPECT_DEBUG", "1"),
                ("CLICOLOR_FORCE", "1"),
                ("TERM", "xterm-256color"),
            ],
        );
        let err = ok(&output, &args.join(" "));
        assert_eq!(
            err.matches("config.json: read ~/.aspect/config.json")
                .count(),
            1,
            "{args:?}, the user's file once:\n{err}"
        );
        assert_eq!(
            err.matches("config.json: read ").count(),
            2,
            "{args:?}, the repository's once too:\n{err}"
        );
    }
}

/// An object setting's value is its sources' merged as the theme merges
/// them: `theme.roles`' `dark` role by role across sources. `show` counts
/// names, in each source's row too; a valid `auto` depth defers, not
/// ignored; and an object no source sets is `(none)`, `get` saying so.
#[test]
fn show_merges_objects_as_the_theme_does() {
    let dir = tempfile::tempdir().unwrap();
    repo(
        dir.path(),
        r#"
def config(ctx):
    ctx.theme.roles({"accent": 1}, appearance = "dark")
"#,
        None,
    );
    std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
    std::fs::write(
        user_file(dir.path()),
        r#"{"settings": {"theme": {"color_depth": "auto", "roles": {"dark": {"error": 2}, "info": 3}}}}"#,
    )
    .unwrap();
    let doc = show_doc(dir.path(), &[], &[("TERM", "xterm-256color")]);
    let roles = entry(&doc, "theme.roles");
    assert_eq!(roles["kind"], "object");
    assert_eq!(
        roles["value"],
        json!({"dark": {"accent": 1, "error": 2}, "info": 3}),
        "{roles}"
    );
    assert_eq!(entry(&doc, "themes")["value"], json!({}));
    let depth = entry(&doc, "theme.color_depth");
    assert_eq!(depth["sources"][0]["defers"], "the terminal decides");
    assert!(depth["sources"][0].get("ignored").is_none(), "{depth}");
    let err = ok(
        &run_env(
            dir.path(),
            "cache",
            &["settings", "show"],
            &[("TERM", "xterm-256color")],
        ),
        "settings show",
    );
    for said in [
        "theme.roles 3 overrides: accent (dark), error (dark), info",
        "user_config 2 overrides: error (dark), info",
        "your ~/.aspect/config.json; auto: the terminal decides",
        "themes (none)",
    ] {
        assert!(squeezed(&err).contains(said), "{said}:\n{err}");
    }
    let output = run(dir.path(), "cache", &["settings", "get", "themes"]);
    let err = ok(&output, "settings get themes");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "{}\n");
    assert!(err.contains("not set anywhere"), "{err}");
}

/// A file of a shape its readers refuse is one warning, with colour forced,
/// however many readers meet it (the theme's and `show`'s). `add` to a list
/// of the wrong shape is `a_writer_says_its_files_shape_once_in_every_mode`.
#[test]
fn a_bad_shape_is_said_once() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
    let colour = [("CLICOLOR_FORCE", "1"), ("TERM", "xterm-256color")];
    for (text, said) in [
        (
            r#"{"settings": {"theme": 5}}"#,
            r#""settings"."theme" is 5, not a theme name, a family name or an object; ignoring it"#,
        ),
        (
            r#"{"settings": {"console": 1}}"#,
            r#""settings"."console" is 1, not an object; ignoring it"#,
        ),
        (
            r#"{"settings": 3}"#,
            r#""settings" is 3, not an object; ignoring it"#,
        ),
    ] {
        std::fs::write(user_file(dir.path()), text).unwrap();
        let err = ok(
            &run_env(dir.path(), "cache", &["settings", "show"], &colour),
            "settings show",
        );
        assert_eq!(err.matches(said).count(), 1, "{text}:\n{err}");
    }
}

/// A `config.axl` that turns the Tips feature off.
const TIPS_OFF: &str = r#"
load("@aspect//feature/tips.axl", "Tips")

def config(ctx):
    ctx.features[Tips].enabled = False
"#;

/// Colour forced on a terminal that takes 256 colours.
const COLOUR_FORCED: &[(&str, &str)] = &[("CLICOLOR_FORCE", "1"), ("TERM", "xterm-256color")];

/// A CI run with colour forced.
const ON_CI: &[(&str, &str)] = &[("CI", "true"), ("CLICOLOR_FORCE", "1")];

/// A user's file whose `tips.silence` is no list.
const SILENCE_X: &str = r#"{"settings": {"tips": {"silence": "x"}}}"#;
/// What is said in full of [`SILENCE_X`]'s list, the value named.
const NOT_TIPS: &str = r#""settings"."tips"."silence" is "x", not a list of tip ids"#;
/// What an error that refers back to the warning says of it, briefly.
const NOT_TIPS_BRIEF: &str = r#""settings"."tips"."silence" is not a list of tip ids"#;

/// The exit code and stderr of `aspect <args>` with `env`, in a repository
/// in `dir` with `config_axl`, `user_json` as the user's file and, when
/// given, `repo_json` as the repository's.
fn writer_run(
    dir: &Path,
    env: &[(&str, &str)],
    config_axl: &str,
    user_json: &str,
    repo_json: Option<&str>,
    args: &[&str],
) -> (Option<i32>, String) {
    std::fs::create_dir_all(dir.join("home/.aspect")).unwrap();
    std::fs::write(user_file(dir), user_json).unwrap();
    let _ = std::fs::remove_file(dir.join(".aspect/config.json"));
    repo(dir, config_axl, repo_json);
    let output = run_env(dir, "cache", args, env);
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// How many of `err`'s lines hold `what`.
fn lines_with(err: &str, what: &str) -> usize {
    err.lines().filter(|l| l.contains(what)).count()
}

/// A writer stopped by its own file's shape says `said` once in full and
/// errs once: with `back`, after one warning that the error refers back to
/// (`brief`, as warned above); without, with neither.
fn says_its_shape_once(err: &str, said: &str, brief: &str, back: bool, what: &str) {
    assert_eq!(
        lines_with(err, said),
        1,
        "{what}, said once in full:\n{err}"
    );
    assert_eq!(lines_with(err, "ERROR"), 1, "{what}:\n{err}");
    if back {
        assert_eq!(lines_with(err, "WARNING"), 1, "{what}:\n{err}");
        let refer = format!("nothing written: ~/.aspect/config.json {brief}, as warned above");
        assert_eq!(lines_with(err, &refer), 1, "{what}:\n{err}");
        // The error is the line that refers back, after the warning.
        let lines: Vec<&str> = err.lines().collect();
        let at = |text: &str| lines.iter().position(|l| l.contains(text));
        let referred = at(&refer).unwrap();
        assert!(
            lines[referred].contains("ERROR"),
            "{what}, the error refers back:\n{err}"
        );
        assert!(
            at("WARNING").unwrap() < referred,
            "{what}, the warning first:\n{err}"
        );
    } else {
        assert!(!err.contains("WARNING"), "{what}:\n{err}");
        assert!(!err.contains("as warned above"), "{what}:\n{err}");
    }
}

/// A write that fails on its value says that, once, and the file's shape
/// still shows, once.
fn says_its_value_and_shape(err: &str, shape: &str, what: &str) {
    assert_eq!(lines_with(err, shape), 1, "{what}, the shape:\n{err}");
    assert_eq!(lines_with(err, "ERROR"), 1, "{what}, the value:\n{err}");
}

/// A writer whose own file's shape stops it says so once in full: in its
/// error, or in a warning before it that the error refers back to; never
/// twice, never lost. In every mode (piped, colour forced, on CI, each with
/// the Tips feature on and off), one case of each way: a shape a reader
/// warned of at the task's start (`add`'s own sources), referred back to;
/// the theme's, warned of as the theme resolves with colour on or off and
/// referred back to (Tips on alone, as the Tips feature never reads the
/// theme); and a write that fails on its value, with the shape's warning
/// still shown.
#[test]
fn a_writer_says_its_files_shape_once_in_every_mode() {
    for env in [&[][..], COLOUR_FORCED, ON_CI] {
        for config_axl in ["", TIPS_OFF] {
            let dir = tempfile::tempdir().unwrap();
            let what = format!("{env:?} {config_axl:?}");
            let case = |user_json: &str, args: &[&str]| {
                writer_run(dir.path(), env, config_axl, user_json, None, args)
            };
            let (code, err) = case(SILENCE_X, &["settings", "add", "tips.silence", "a"]);
            assert_eq!(code, Some(1), "{what} add:\n{err}");
            let full = format!("~/.aspect/config.json {NOT_TIPS}");
            says_its_shape_once(&err, &full, NOT_TIPS_BRIEF, true, &format!("{what} add"));
            if config_axl.is_empty() {
                let (_, err) = case(
                    r#"{"settings": {"theme": 5}}"#,
                    &["settings", "set", "theme.appearance", "dark"],
                );
                says_its_shape_once(
                    &err,
                    r#""settings"."theme" is 5, not a theme name, a family name or an object"#,
                    r#""settings"."theme" is not a theme name, a family name or an object"#,
                    true,
                    &format!("{what} the theme"),
                );
            }
            let (_, err) = case(
                r#"{"settings": 3}"#,
                &["settings", "set", "console.tui", "bogus"],
            );
            says_its_value_and_shape(
                &err,
                r#""settings" is 3, not an object"#,
                &format!("{what} a bad value"),
            );
        }
    }
}

/// The other cases, piped with the Tips feature on: each verb a shape
/// stops, referred back to; the other writes that fail on their value; and
/// another file's shape, another part of this one's and a bad entry, each
/// said once. The last, the console's and the theme's shapes together,
/// piped and with colour forced, each said once and referred back to.
#[test]
fn a_writer_says_each_shape_once() {
    let dir = tempfile::tempdir().unwrap();
    let case = |user_json: &str, repo_json: Option<&str>, args: &[&str]| {
        writer_run(dir.path(), &[], "", user_json, repo_json, args).1
    };
    let settings = r#""settings" is not an object"#;
    let console = r#""settings"."console" is not an object"#;
    for (user_json, args, said, brief) in [
        (
            SILENCE_X,
            &["settings", "remove", "tips.silence", "a"][..],
            NOT_TIPS,
            NOT_TIPS_BRIEF,
        ),
        (
            r#"{"settings": 3}"#,
            &["settings", "set", "console.tui", "auto"],
            r#""settings" is 3, not an object"#,
            settings,
        ),
        (
            r#"{"settings": 3}"#,
            &["settings", "unset", "console.tui"],
            r#""settings" is 3, not an object"#,
            settings,
        ),
        (
            r#"{"settings": {"console": 1}}"#,
            &["settings", "set", "console.tui", "auto"],
            r#""settings"."console" is 1, not an object"#,
            console,
        ),
        (
            r#"{"settings": {"console": 1}}"#,
            &["settings", "unset", "console.editor"],
            r#""settings"."console" is 1, not an object"#,
            console,
        ),
    ] {
        let err = case(user_json, None, args);
        says_its_shape_once(&err, said, brief, true, &format!("{args:?}"));
    }
    for (user_json, args, shape) in [
        (
            r#"{"settings": {"tips": 3}}"#,
            &["settings", "add", "tips.silence", "bad id!"][..],
            r#""settings"."tips" is 3, not an object"#,
        ),
        (
            r#"{"settings": {"console": {"editor": 5}}}"#,
            &["settings", "set", "console.editor", "vscod"],
            r#""settings"."console"."editor" is 5, not a string"#,
        ),
    ] {
        let err = case(user_json, None, args);
        says_its_value_and_shape(&err, shape, &format!("{args:?}"));
    }
    // Another file's shape, another part of the file, a bad entry.
    let err = case(
        SILENCE_X,
        None,
        &["settings", "add", "--repo", "tips.silence", "b"],
    );
    assert_eq!(lines_with(&err, NOT_TIPS), 1, "{err}");
    let err = case(
        "{}",
        Some(SILENCE_X),
        &["settings", "add", "tips.silence", "a"],
    );
    assert_eq!(lines_with(&err, NOT_TIPS), 1, "{err}");
    let err = case(
        r#"{"settings": {"tips": {"silence": [1, "a"]}}}"#,
        None,
        &["settings", "add", "tips.silence", "b"],
    );
    assert_eq!(lines_with(&err, "1 is not a tip id"), 1, "{err}");
    for env in [&[][..], COLOUR_FORCED] {
        let (_, err) = writer_run(
            dir.path(),
            env,
            "",
            r#"{"settings": {"console": 1, "theme": 5}}"#,
            None,
            &["settings", "set", "theme.appearance", "dark"],
        );
        let what = format!("{env:?}");
        assert_eq!(
            lines_with(&err, r#""settings"."console" is 1"#),
            1,
            "{what}: {err}"
        );
        assert_eq!(
            lines_with(&err, r#""settings"."theme" is 5"#),
            1,
            "{what}: {err}"
        );
        assert!(err.contains("as warned above"), "{what}: {err}");
    }
}

/// `unset` of a file that cannot be read says so and writes nothing, no
/// traceback, with or without `--repo`, a field or the whole theme:
/// write-only, the error refers back to the warning that said it cannot be
/// read; with no permission at all, it is refused as read-only.
#[cfg(unix)]
#[test]
fn unset_of_an_unreadable_file_says_why() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let json = r#"{"settings": {"console": {"editor": "zed"}}}"#;
    repo(dir.path(), "", Some(json));
    std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
    let user = user_file(dir.path());
    std::fs::write(&user, json).unwrap();
    let repo_file = dir.path().join(".aspect/config.json");
    // As the CLI finds it, through the temp dir's links (`/private/var` on
    // macOS for `/var`).
    let repo_shown = repo_file.canonicalize().unwrap().display().to_string();
    let mode = |m: u32| {
        for file in [&user, &repo_file] {
            std::fs::set_permissions(file, std::fs::Permissions::from_mode(m)).unwrap();
        }
    };
    mode(0o200);
    if std::fs::read_to_string(&user).is_ok() {
        // As root every file reads; there is nothing to show.
        mode(0o600);
        return;
    }
    for (args, shown) in [
        (
            &["settings", "unset", "console.editor"][..],
            "~/.aspect/config.json",
        ),
        (
            &["settings", "unset", "--repo", "console.editor"],
            repo_shown.as_str(),
        ),
        (&["settings", "unset", "theme"], "~/.aspect/config.json"),
    ] {
        let output = run(dir.path(), "cache", args);
        let err = String::from_utf8_lossy(&output.stderr).into_owned();
        assert_eq!(output.status.code(), Some(1), "{args:?}:\n{err}");
        assert!(!err.contains("Traceback"), "{args:?}:\n{err}");
        assert!(
            err.contains(&format!(
                "ERROR: nothing written: {shown} cannot be read, as warned above"
            )),
            "{args:?}:\n{err}"
        );
    }
    mode(0o000);
    let output = run(
        dir.path(),
        "cache",
        &["settings", "unset", "console.editor"],
    );
    let err = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!err.contains("Traceback"), "{err}");
    assert!(
        err.contains("ERROR: ~/.aspect/config.json is read-only; nothing written"),
        "{err}"
    );
    mode(0o600);
}

/// On Christmas Day `show` reports the theme the run uses: with nothing
/// naming a theme the `christmas` family and its own `show_icons`, and with
/// one named, that one.
#[test]
fn show_on_christmas_day_reports_the_christmas_default() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    let christmas = ("ASPECT_TEST_TODAY", "12-25");
    let doc = show_doc(dir.path(), &[], &[christmas]);
    let name = entry(&doc, "theme.name");
    assert_eq!(name["value"], "christmas", "{name}");
    assert_eq!(
        name["sources"],
        json!([{"source": "default", "value": "christmas"}])
    );
    let icons = entry(&doc, "theme.show_icons");
    assert_eq!(icons["value"], true, "{icons}");
    assert_eq!(icons["sources"][0]["name"], "christmas", "{icons}");
    let doc = show_doc(dir.path(), &[], &[christmas, ("ASPECT_THEME", "aspect")]);
    assert_eq!(entry(&doc, "theme.name")["value"], "aspect");
    assert_eq!(entry(&doc, "theme.show_icons")["value"], false);
    let doc = show_doc(dir.path(), &[], &[]);
    assert_eq!(
        entry(&doc, "theme.name")["value"],
        "aspect",
        "not Christmas Day"
    );
}

/// `--repo` writes every setting to the repository's file, the ones each
/// person once kept alone included; `show` lists each from it with its
/// path; and each person's own file wins over it.
#[test]
fn repo_writes_every_setting_and_the_users_file_wins() {
    let dir = tempfile::tempdir().unwrap();
    repo(dir.path(), "", None);
    let repo_file = dir.path().join(".aspect/config.json");
    // (key as typed, value, the user's value, the key `show` lists)
    let writes = [
        ("console.tui", "auto", "off", "console.tui"),
        ("theme", "colorblind", "ansi", "theme.name"),
        ("theme.appearance", "light", "dark", "theme.appearance"),
        ("theme.bazel_colors", "bazel", "theme", "theme.bazel_colors"),
        ("theme.show_icons", "true", "false", "theme.show_icons"),
        ("theme.show_logo", "true", "false", "theme.show_logo"),
        ("theme.color_depth", "16", "256", "theme.color_depth"),
    ];
    for (key, value, _, _) in writes {
        let err = ok(
            &run(
                dir.path(),
                "cache",
                &["settings", "set", "--repo", key, value],
            ),
            &format!("settings set --repo {key} {value}"),
        );
        assert!(
            err.contains("in the repository's .aspect/config.json."),
            "{key}: {err}"
        );
    }
    assert!(!user_file(dir.path()).exists(), "the user's file untouched");
    assert_eq!(
        read_json(&repo_file),
        json!({"settings": {
            "console": {"tui": "auto"},
            "theme": {"name": "colorblind", "appearance": "light", "bazel_colors": "bazel",
                      "show_icons": true, "show_logo": true, "color_depth": 16},
        }})
    );
    let shown = repo_file.canonicalize().unwrap();
    // A terminal that takes colour, so no environment variable turns the
    // depth off above the files.
    let term = [("TERM", "xterm-256color")];
    let doc = show_doc(dir.path(), &[], &term);
    for (_, value, _, shows) in writes {
        let e = entry(&doc, shows);
        let wanted: Value = serde_json::from_str(value).unwrap_or_else(|_| json!(value));
        assert_eq!(e["value"], wanted, "{shows}: {e}");
        let first = e["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["source"] == "repo_config")
            .unwrap_or_else(|| panic!("{shows}: {e}"));
        assert_eq!(first["path"], shown.to_str().unwrap(), "{shows}");
    }

    for (key, _, mine, _) in writes {
        ok(
            &run(dir.path(), "cache", &["settings", "set", key, mine]),
            &format!("settings set {key} {mine}"),
        );
    }
    let doc = show_doc(dir.path(), &[], &term);
    for (_, _, mine, shows) in writes {
        let e = entry(&doc, shows);
        let mine: Value = serde_json::from_str(mine).unwrap_or_else(|_| json!(mine));
        assert_eq!(e["value"], mine, "{shows}: the user's wins: {e}");
        let kinds: Vec<&str> = e["sources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["source"].as_str().unwrap())
            .take(2)
            .collect();
        assert_eq!(kinds, ["user_config", "repo_config"], "{shows}: {e}");
    }

    let output = run(dir.path(), "cache", &["settings", "get", "theme"]);
    let err = ok(&output, "settings get theme");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ansi\n");
    assert!(err.contains("from your ~/.aspect/config.json"), "{err}");
    ok(
        &run(dir.path(), "cache", &["settings", "unset", "theme"]),
        "settings unset theme",
    );
    let output = run(dir.path(), "cache", &["settings", "get", "theme"]);
    let err = ok(&output, "settings get theme");
    assert_eq!(String::from_utf8_lossy(&output.stdout), "colorblind\n");
    assert!(
        err.contains("from the repository's ") && err.contains(".aspect/config.json"),
        "{err}"
    );

    // An object setting is the files' objects merged, the user's on top.
    std::fs::write(
        &repo_file,
        r#"{"settings": {"theme": {"roles": {"accent": 46, "error": 160}},
            "themes": {"team-dark": {"extends": "aspect-dark"}}}}"#,
    )
    .unwrap();
    std::fs::write(
        user_file(dir.path()),
        r#"{"settings": {"theme": {"roles": {"error": 196}}, "themes": {"mine": {"extends": "ansi"}}}}"#,
    )
    .unwrap();
    let doc = show_doc(dir.path(), &[], &[]);
    assert_eq!(
        entry(&doc, "theme.roles")["value"],
        json!({"accent": 46, "error": 196})
    );
    assert_eq!(
        entry(&doc, "themes")["value"],
        json!({"team-dark": {"extends": "aspect-dark"}, "mine": {"extends": "ansi"}})
    );
    // A theme the repository's file defines can be named, with or without
    // --repo.
    for args in [
        &["settings", "set", "theme", "team"][..],
        &["settings", "set", "--repo", "theme", "team-dark"],
    ] {
        ok(&run(dir.path(), "cache", args), &args.join(" "));
    }
    let doc = show_doc(dir.path(), &[], &[]);
    assert_eq!(entry(&doc, "theme.name")["value"], "team");
}

/// `show` agrees with the run on Christmas Day: a theme the repository's
/// file names turns the christmas default off.
#[test]
fn a_repository_theme_turns_christmas_day_off() {
    let dir = tempfile::tempdir().unwrap();
    repo(
        dir.path(),
        "",
        Some(r#"{"settings": {"theme": "colorblind"}}"#),
    );
    let doc = show_doc(dir.path(), &[], &[("ASPECT_TEST_TODAY", "12-25")]);
    let name = entry(&doc, "theme.name");
    assert_eq!(name["value"], "colorblind", "{name}");
    assert_eq!(name["sources"][0]["source"], "repo_config", "{name}");
    assert_eq!(
        name["sources"][1],
        json!({"source": "default", "value": "aspect"}),
        "{name}"
    );
}

/// A cloned repository's file may hold characters a terminal acts on (ESC,
/// CSI as U+009B, a bidirectional override) in a theme's name and a role's;
/// `get` and `show` write each escaped, on stdout and stderr alike, where
/// the value is shown and where a source is named (the theme whose own
/// `show_icons` is the default).
#[test]
fn get_and_show_escape_a_repositorys_hostile_values() {
    let dir = tempfile::tempdir().unwrap();
    repo(
        dir.path(),
        "",
        Some(
            r#"{"settings": {
                "theme": {"name": "t\u001b[2J\u009b\u202ex", "roles": {"r\u001b\u009b\u202e": 1}},
                "themes": {"t\u001b[2J\u009b\u202ex": {"extends": "aspect-dark",
                           "roles": {"accent\u001b\u009b\u202e": 2}}}}}"#,
        ),
    );
    let raw = |text: &str| text.contains(['\u{1b}', '\u{9b}', '\u{202e}']);
    for args in [
        &["settings", "get", "theme"][..],
        &["settings", "get", "themes"],
        &["settings", "get", "theme.show_icons"],
        &["settings", "show"],
    ] {
        let output = run_env(dir.path(), "cache", args, &[("TERM", "xterm-256color")]);
        let err = ok(&output, &args.join(" "));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(!raw(&out), "{args:?} stdout: {out:?}");
        assert!(!raw(&err), "{args:?} stderr: {err:?}");
        let both = format!("{out}{err}");
        assert!(
            both.contains("\\u009b") || both.contains("\\u{9b}"),
            "{args:?} shows it escaped: {both:?}"
        );
    }
    let output = run(
        dir.path(),
        "cache",
        &["settings", "get", "theme.show_icons"],
    );
    let err = ok(&output, "settings get theme.show_icons");
    assert!(
        err.contains("from the t\\u001b[2J\\u009b\\u202ex theme's own"),
        "the theme named escaped: {err:?}"
    );
}
