//! `aspect --help` lists the commands by category, from the `category` each
//! task declares and the `task_group()` declarations, builtin and the repo's
//! own alike; `aspect describe` reports the same, and how the TUI shows
//! each task (`display`). The commands and features a dependency adds follow
//! its `auto_use_tasks` and `auto_use_features`, and its own dependencies
//! are ignored.
//!
//! Spawns the real CLI so the help reaches the user as it would in a repo.

mod common;

use common::base_env;
use std::process::Output;

const TASKS: &str = r#"
def _impl(ctx):
    return 0

deploy = task_group(
    description = "Ship services",
    category = "Release",
)

canary = task(
    group = ["deploy"],
    summary = "Roll out a canary.",
    implementation = _impl,
)

lint_docs = task(
    summary = "Lint the docs.",
    category = "code",
    implementation = _impl,
)

scratch = task(
    summary = "Uncategorised.",
    implementation = _impl,
)
"#;

/// Run `aspect <args>` in a scratch workspace holding `tasks.axl`, under an
/// empty `$HOME` and the locale `lc_all`.
fn run(args: &[&str], lc_all: &str) -> Output {
    run_with(&[], args, lc_all)
}

/// [`run`], with `files` (name, content) added to `.aspect/`.
fn run_with(files: &[(&str, &str)], args: &[&str], lc_all: &str) -> Output {
    let files: Vec<(String, &str)> = files
        .iter()
        .map(|(name, content)| (format!(".aspect/{name}"), *content))
        .collect();
    let files: Vec<(&str, &str)> = files.iter().map(|(n, c)| (n.as_str(), *c)).collect();
    run_in_repo(&files, args, lc_all)
}

/// [`run`], with `files` (path under the repo root, content) added to an
/// empty `MODULE.aspect` and [`TASKS`] in `.aspect/tasks.axl`, either of
/// which `files` may replace. Content starting [`LINK`] makes a link to
/// the rest of it.
fn run_in_repo(files: &[(&str, &str)], args: &[&str], lc_all: &str) -> Output {
    run_in_repo_with_env(files, args, lc_all, &[])
}

/// [`run_in_repo`], with the variables `env` (name, value) set as well.
fn run_in_repo_with_env(
    files: &[(&str, &str)],
    args: &[&str],
    lc_all: &str,
    env: &[(&str, &str)],
) -> Output {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("MODULE.aspect"), "").expect("MODULE.aspect");
    let aspect = dir.path().join(".aspect");
    std::fs::create_dir(&aspect).expect(".aspect");
    std::fs::write(aspect.join("tasks.axl"), TASKS).expect("tasks.axl");
    for (name, content) in files {
        let path = dir.path().join(name);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("its folder");
        match content.strip_prefix(LINK) {
            Some(target) => std::os::unix::fs::symlink(target, &path).expect(name),
            None => std::fs::write(path, content).expect(name),
        }
    }
    let mut base = base_env();
    for var in ["LANG", "LC_ALL", "LC_CTYPE"] {
        base.remove(var);
    }
    let output = common::aspect_command()
        .args(args)
        .current_dir(dir.path())
        .env_clear()
        .envs(base)
        .env("LC_ALL", lc_all)
        .env("ASPECT_CLI_CACHE", dir.path().join("cache"))
        .env("HOME", dir.path().join("home"))
        .envs(env.iter().copied())
        .output()
        .unwrap_or_else(|e| panic!("running `aspect {}`: {e}", args.join(" ")));
    dir.close().expect("removing temp dir");
    output
}

fn stdout(output: &Output) -> String {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn root_help_lists_builtin_and_repo_commands_by_category() {
    let help = stdout(&run(&["--help"], "en_US.UTF-8"));
    for section in [
        "Usage: aspect <COMMAND>\n\nBuild & test:\n",
        // One name column for every section, set by `output-bases`; each
        // group's members follow its own description.
        "Code:\n  format        ",
        "\n  generate      Generate and update BUILD files\n  lint          ",
        "  lint-docs     Lint the docs.\n",
        "Account:\n  auth          Sign in and manage credentials · configure, login, logout, remove, status, use\n  github        Use the Aspect GitHub App · token\n",
        "Release:\n  deploy        Ship services · canary\n",
        "Other commands:\n  scratch       Uncategorised.\n\nOptions:",
        // `help` closes CLI, the last known section.
        "Print this message or the help of the given command\n\nRelease:",
    ] {
        assert!(help.contains(section), "want {section:?} in:\n{help}");
    }
    let order: Vec<usize> = [
        "Build & test:",
        "Code:",
        "Workspace:",
        "Account:",
        "CI:",
        "CLI:",
        "Release:",
        "Other commands:",
    ]
    .iter()
    .map(|title| {
        help.find(title)
            .unwrap_or_else(|| panic!("{title} in:\n{help}"))
    })
    .collect();
    assert!(order.is_sorted(), "sections out of order:\n{help}");
}

#[test]
fn a_non_utf8_locale_draws_in_ascii() {
    let help = stdout(&run(&["--help"], "C"));
    assert!(
        help.contains("  deploy        Ship services - canary\n"),
        "{help}"
    );
    assert!(!help.contains(" · "), "{help}");
}

#[test]
fn group_help_leads_with_the_declared_description() {
    let help = stdout(&run(&["deploy", "--help"], "en_US.UTF-8"));
    assert!(
        help.contains(
            "Ship services\n\nUsage: aspect deploy <COMMAND>\n\nCommands:\n  canary  Roll out a canary.\n"
        ),
        "{help}"
    );
}

#[test]
fn describe_reports_categories_and_group_declarations() {
    let doc: serde_json::Value =
        serde_json::from_str(&stdout(&run(&["describe"], "en_US.UTF-8"))).expect("JSON");
    let command = |name: &str| {
        doc["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["command"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} in {doc}"))
    };
    assert_eq!(command("aspect lint-docs")["category"], "code");
    assert_eq!(
        command("aspect scratch")["category"],
        serde_json::Value::Null
    );
    let group = |name: &str| {
        doc["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["command"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} in {doc}"))
    };
    assert_eq!(
        group("aspect deploy"),
        serde_json::json!({
            "command": "aspect deploy",
            "path": ["deploy"],
            "description": "Ship services",
            "category": "Release",
            "commands": ["aspect deploy canary"],
        })
    );
    assert_eq!(group("aspect worktree")["category"], "workspace");
}

#[test]
fn an_unknown_command_is_called_a_command() {
    let output = run(&["canray"], "en_US.UTF-8");
    assert_eq!(output.status.code(), Some(2));
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(
        err.contains("error: unrecognized command 'canray'\n\nUsage: aspect <COMMAND>\n"),
        "{err}"
    );
    let output = run(&["deploy", "canray"], "en_US.UTF-8");
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(
        err.contains(
            "error: unrecognized command 'canray'\n\n  tip: a similar command exists: 'canary'\n\nUsage: aspect deploy <COMMAND>"
        ),
        "{err}"
    );
}

/// Piped help is drawn 100 columns wide, the long summaries wrapped.
#[test]
fn piped_help_fits_100_columns() {
    let help = stdout(&run(&["--help"], "en_US.UTF-8"));
    let list = &help[help.find("Usage:").unwrap()..help.find("\nOptions:").unwrap()];
    for line in list.lines() {
        assert!(line.chars().count() <= 100, "{line:?} in:\n{help}");
    }
}

/// A repo describing a builtin group overrides what it says, field by field,
/// and never breaks a command.
#[test]
fn a_repo_declaration_overrides_a_builtin_group() {
    let groups = [(
        "groups.axl",
        r#"auth = task_group(description = "Our own words")"#,
    )];
    let help = stdout(&run_with(&groups, &["--help"], "en_US.UTF-8"));
    assert!(
        help.contains("Account:\n  auth          Our own words · configure,"),
        "{help}"
    );
    for args in [
        &["version"][..],
        &["describe"],
        &["scratch"],
        &["auth", "--help"],
    ] {
        let output = run_with(&groups, args, "en_US.UTF-8");
        assert_eq!(
            output.status.code(),
            Some(0),
            "aspect {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// A dependency's `use_task` entries register its tasks only under
/// `auto_use_tasks`, and its `use_feature` entries its features only under
/// `auto_use_features`; a debug line names those it declares but the repo
/// leaves out. With neither flag, its `MODULE.aspect` is not read, and it
/// is still a module the repo's own files load from.
#[test]
fn a_dependency_contributes_what_its_auto_use_flags_take() {
    for (flags, tasks, features) in [
        ("", false, false),
        (", auto_use_tasks = True", true, false),
        (", auto_use_features = True", false, true),
        (
            ", auto_use_tasks = True, auto_use_features = True",
            true,
            true,
        ),
    ] {
        let module = format!("axl_local_dep(name = \"dep\", path = \"dep\"{flags})");
        let files = repo_files(&[
            ("MODULE.aspect", &module),
            (
                "dep/MODULE.aspect",
                "use_task(\"tasks.axl\", \"deptask\")\nuse_feature(\"feature.axl\", \"Depfeature\")",
            ),
            (
                "dep/tasks.axl",
                "SUMMARY = \"From dep.\"\n\ndeptask = task(summary = SUMMARY, implementation = _impl)",
            ),
            (
                "dep/feature.axl",
                "Depfeature = feature(summary = \"From dep.\", implementation = _impl)",
            ),
            (
                ".aspect/mine.axl",
                "load(\"@dep//tasks.axl\", \"SUMMARY\")\n\nmine = task(summary = SUMMARY, implementation = _impl)",
            ),
        ]);
        let files: Vec<(&str, &str)> = files
            .iter()
            .map(|(n, b)| (n.as_str(), b.as_str()))
            .collect();
        let output = run_in_repo_with_env(
            &files,
            &["describe"],
            "en_US.UTF-8",
            &[("ASPECT_DEBUG", "1")],
        );
        let doc: serde_json::Value = serde_json::from_str(&stdout(&output)).expect("JSON");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let commands = doc["commands"].as_array().expect("commands");
        let has_command = |name: &str| commands.iter().any(|c| c["command"] == name);
        let has_feature = doc["features"]
            .as_array()
            .expect("features")
            .iter()
            .any(|f| f == "depfeature");
        assert_eq!(has_command("aspect deptask"), tasks, "{module}: {doc}");
        assert_eq!(has_feature, features, "{module}: {doc}");
        let read = tasks || features;
        assert_eq!(
            stderr.contains(
                "DEBUG: module @dep: not using its tasks deptask (set auto_use_tasks = True to use them)"
            ),
            read && !tasks,
            "{module}: {stderr}"
        );
        assert_eq!(
            stderr.contains(
                "DEBUG: module @dep: not using its features Depfeature (set auto_use_features = True to use them)"
            ),
            read && !features,
            "{module}: {stderr}"
        );
        assert!(
            commands
                .iter()
                .any(|c| c["command"] == "aspect mine" && c["summary"] == "From dep."),
            "{module}: {doc}"
        );
    }
}

/// A dependency's own `axl_local_dep` and `axl_archive_dep` are ignored,
/// each named in a debug line, so a `path` that exists only inside the
/// dependency does not fail the run. Its `@shared//` load resolves to the
/// repo's own `shared`, not to the dependency's `shared` of the same name.
#[test]
fn a_dependencys_own_deps_are_ignored() {
    let files = repo_files(&[
        (
            "MODULE.aspect",
            "axl_local_dep(name = \"dep\", path = \"dep\", auto_use_tasks = True)\naxl_local_dep(name = \"shared\", path = \"shared\")",
        ),
        ("shared/lib.axl", "SUMMARY = \"From the repo's shared.\""),
        (
            "dep/MODULE.aspect",
            "axl_local_dep(name = \"shared\", path = \"vendored\")\naxl_archive_dep(name = \"remote\", urls = [\"https://example.invalid/a.tar.gz\"], dev = True)\nuse_task(\"tasks.axl\", \"deptask\")",
        ),
        (
            "dep/vendored/lib.axl",
            "SUMMARY = \"From the dep's shared.\"",
        ),
        (
            "dep/tasks.axl",
            "load(\"@shared//lib.axl\", \"SUMMARY\")\n\ndeptask = task(summary = SUMMARY, implementation = _impl)",
        ),
    ]);
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_str()))
        .collect();
    let output = run_in_repo_with_env(
        &files,
        &["describe"],
        "en_US.UTF-8",
        &[("ASPECT_DEBUG", "1")],
    );
    let doc: serde_json::Value = serde_json::from_str(&stdout(&output)).expect("JSON");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        doc["commands"]
            .as_array()
            .expect("commands")
            .iter()
            .any(|c| c["command"] == "aspect deptask" && c["summary"] == "From the repo's shared."),
        "{doc}"
    );
    for line in [
        "DEBUG: module @dep: ignoring its axl_local_dep `shared`: only the workspace's own dependencies are used",
        "DEBUG: module @dep: ignoring its axl_archive_dep `remote`: only the workspace's own dependencies are used",
    ] {
        assert!(stderr.contains(line), "want {line:?} in: {stderr}");
    }
}

/// One name clash: the repo's files, the error they fail every command
/// with, and the change the error's hint asks for, which must clear it;
/// none for an error with no hint.
struct Clash {
    files: &'static [(&'static str, &'static str)],
    error: &'static str,
    fix: &'static [(&'static str, &'static str)],
}

/// `files` as the repo holds them: each `.axl` file after the `_impl` all
/// of them may use, and a link ([`LINK`]) as it is.
fn repo_files(files: &[(&str, &str)]) -> Vec<(String, String)> {
    files
        .iter()
        .map(|(name, body)| {
            let body = if body.starts_with(LINK) {
                body.to_string()
            } else if name.ends_with(".axl") {
                format!("def _impl(ctx):\n    return 0\n\n{body}\n")
            } else {
                format!("{body}\n")
            };
            (name.to_string(), body)
        })
        .collect()
}

/// The clashes [`a_name_clash_names_both_definitions_and_its_fix_clears_it`]
/// checks: every hint, then clashes with no hint.
const CLASHES: &[Clash] = &[
    Clash {
        files: &[(".aspect/mine.axl", MINE)],
        error: "error: task \"build\" in .aspect/mine.axl conflicts with the built-in task \
                \"build\" in @aspect//build.axl; rename the task or nest it under a group",
        fix: &[(".aspect/mine.axl", MINE_RENAMED)],
    },
    Clash {
        files: &[(
            ".aspect/mine.axl",
            "fast = task(group = [\"build\"], summary = \"Mine.\", implementation = _impl)",
        )],
        error: "error: group \"build\" (of task \"build fast\" in .aspect/mine.axl) conflicts \
                with the built-in task \"build\" in @aspect//build.axl; rename the group in every \
                task that uses it",
        fix: &[(
            ".aspect/mine.axl",
            "fast = task(group = [\"mine\"], summary = \"Mine.\", implementation = _impl)",
        )],
    },
    Clash {
        files: &[(
            ".aspect/mine.axl",
            "auth = task(summary = \"Mine.\", implementation = _impl)",
        )],
        error: "error: task \"auth\" in .aspect/mine.axl conflicts with the built-in group \
                \"auth\" (of task \"auth configure\" in @aspect//auth.axl); rename the task or \
                nest it under a group",
        fix: &[(
            ".aspect/mine.axl",
            "my_auth = task(summary = \"Mine.\", implementation = _impl)",
        )],
    },
    // A config customising the repo's own same-named task never runs:
    // names are checked before any config.
    Clash {
        files: &[
            (
                ".aspect/mine.axl",
                "build = task(summary = \"Mine.\", implementation = _impl, \
                 args = {\"mine\": args.string(default = \"a\")})",
            ),
            (
                ".aspect/config.axl",
                "def config(ctx):\n    ctx.tasks[\"build\"].args.mine = \"b\"",
            ),
        ],
        error: "error: task \"build\" in .aspect/mine.axl conflicts with the built-in task \
                \"build\" in @aspect//build.axl; rename the task or nest it under a group",
        fix: &[
            (
                ".aspect/mine.axl",
                "build = task(kind = \"my-build\", summary = \"Mine.\", implementation = _impl, \
                 args = {\"mine\": args.string(default = \"a\")})",
            ),
            (
                ".aspect/config.axl",
                "def config(ctx):\n    ctx.tasks[\"my-build\"].args.mine = \"b\"",
            ),
        ],
    },
    // A built-in task a repo file re-exports.
    Clash {
        files: &[(
            ".aspect/mine.axl",
            "load(\"@aspect//build.axl\", _b = \"build\")\n\nbuild = _b",
        )],
        error: "error: task \"build\" (from @aspect//build.axl) re-exported by \
                .aspect/mine.axl conflicts with the built-in task \"build\" in \
                @aspect//build.axl",
        fix: &[],
    },
    // The same, with another repo file loading the export, which dropping
    // it would break.
    Clash {
        files: &[
            (
                ".aspect/mine.axl",
                "load(\"@aspect//build.axl\", _b = \"build\")\n\nbuild = _b",
            ),
            (
                ".aspect/fast.axl",
                "load(\"./mine.axl\", \"build\")\n\n_build = build",
            ),
        ],
        error: "error: task \"build\" (from @aspect//build.axl) re-exported by \
                .aspect/mine.axl conflicts with the built-in task \"build\" in \
                @aspect//build.axl",
        fix: &[],
    },
    // An index file, the only registration of a repo task.
    Clash {
        files: &[
            (".aspect/lib/foo.axl", MINE),
            (
                ".aspect/index.axl",
                "load(\"./lib/foo.axl\", _build = \"build\")\n\nbuild = _build",
            ),
        ],
        error: "error: task \"build\" (from .aspect/lib/foo.axl) re-exported by \
                .aspect/index.axl conflicts with the built-in task \"build\" in \
                @aspect//build.axl; rename the task or nest it under a group",
        fix: &[(".aspect/lib/foo.axl", MINE_RENAMED_KIND)],
    },
    // A root `use_task`, the only registration of a repo task.
    Clash {
        files: &[
            ("MODULE.aspect", "use_task(\"tools/foo.axl\", \"build\")"),
            ("tools/foo.axl", MINE),
        ],
        error: "error: task \"build\" (from tools/foo.axl) used by MODULE.aspect conflicts \
                with the built-in task \"build\" in @aspect//build.axl; rename the task or nest \
                it under a group",
        fix: &[("tools/foo.axl", MINE_RENAMED_KIND)],
    },
    // A repo re-export of a dependency's task the dependency registers
    // through its own index file.
    Clash {
        files: &[
            ("MODULE.aspect", DEP),
            ("dep/MODULE.aspect", "use_task(\"index.axl\", \"t\")"),
            ("dep/tasks.axl", T),
            (
                "dep/index.axl",
                "load(\"./tasks.axl\", _t = \"t\")\n\nt = _t",
            ),
            (
                ".aspect/x.axl",
                "load(\"@dep//tasks.axl\", _t = \"t\")\n\nt = _t",
            ),
        ],
        error: "error: task \"t\" (from @dep//tasks.axl) re-exported by .aspect/x.axl \
                conflicts with task \"t\" (from @dep//tasks.axl) re-exported by \
                @dep//index.axl",
        fix: &[],
    },
    // A re-export that loads, and so registers, before the task's own file.
    Clash {
        files: &[
            (".aspect/z.axl", T),
            (".aspect/b.axl", "load(\"./z.axl\", _t = \"t\")\n\nt = _t"),
        ],
        error: "error: task \"t\" in .aspect/z.axl conflicts with task \"t\" (from \
                .aspect/z.axl) re-exported by .aspect/b.axl",
        fix: &[],
    },
    // A chain of re-exports: dropping either one leaves the other.
    Clash {
        files: &[
            (".aspect/z.axl", T),
            (".aspect/b.axl", "load(\"./z.axl\", _t = \"t\")\n\nt = _t"),
            (".aspect/c.axl", "load(\"./b.axl\", _t = \"t\")\n\nt = _t"),
        ],
        error: "error: task \"t\" (from .aspect/z.axl) re-exported by .aspect/c.axl conflicts \
                with task \"t\" (from .aspect/z.axl) re-exported by .aspect/b.axl",
        fix: &[],
    },
    // Two tasks of one kind, both named by one `use_task`.
    Clash {
        files: &[
            ("MODULE.aspect", "use_task(\"tools/foo.axl\", \"a\", \"b\")"),
            (
                "tools/foo.axl",
                "a = task(kind = \"t\", summary = \"A.\", implementation = _impl)\n\
                 b = task(kind = \"t\", summary = \"B.\", implementation = _impl)",
            ),
        ],
        error: "error: task \"t\" (from tools/foo.axl) used by MODULE.aspect conflicts with \
                another registration of that name from the same file",
        fix: &[],
    },
    // One task bound twice in a script.
    Clash {
        files: &[(
            ".aspect/x.axl",
            "t = task(summary = \"Mine.\", implementation = _impl)\nu = t",
        )],
        error: "error: task \"t\" in .aspect/x.axl conflicts with another registration of \
                that name from the same file",
        fix: &[],
    },
    // A dependency naming one task in two `use_task`s.
    Clash {
        files: &[
            ("MODULE.aspect", DEP),
            (
                "dep/MODULE.aspect",
                "use_task(\"tasks.axl\", \"t\")\nuse_task(\"tasks.axl\", \"t\")",
            ),
            ("dep/tasks.axl", T),
        ],
        error: "error: task \"t\" in @dep//tasks.axl conflicts with another registration of \
                that name from the same file",
        fix: &[],
    },
    // The repo's own `use_task` of a file in a local dependency's folder.
    Clash {
        files: &[
            (
                "MODULE.aspect",
                "axl_local_dep(name = \"dep\", path = \"dep\", auto_use_tasks = True)\nuse_task(\"dep/tasks.axl\", \"t\")",
            ),
            ("dep/MODULE.aspect", "use_task(\"tasks.axl\", \"t\")"),
            ("dep/tasks.axl", T),
        ],
        error: "error: task \"t\" (from dep/tasks.axl) used by MODULE.aspect conflicts with \
                task \"t\" in @dep//tasks.axl",
        fix: &[],
    },
    // A re-export of a repo script's task, which registers it too.
    Clash {
        files: &[
            (".aspect/z.axl", MINE),
            (
                ".aspect/a.axl",
                "load(\"./z.axl\", _b = \"build\")\n\nbuild = _b",
            ),
        ],
        error: "error: task \"build\" (from .aspect/z.axl) re-exported by .aspect/a.axl \
                conflicts with the built-in task \"build\" in @aspect//build.axl",
        fix: &[],
    },
    // A dependency's index file re-exporting its own task.
    Clash {
        files: &[
            ("MODULE.aspect", DEP),
            ("dep/MODULE.aspect", "use_task(\"index.axl\", \"build\")"),
            ("dep/tasks.axl", MINE),
            (
                "dep/index.axl",
                "load(\"./tasks.axl\", _b = \"build\")\n\nbuild = _b",
            ),
        ],
        error: "error: task \"build\" (from @dep//tasks.axl) re-exported by @dep//index.axl \
                conflicts with the built-in task \"build\" in @aspect//build.axl",
        fix: &[],
    },
    // A dependency's index file re-exporting a built-in task.
    Clash {
        files: &[
            ("MODULE.aspect", DEP),
            ("dep/MODULE.aspect", "use_task(\"index.axl\", \"build\")"),
            (
                "dep/index.axl",
                "load(\"@aspect//build.axl\", _b = \"build\")\n\nbuild = _b",
            ),
        ],
        error: "error: task \"build\" (from @aspect//build.axl) re-exported by \
                @dep//index.axl conflicts with the built-in task \"build\" in \
                @aspect//build.axl",
        fix: &[],
    },
    // One dependency's index file re-exporting another's task, which that
    // one uses itself.
    Clash {
        files: &[
            (
                "MODULE.aspect",
                "axl_local_dep(name = \"dep1\", path = \"dep1\", auto_use_tasks = True)\n\
                 axl_local_dep(name = \"dep2\", path = \"dep2\", auto_use_tasks = True)",
            ),
            ("dep1/MODULE.aspect", "use_task(\"index.axl\", \"t\")"),
            (
                "dep1/index.axl",
                "load(\"@dep2//tasks.axl\", _t = \"t\")\n\nt = _t",
            ),
            ("dep2/MODULE.aspect", "use_task(\"tasks.axl\", \"t\")"),
            ("dep2/tasks.axl", T),
        ],
        error: "error: task \"t\" in @dep2//tasks.axl conflicts with task \"t\" (from \
                @dep2//tasks.axl) re-exported by @dep1//index.axl",
        fix: &[],
    },
    // A repo re-export of a dependency's task the dependency does not use.
    Clash {
        files: &[
            ("MODULE.aspect", DEP),
            ("dep/MODULE.aspect", ""),
            ("dep/tasks.axl", MINE),
            (
                ".aspect/mine.axl",
                "load(\"@dep//tasks.axl\", _b = \"build\")\n\nbuild = _b",
            ),
        ],
        error: "error: task \"build\" (from @dep//tasks.axl) re-exported by .aspect/mine.axl \
                conflicts with the built-in task \"build\" in @aspect//build.axl",
        fix: &[],
    },
    // The repo's own `use_task` of a file in a local dependency's folder,
    // through a link.
    Clash {
        files: &[
            (
                "MODULE.aspect",
                "axl_local_dep(name = \"dep\", path = \"dep\", auto_use_tasks = True)\n\
                 use_task(\"tools/link/tasks.axl\", \"t\")",
            ),
            ("tools/link", "-> ../dep"),
            ("dep/MODULE.aspect", "use_task(\"tasks.axl\", \"t\")"),
            ("dep/tasks.axl", T),
        ],
        error: "error: task \"t\" (from tools/link/tasks.axl) used by MODULE.aspect conflicts \
                with task \"t\" in @dep//tasks.axl",
        fix: &[],
    },
    // One script under two paths, by a link: renaming one renames both.
    Clash {
        files: &[(".aspect/b.axl", T), (".aspect/a.axl", "-> b.axl")],
        error: "error: task \"t\" in .aspect/b.axl conflicts with task \"t\" in .aspect/a.axl",
        fix: &[],
    },
    // A dependency's task named like a built-in one.
    Clash {
        files: &[
            ("MODULE.aspect", DEP),
            ("dep/MODULE.aspect", "use_task(\"tasks.axl\", \"build\")"),
            ("dep/tasks.axl", MINE),
        ],
        error: "error: task \"build\" in @dep//tasks.axl conflicts with the built-in task \
                \"build\" in @aspect//build.axl",
        fix: &[],
    },
    // The same, from a dependency whose name sorts before `aspect`: the
    // builtins load first all the same.
    Clash {
        files: &[
            (
                "MODULE.aspect",
                "axl_local_dep(name = \"abc\", path = \"abc\", auto_use_tasks = True)",
            ),
            ("abc/MODULE.aspect", "use_task(\"tasks.axl\", \"build\")"),
            ("abc/tasks.axl", MINE),
        ],
        error: "error: task \"build\" in @abc//tasks.axl conflicts with the built-in task \
                \"build\" in @aspect//build.axl",
        fix: &[],
    },
];

/// What content of a file in [`run_in_repo`] starts with to make it a link
/// to the rest.
const LINK: &str = "-> ";
/// A task the repo defines, named like a built-in one.
const MINE: &str = "build = task(summary = \"Mine.\", implementation = _impl)";
/// [`MINE`] renamed.
const MINE_RENAMED: &str = "my_build = task(summary = \"Mine.\", implementation = _impl)";
/// [`MINE`] renamed, bound to the same name so a file loading it still does.
const MINE_RENAMED_KIND: &str =
    "build = task(kind = \"my-build\", summary = \"Mine.\", implementation = _impl)";
/// A task named like no built-in one.
const T: &str = "t = task(summary = \"Mine.\", implementation = _impl)";
/// A `MODULE.aspect` using every task of the dependency at `dep/`.
const DEP: &str = "axl_local_dep(name = \"dep\", path = \"dep\", auto_use_tasks = True)";

/// A clash fails every command with one error, and nothing before it,
/// naming the later definition first: the builtin module loads before the
/// repo's own files, so a repo task that clashes with a built-in one is
/// the later. Making the change its hint asks for clears it; one with no
/// hint ends at the clash.
#[test]
fn a_name_clash_names_both_definitions_and_its_fix_clears_it() {
    for clash in CLASHES {
        check_clash(clash);
    }
}

/// A repo use_task's path spelt in another case reaches a local
/// dependency's folder on a case-insensitive filesystem, as macOS has by
/// default, and is in the module: no hint.
#[cfg(target_os = "macos")]
#[test]
fn a_use_task_spelt_in_another_case_into_a_dependency_has_no_hint() {
    if !case_insensitive() {
        return;
    }
    check_clash(&Clash {
        files: &[
            (
                "MODULE.aspect",
                "axl_local_dep(name = \"dep\", path = \"dep\", auto_use_tasks = True)\n\
                 use_task(\"DEP/tasks.axl\", \"t\")",
            ),
            ("dep/MODULE.aspect", "use_task(\"tasks.axl\", \"t\")"),
            ("dep/tasks.axl", T),
        ],
        error: "error: task \"t\" (from DEP/tasks.axl) used by MODULE.aspect conflicts with \
                task \"t\" in @dep//tasks.axl",
        fix: &[],
    });
}

/// A repo `use_task` of a script spelt in another case is one file under
/// two paths on a case-insensitive filesystem: renaming one renames both,
/// so no hint.
#[cfg(target_os = "macos")]
#[test]
fn a_use_task_of_a_script_spelt_in_another_case_has_no_hint() {
    if !case_insensitive() {
        return;
    }
    check_clash(&Clash {
        files: &[
            ("MODULE.aspect", "use_task(\".ASPECT/x.axl\", \"t\")"),
            (".aspect/x.axl", T),
        ],
        error: "error: task \"t\" (from .ASPECT/x.axl) used by MODULE.aspect conflicts with \
                task \"t\" in .aspect/x.axl",
        fix: &[],
    });
}

/// Whether the filesystem temp directories are on ignores case, as macOS's
/// does by default.
#[cfg(target_os = "macos")]
fn case_insensitive() -> bool {
    let probe = tempfile::tempdir().expect("temp dir");
    std::fs::write(probe.path().join("x"), "").expect("x");
    probe.path().join("X").exists()
}

/// Run `aspect scratch` in a repo with `clash`'s files: it fails with
/// `clash.error` alone, then, for a clash with a hint, passes once the fix
/// is made, and one with no hint has none in its error.
fn check_clash(clash: &Clash) {
    let files = repo_files(clash.files);
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_str()))
        .collect();
    let output = run_in_repo(&files, &["scratch"], "en_US.UTF-8");
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{files:?}: {err}");
    assert_eq!(err.trim_end(), clash.error, "{files:?}");
    if clash.fix.is_empty() {
        assert!(!clash.error.contains("; "), "{}", clash.error);
        return;
    }
    let fixed: Vec<(&str, &str)> = clash
        .files
        .iter()
        .filter(|(name, _)| !clash.fix.iter().any(|(fixed, _)| fixed == name))
        .chain(clash.fix.iter())
        .copied()
        .collect();
    let fixed = repo_files(&fixed);
    let fixed: Vec<(&str, &str)> = fixed
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_str()))
        .collect();
    let output = run_in_repo(&fixed, &["scratch"], "en_US.UTF-8");
    assert_eq!(
        output.status.code(),
        Some(0),
        "{fixed:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_config_declares_the_group_of_the_tasks_it_adds() {
    let config = r#"
def _impl(ctx):
    return 0

added = task(group = ["extra"], summary = "Added by config.", implementation = _impl)

extra = task_group(description = "Added in config", category = "ci")

def config(ctx):
    ctx.tasks.add(added)
"#;
    let help = stdout(&run_with(
        &[("config.axl", config)],
        &["--help"],
        "en_US.UTF-8",
    ));
    let ci = &help[help.find("\nCI:\n").expect("a CI section")..];
    let line = ci
        .lines()
        .find(|l| l.starts_with("  extra "))
        .unwrap_or_else(|| panic!("extra under CI in:\n{help}"));
    assert!(
        line.contains("Added in config") && line.ends_with("· added"),
        "{line}"
    );
}

/// Help and a parse error build the command tree a second time; the warning
/// for a task with no summary still prints once.
#[test]
fn a_task_with_no_summary_warns_once() {
    let files = [(
        "nosummary.axl",
        "def _impl(ctx):\n    return 0\n\nship = task(implementation = _impl)\n",
    )];
    for args in [&["--help"][..], &["ship", "--bogus"], &["ship"]] {
        let output = run_with(&files, args, "en_US.UTF-8");
        let err = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            err.matches(r#"task "ship" in .aspect/nosummary.axl has no summary"#)
                .count(),
            1,
            "{args:?}: {err}"
        );
    }
}

#[test]
fn a_declaration_matching_no_group_warns_with_a_near_miss() {
    let output = run_with(
        &[("groups.axl", r#"deplyo = task_group(description = "Typo")"#)],
        &["--help"],
        "en_US.UTF-8",
    );
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(
        err.contains(r#"task_group "deplyo" in .aspect/groups.axl matches no command group; did you mean "deploy"?"#),
        "{err}"
    );
}

#[test]
fn help_names_a_command_to_show_the_help_of() {
    assert_eq!(
        stdout(&run(&["help", "deploy"], "en_US.UTF-8")),
        stdout(&run(&["deploy", "--help"], "en_US.UTF-8"))
    );
    assert_eq!(
        stdout(&run(&["help", "deploy", "canary"], "en_US.UTF-8")),
        stdout(&run(&["deploy", "canary", "--help"], "en_US.UTF-8"))
    );
    assert!(stdout(&run(&["help", "feature"], "en_US.UTF-8")).contains("console"));
    let output = run(&["help", "deploy", "canray"], "en_US.UTF-8");
    assert_eq!(output.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(
            "error: unrecognized command 'canray'\n\n  tip: a similar command exists: 'canary'"
        ),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn describe_selects_a_group() {
    let doc: serde_json::Value =
        serde_json::from_str(&stdout(&run(&["describe", "deploy"], "en_US.UTF-8"))).expect("JSON");
    assert_eq!(doc["description"], "Ship services");
    assert_eq!(doc["commands"], serde_json::json!(["aspect deploy canary"]));
    let output = run(&["describe", "deplyo"], "en_US.UTF-8");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains(r#"no command or feature "deplyo"; did you mean "deploy"?"#),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A described task says how the TUI shows its runs (`display`), so a
/// caller can tell one that has the terminal to itself, for which `--tui`
/// is ignored.
#[test]
fn describe_says_how_the_tui_shows_a_task() {
    let files = [(
        "shown.axl",
        r#"
def _impl(ctx):
    return 0

prompts = task(implementation = _impl, display = "terminal")
shown = task(implementation = _impl, display = "view")
"#,
    )];
    for (task, display) in [
        ("scratch", "pane"),
        ("prompts", "terminal"),
        ("shown", "view"),
    ] {
        let doc: serde_json::Value = serde_json::from_str(&stdout(&run_with(
            &files,
            &["describe", task],
            "en_US.UTF-8",
        )))
        .expect("JSON");
        assert_eq!(doc["display"], display, "{task}: {doc}");
    }
}

/// A bare `aspect` or `aspect <group>` prints its help to stdout, where help
/// is measured, keeping the "no command" exit code.
#[test]
fn bare_command_help_goes_to_stdout() {
    for (args, usage) in [
        (&[][..], "Usage: aspect <COMMAND>"),
        (&["deploy"][..], "Usage: aspect deploy <COMMAND>"),
    ] {
        let output = run(args, "en_US.UTF-8");
        let out = String::from_utf8_lossy(&output.stdout);
        let err = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{err}");
        assert!(
            out.contains(usage),
            "stdout of `aspect {}`:\n{out}",
            args.join(" ")
        );
        assert!(
            !err.contains("Usage:"),
            "stderr of `aspect {}`:\n{err}",
            args.join(" ")
        );
    }
}

/// A group, or `aspect` itself, given only `--task:id` (as the TUI gives
/// every command it runs) prints its help, as a bare group or a bare
/// `aspect` does, with the same exit code: no task runs, and nothing
/// panics.
#[test]
fn a_group_given_only_a_task_id_prints_its_help() {
    for (path, usage) in [
        (&["worktree"][..], "Usage: aspect worktree <COMMAND>"),
        (&[][..], "Usage: aspect <COMMAND>"),
    ] {
        let bare = run(path, "en_US.UTF-8");
        let mut args = path.to_vec();
        args.push("--task:id=0123abcd-1111-4222-8333-444455556666");
        let output = run(&args, "en_US.UTF-8");
        let err = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{path:?}: {err}");
        assert_eq!(output.stdout, bare.stdout, "{path:?}: {err}");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(usage),
            "{path:?}: {err}"
        );
        assert!(!err.contains("panicked"), "{path:?}: {err}");
    }
}

#[test]
fn describe_selects_a_builtin() {
    let doc: serde_json::Value =
        serde_json::from_str(&stdout(&run(&["describe", "version"], "en_US.UTF-8"))).expect("JSON");
    assert_eq!(
        doc,
        serde_json::json!({"command": "aspect version", "summary": "Print version", "category": "cli"})
    );
}

#[test]
fn a_non_utf8_locale_draws_the_banner_dash_in_ascii() {
    let help = stdout(&run(&["--help"], "C"));
    assert!(
        help.lines().next().unwrap().contains(" - https://"),
        "{help}"
    );
    assert!(help.lines().next().unwrap().is_ascii(), "{help}");
}

/// Under a `$HOME` set elsewhere, an account's home (the one
/// `ASPECT_TEST_ACCOUNT_HOME` adds) is no repository root from a folder
/// under it: its `.aspect/config.axl` and task files don't load, as
/// `$HOME`'s don't. The same home as `$HOME` itself checks the fixture: its
/// marker is no root, and its `config.axl` loads as the user's.
#[test]
fn an_account_homes_aspect_folder_is_no_repository() {
    const CONFIG: &str = "def config(ctx):\n    print(\"account config.axl ran\")\n";
    const TASK: &str = r#"
def _impl(ctx):
    return 0

accounttask = task(summary = "From the account's home.", implementation = _impl)
"#;
    let dir = tempfile::tempdir().expect("temp dir");
    let account = dir.path().join("account");
    let cwd = account.join("plain/sub");
    std::fs::create_dir_all(&cwd).expect("cwd");
    std::fs::create_dir_all(account.join(".aspect")).expect(".aspect");
    for (name, content) in [
        ("version.axl", "version(\"0.0.0-dev\")\n"),
        ("config.axl", CONFIG),
        ("tasks.axl", TASK),
    ] {
        std::fs::write(account.join(".aspect").join(name), content).expect(name);
    }
    let scratch = dir.path().join("scratch");
    std::fs::create_dir_all(&scratch).expect("scratch home");
    let help = |home: &std::path::Path, env: &[(&str, &str)]| {
        let output = common::aspect_command()
            .arg("--help")
            .current_dir(&cwd)
            .env_clear()
            .envs(base_env())
            .env("ASPECT_CLI_CACHE", dir.path().join("cache"))
            .env("HOME", home)
            .envs(env.iter().copied())
            .output()
            .expect("running `aspect --help`");
        let err = String::from_utf8_lossy(&output.stderr).into_owned();
        (stdout(&output), err)
    };
    let account_var = account.to_str().expect("a UTF-8 path");
    let (out, err) = help(&scratch, &[("ASPECT_TEST_ACCOUNT_HOME", account_var)]);
    assert!(
        !out.contains("accounttask"),
        "no task of the account's:\n{out}"
    );
    assert!(!err.contains("account config.axl ran"), "{err}");
    let (out, err) = help(&account, &[]);
    assert!(
        !out.contains("accounttask"),
        "$HOME's tasks are no repository's:\n{out}"
    );
    assert!(
        err.contains("account config.axl ran"),
        "the user's config.axl:\n{err}"
    );
}
