//! `aspect generate` loads the generate languages its modules declare with
//! `use_generate_language` and generates BUILD files with them: it writes them,
//! prints a diff and exits 1 when one would change, or prints them. With
//! `--watch` it stays running and updates them after each change until
//! Ctrl-C, which ends it with the last cycle's result. What `.gitignore` files
//! match is left out unless `--gitignore=false`, and a watch session follows
//! an edit of one. An API version the CLI cannot run and an unknown `--lang` fail
//! with a message instead. A task of the repository's own can run the
//! pipeline with a driver of its own through
//! `ctx.aspect.generate.run(driver = ...)`.
//!
//! While watching, a rescan finds changes the file watcher did not report and
//! prints nothing when it finds none. A root `# aspect:format_profile`
//! directive pins the formatting profile; `aspect setup generate` moves a
//! Gazelle target's arguments to root directives once, but for a value a root
//! directive already replaces, and writes its language
//! order to the root `MODULE.aspect`, counting the languages a module declares
//! from the orion extension files an `aspect_gazelle` rule lists as ones it
//! runs, where it lists `orion` or else after its other languages. Languages
//! run in the order the root `MODULE.aspect`'s `generate_language_order`
//! lists, which must name each once and which only the root may set, or else
//! in declaration order, the root's own languages among its dependencies';
//! `--lang` and a watch session keep that order, and `--mode=languages` prints
//! it. A dependency's languages run only when it sets
//! `auto_use_generate_languages`, and an error over a language of one that
//! does not names the flag; `aspect setup generate` sets it on the one
//! dependency that declares a language the target runs, and adds a language
//! the target runs that no module declares from the running CLI's release,
//! whose archives a local server stands in for, or writes nothing and says
//! how to add it by hand. Two modules defining a task of one name are an
//! error naming both.
//!
//! Spawns the real CLI in a scratch workspace whose `ext/example` module holds
//! the toy extension of `orion/extensions/example`, and `ext/visibility` the
//! visibility extension.

mod common;

use common::{aspect_cli, base_env};
use std::os::unix::process::CommandExt;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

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

const VISIBILITY: &[(&str, &str)] = &[
    (
        "ext/visibility/MODULE.aspect",
        include_str!("../../../orion/extensions/visibility/MODULE.aspect"),
    ),
    (
        "ext/visibility/visibility.axl",
        include_str!("../../../orion/extensions/visibility/visibility.axl"),
    ),
];

const USE_EXAMPLE: &str = "axl_local_dep(name = \"generate_example\", path = \"ext/example\", auto_use_generate_languages = True)\n";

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
    run_linked(files, &[], args, read, &[])
}

/// [`run_reading`] in a workspace that holds too, for each of `links`, a
/// symbolic link at its first path to its second, with the variables `env`
/// (name, value) set as well. Unless `env` sets another, `aspect setup
/// generate` downloads aspect-cli's archives from [`NO_ARCHIVES`], so no test
/// reaches GitHub.
fn run_linked(
    files: &[(&str, &str)],
    links: &[(&str, &str)],
    args: &[&str],
    read: &[&str],
    env: &[(&str, &str)],
) -> (Output, Vec<Option<String>>) {
    let (mut outputs, contents) = run_each(files, links, &[args], read, env);
    (outputs.remove(0), contents)
}

/// [`run_linked`] running `aspect <args>` for each of `commands`, one after
/// another in the one workspace, with the output of each and the content of
/// each of `read` after the last.
fn run_each(
    files: &[(&str, &str)],
    links: &[(&str, &str)],
    commands: &[&[&str]],
    read: &[&str],
    env: &[(&str, &str)],
) -> (Vec<Output>, Vec<Option<String>>) {
    let dir = tempfile::tempdir().expect("temp dir");
    for (path, content) in files {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).expect("parent dir");
        std::fs::write(path, content).expect("write file");
    }
    for (path, to) in links {
        std::os::unix::fs::symlink(to, dir.path().join(path)).expect("symbolic link");
    }
    let outputs = commands
        .iter()
        .map(|args| {
            Command::new(aspect_cli())
                .args(*args)
                .current_dir(dir.path())
                .env_clear()
                .envs(base_env())
                .env("ASPECT_CLI_CACHE", dir.path().join("cache"))
                .env("HOME", dir.path().join("home"))
                .env(ARCHIVES_URL, NO_ARCHIVES)
                .env("NO_PROXY", "127.0.0.1")
                .envs(env.iter().copied())
                .output()
                .unwrap_or_else(|e| panic!("running `aspect {}`: {e}", args.join(" ")))
        })
        .collect();
    let contents = read
        .iter()
        .map(|p| std::fs::read_to_string(dir.path().join(p)).ok())
        .collect();
    dir.close().expect("removing temp dir");
    (outputs, contents)
}

/// The variable that replaces the base of the URLs of GitHub's archives of
/// aspect-cli's tags, which `aspect setup generate` downloads a built-in
/// generate language from.
const ARCHIVES_URL: &str = "ASPECT_TEST_CLI_ARCHIVES_URL";

/// An archive base no connection can be made to: port 0.
const NO_ARCHIVES: &str = "http://127.0.0.1:0";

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
        &["generate"],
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
        &["generate", "--mode=diff", "lib/strings"],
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
    let output = run(&files, &["generate", "--mode=diff"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
}

/// How long a wait may take before it fails: a minute, stretched by how far
/// the machine's one-minute load average exceeds its cores (at most tenfold),
/// so a loaded CI host or a busy workstation does not fail a session that is
/// only slow. A wait whose condition holds returns as soon as it does.
fn patience() -> Duration {
    let mut load = [0f64; 1];
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
    let factor = if unsafe { libc::getloadavg(load.as_mut_ptr(), 1) } == 1 {
        (load[0] / cores).clamp(1.0, 10.0)
    } else {
        1.0
    };
    Duration::from_secs_f64(60.0 * factor)
}

/// Polls `done` every 50 ms until it holds, failing with `what` and the
/// session's stderr once the wait outlasts [`patience`], which is read again
/// at each poll so a load that rises mid-wait extends it.
fn wait_for(what: &str, stderr: &std::path::Path, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        if start.elapsed() > patience() {
            panic!(
                "timed out after {:?} waiting for {what}; stderr:\n{}",
                start.elapsed(),
                std::fs::read_to_string(stderr).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A spawned `aspect` session that leads its own process group. Dropping it,
/// on every way out of a test, a failed assertion included, kills the group
/// and reaps the child, so nothing it started outlives the test.
struct Session(std::process::Child);

impl Drop for Session {
    fn drop(&mut self) {
        unsafe { libc::killpg(self.0.id() as libc::pid_t, libc::SIGKILL) };
        let _ = self.0.wait();
    }
}

/// Writes `files` under `root` and starts `aspect <args>` there, its stderr
/// going to `stderr_path` and its cache and home in `cache` and `home` beside
/// `root`: all outside `root`, so the session sees no write of its own but
/// the BUILD files it writes.
fn start_session(
    root: &std::path::Path,
    files: &[(&str, &str)],
    args: &[&str],
    stderr_path: &std::path::Path,
) -> Session {
    for (path, content) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).expect("parent dir");
        std::fs::write(path, content).expect("write file");
    }
    Session(
        Command::new(aspect_cli())
            .args(args)
            .current_dir(root)
            .env_clear()
            .envs(base_env())
            .env("ASPECT_CLI_CACHE", root.with_file_name("cache"))
            .env("HOME", root.with_file_name("home"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(stderr_path).expect("stderr file"))
            .process_group(0)
            .spawn()
            .unwrap_or_else(|e| panic!("spawning `aspect {}`: {e}", args.join(" "))),
    )
}

#[test]
fn watch_updates_build_files_after_each_change_until_ctrl_c() {
    let dir = tempfile::tempdir().expect("temp dir");
    let base = dir.path().canonicalize().expect("canonical");
    let root = base.join("repo");
    let stderr_path = base.join("stderr.txt");
    let mut session = start_session(
        &root,
        &with_example(SOURCES),
        &["generate", "--watch"],
        &stderr_path,
    );
    let stderr = || std::fs::read_to_string(&stderr_path).unwrap_or_default();
    let build = root.join("lib/strings/BUILD.bazel");
    wait_for("the first cycle", &stderr_path, || {
        stderr().contains("Watching for changes")
    });
    assert_eq!(
        std::fs::read_to_string(&build).ok().as_deref(),
        Some(LIBRARY_BUILD)
    );
    assert!(
        stderr().contains("wrote lib/strings/BUILD.bazel"),
        "{}",
        stderr()
    );

    std::fs::write(root.join("lib/strings/c.ex"), "").expect("add a source");
    wait_for("a cycle after adding a source", &stderr_path, || {
        std::fs::read_to_string(&build).is_ok_and(|b| b.contains("\"c.ex\""))
    });
    wait_for("its summary", &stderr_path, || {
        stderr().matches("wrote lib/strings/BUILD.bazel").count() == 2
    });

    unsafe { libc::kill(session.0.id() as libc::pid_t, libc::SIGINT) };
    let mut status = None;
    wait_for("Ctrl-C to end the session", &stderr_path, || {
        status = session.0.try_wait().expect("try_wait");
        status.is_some()
    });
    assert_eq!(status.and_then(|s| s.code()), Some(0), "{}", stderr());
}

/// The session rescans every second: a busy `fseventsd` can hold up an
/// FSEvents report for minutes, or drop one of a change made just after the
/// stream started without saying so, and only a rescan then finds it.
#[test]
fn watch_ends_with_the_last_cycles_result() {
    let dir = tempfile::tempdir().expect("temp dir");
    let base = dir.path().canonicalize().expect("canonical");
    let root = base.join("repo");
    let stderr_path = base.join("stderr.txt");
    let mut files = with_example(SOURCES);
    files.push(("lib/strings/BUILD.bazel", LIBRARY_BUILD));
    let mut session = start_session(
        &root,
        &files,
        &["generate", "--mode=diff", "--watch=1"],
        &stderr_path,
    );
    let stderr = || std::fs::read_to_string(&stderr_path).unwrap_or_default();
    wait_for("the first cycle", &stderr_path, || {
        stderr().contains("Watching for changes")
    });
    assert!(stderr().contains("no changes"), "{}", stderr());

    std::fs::write(root.join("lib/strings/c.ex"), "").expect("add a source");
    wait_for(
        "a cycle that finds the BUILD file stale",
        &stderr_path,
        || stderr().contains("failed (exit 1)"),
    );

    unsafe { libc::kill(session.0.id() as libc::pid_t, libc::SIGINT) };
    let mut status = None;
    wait_for("Ctrl-C to end the session", &stderr_path, || {
        status = session.0.try_wait().expect("try_wait");
        status.is_some()
    });
    assert_eq!(status.and_then(|s| s.code()), Some(1), "{}", stderr());
}

#[test]
fn the_root_module_declares_languages_too() {
    let lang = "load(\"@aspect//generate/api.axl\", \"generate\")\ndef _generate_rules(ctx):\n    if ctx.rel == \"pkg\":\n        ctx.targets.add(\"filegroup\", \"all\", attrs = {\"srcs\": ctx.files.regular})\nlocal = generate.language(name = \"local\", api = 0, kinds = [generate.kind(name = \"filegroup\", mergeable = [\"srcs\"])], generate_rules = _generate_rules)\n";
    let files = [
        (
            "MODULE.aspect",
            "use_generate_language(\"tools/local.axl\", \"local\")\n",
        ),
        ("MODULE.bazel", ""),
        ("tools/local.axl", lang),
        ("pkg/x.txt", ""),
    ];
    let (output, files) = run_reading(&files, &["generate"], &["pkg/BUILD.bazel"]);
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
        &["generate"],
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
        &run(&with_example(&[]), &["generate", "--lang=go"]),
        &["no configured generate language is named `go` (configured: example)"],
    );
}

#[test]
fn a_newer_extension_api_is_refused() {
    let lang = "load(\"@aspect//generate/api.axl\", \"generate\")\nnext = generate.language(name = \"next\", api = 1)\n";
    let files = [
        (
            "MODULE.aspect",
            "use_generate_language(\"next.axl\", \"next\")\n",
        ),
        ("next.axl", lang),
    ];
    assert_exit_1_with(
        &run(&files, &["generate"]),
        &["needs generate language API 1", "Upgrade the Aspect CLI"],
    );
}

#[test]
fn a_mode_outside_its_values_is_a_usage_error() {
    let output = run(&with_example(&[]), &["generate", "--mode=update"]);
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "{err}");
    assert!(err.contains("update"), "{err}");
}

const DRIVER_TASK: &str = r#"def _impl(ctx: TaskContext) -> int:
    result = ctx.aspect.generate.run(mode = "fix", index = "lazy", recursive = "auto", driver = "tools/driver.axl:run")
    ctx.std.io.stderr.write(result.stderr)
    return result.exit_code

regen = task(implementation = _impl, summary = "Generate with a report stage.")
"#;

const DRIVER: &str = r#"load("@aspect//generate/api.axl", "generate")
load("@aspect//generate/driver.axl", "fix_update")

def run(r: generate.Run) -> None:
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
    assert!(err.contains("generate: the report stage ran\n"), "{err}");
    assert_eq!(built[0].as_deref(), Some(LIBRARY_BUILD));
}

/// The run exited 0; its stderr is shown otherwise.
fn assert_ok(output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_root_format_profile_directive_pins_the_formatting_profile() {
    // `X = ...` parses with the default profile, buildifier 10.2.0's, and not
    // with buildtools 2eb4fccefb52's, the one Gazelle v2 vendors, under
    // which the run reports the file and leaves it alone.
    let tree = |root: &'static str| {
        vec![
            ("MODULE.aspect", ""),
            ("MODULE.bazel", ""),
            ("BUILD.bazel", root),
            ("pkg/BUILD.bazel", "X = ...\n"),
        ]
    };
    let syntax_error = "pkg/BUILD.bazel:1:7: syntax error near .";
    let output = run(&tree(""), &["generate", "--mode=diff"]);
    assert_ok(&output);
    assert!(!String::from_utf8_lossy(&output.stderr).contains(syntax_error));
    let output = run(
        &tree("# aspect:format_profile buildtools_2eb4fccefb52\n"),
        &["generate", "--mode=diff"],
    );
    assert_ok(&output);
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains(syntax_error), "{err}");
    assert_exit_1_with(
        &run(
            &tree("# aspect:format_profile nope\n"),
            &["generate", "--mode=diff"],
        ),
        &["format_profile \"nope\" is not a builtin formatting profile"],
    );
}

const GAZELLE_BUILD: &str = r#"gazelle_binary(
    name = "bin",
    languages = ["@gazelle//language/bazel/visibility"],
)

gazelle(
    name = "gazelle",
    args = ["-exclude=gen"],
    command = "fix",
    gazelle = ":bin",
)
"#;

#[test]
fn setup_generate_moves_gazelle_arguments_to_root_directives() {
    let mut files = vec![
        (
            "MODULE.aspect",
            "axl_local_dep(name = \"generate_visibility\", path = \"ext/visibility\", auto_use_generate_languages = True)\n",
        ),
        ("MODULE.bazel", ""),
        ("BUILD.bazel", GAZELLE_BUILD),
    ];
    files.extend_from_slice(VISIBILITY);
    let (output, read) = run_reading(
        &files,
        &["setup", "generate", "//:gazelle"],
        &["BUILD.bazel"],
    );
    assert_ok(&output);
    assert_eq!(
        read[0].as_deref(),
        Some(format!("# aspect:exclude gen\n\n{GAZELLE_BUILD}").as_str())
    );
    let out = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert!(out.contains("Run `aspect generate --fix`"), "{out}");
    assert!(
        out.contains("NOTE: aspect generate leaves out what .gitignore files match"),
        "{out}"
    );
}

/// A root directive of a key that holds one value replaces the rule's in
/// Gazelle, so setup leaves the rule's out, saying so when the two differ,
/// under `# gazelle:` or `# aspect:`. It writes the rule's value when the
/// root does not set the key, when only a nested BUILD file does, and for a
/// key whose values add up.
#[test]
fn setup_generate_leaves_out_what_a_root_directive_replaces() {
    let rule = |arg: &str| {
        format!(
            "gazelle_binary(\n    name = \"bin\",\n    languages = [\"@gazelle//language/bazel/visibility\"],\n)\n\ngazelle(\n    name = \"gazelle\",\n    args = [\"{arg}\"],\n    gazelle = \":bin\",\n)\n"
        )
    };
    let nc = rule("-go_naming_convention=go_default_library");
    let written = format!("# aspect:go_naming_convention go_default_library\n\n{nc}");
    let gazelle_note = "NOTE: BUILD.bazel sets `# gazelle:go_naming_convention import`, which takes the place of the rule's go_naming_convention \"go_default_library\" in Gazelle, so setup leaves that out\n";
    let aspect_note = "NOTE: BUILD.bazel sets `# aspect:go_naming_convention import`, so setup leaves out the rule's go_naming_convention \"go_default_library\", which Gazelle runs with, as it reads no # aspect: directives; set the directive to \"go_default_library\" to keep that\n";
    let cases = [
        (
            format!("# gazelle:go_naming_convention import\n\n{nc}"),
            None,
            None,
            Some(gazelle_note),
        ),
        (
            format!("# aspect:go_naming_convention import\n\n{nc}"),
            None,
            None,
            Some(aspect_note),
        ),
        (
            format!("# gazelle:go_naming_convention go_default_library\n\n{nc}"),
            None,
            None,
            None,
        ),
        (nc.clone(), None, Some(written.clone()), None),
        (
            nc.clone(),
            Some("# gazelle:go_naming_convention import\n"),
            Some(written),
            None,
        ),
        (
            format!("# gazelle:exclude other\n\n{}", rule("-exclude=gen")),
            None,
            Some(format!(
                "# aspect:exclude gen\n\n# gazelle:exclude other\n\n{}",
                rule("-exclude=gen")
            )),
            None,
        ),
    ];
    for (build, nested, want, note) in cases {
        let mut files = vec![
            ("MODULE.aspect", USE_VISIBILITY),
            ("BUILD.bazel", build.as_str()),
        ];
        if let Some(nested) = nested {
            files.push(("pkg/BUILD.bazel", nested));
        }
        let (output, out, read) = setup_gazelle(&files);
        assert_eq!(output.status.code(), Some(0), "{out}");
        assert_eq!(
            read[1].as_deref(),
            Some(want.as_deref().unwrap_or(&build)),
            "{out}"
        );
        match note {
            Some(note) => assert!(out.contains(note), "{out}"),
            None => assert!(!out.contains("NOTE: BUILD.bazel sets"), "{out}"),
        }
    }
}

/// `gazelle_binary` `bin` with the visibility language, and the `gazelle`
/// rule `gazelle` that runs it with `args`.
fn gazelle_rule(args: &str) -> String {
    format!(
        "gazelle_binary(\n    name = \"bin\",\n    languages = [\"@gazelle//language/bazel/visibility\"],\n)\n\ngazelle(\n    name = \"gazelle\",\n    args = [{args}],\n    gazelle = \":bin\",\n)\n"
    )
}

/// Setup writes the directives to the root BUILD file the target reads
/// under its `-build_file_name`, creating it under the first name when the
/// root has none, and stops, writing nothing, when that is not the file
/// `aspect generate` reads, here a root `BUILD` beside a `BUILD.bazel`.
#[test]
fn setup_generate_writes_to_the_root_build_file_the_target_reads() {
    let rule = gazelle_rule("\"-build_file_name=BUILD\", \"-exclude=gen\"");
    let added = "# aspect:build_file_name BUILD\n# aspect:exclude gen\n";
    let cases = [
        ("BUILD", "//:gazelle", Some(format!("{added}\n{rule}"))),
        (
            "tools/BUILD.bazel",
            "//tools:gazelle",
            Some(added.to_owned()),
        ),
    ];
    for (at, target, want) in cases {
        let mut files = vec![
            ("MODULE.aspect", USE_VISIBILITY),
            ("MODULE.bazel", ""),
            (at, rule.as_str()),
        ];
        files.extend_from_slice(VISIBILITY);
        let (output, read) = run_reading(
            &files,
            &["setup", "generate", target],
            &["BUILD", "BUILD.bazel"],
        );
        let out = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{out}");
        assert_eq!(read, [want, None], "{out}");
        assert!(out.contains(&format!("Wrote to BUILD:\n{added}")), "{out}");
    }

    let (output, out, read) = setup_gazelle(&[
        ("MODULE.aspect", USE_VISIBILITY),
        ("BUILD.bazel", rule.as_str()),
    ]);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("ERROR: -build_file_name=BUILD: the target creates the root BUILD file BUILD, but aspect generate, which reads only a root BUILD.bazel or BUILD, reads BUILD.bazel"),
        "{out}"
    );
    assert_eq!(read, [Some(USE_VISIBILITY.to_owned()), Some(rule.clone())]);
}

/// Setup writes nothing rather than create a root `BUILD.bazel` that Bazel
/// would read in place of the root `BUILD` it reads now, which the rule's
/// `-build_file_name` leaves out.
#[test]
fn setup_generate_creates_no_root_build_file_bazel_reads_in_place_of_its_own() {
    let rule = gazelle_rule("\"-build_file_name=BUILD.bazel\", \"-exclude=gen\"");
    let root = "filegroup(name = \"all\")\n";
    let mut files = vec![
        ("MODULE.aspect", USE_VISIBILITY),
        ("MODULE.bazel", ""),
        ("BUILD", root),
        ("tools/BUILD.bazel", rule.as_str()),
    ];
    files.extend_from_slice(VISIBILITY);
    let (output, read) = run_reading(
        &files,
        &["setup", "generate", "//tools:gazelle"],
        &["MODULE.aspect", "BUILD", "BUILD.bazel"],
    );
    let out = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("ERROR: Bazel reads BUILD as the root BUILD file, but the root holds no BUILD.bazel, so setup would create BUILD.bazel, which Bazel reads in its place, and the root package would lose its targets: rename BUILD to BUILD.bazel"),
        "{out}"
    );
    assert!(out.contains("Nothing was written"), "{out}");
    assert_eq!(
        read,
        [Some(USE_VISIBILITY.to_owned()), Some(root.to_owned()), None]
    );
}

/// Setup lists only the directives it adds, and says when the root BUILD
/// file has every one already.
#[test]
fn setup_generate_lists_the_directives_it_adds() {
    let rule = gazelle_rule("\"-exclude=gen\", \"-exclude=other\"");
    let build = format!("# gazelle:exclude gen\n\n{rule}");
    let (output, out, read) = setup_gazelle(&[
        ("MODULE.aspect", USE_VISIBILITY),
        ("BUILD.bazel", build.as_str()),
    ]);
    assert_eq!(output.status.code(), Some(0), "{out}");
    assert!(
        out.contains("Wrote to BUILD.bazel:\n# aspect:exclude other\nWrote to MODULE.aspect"),
        "{out}"
    );
    let written = read[1].clone().unwrap();
    assert_eq!(written, format!("# aspect:exclude other\n\n{build}"));

    let (output, out, read) = setup_gazelle(&[
        ("MODULE.aspect", read[0].as_deref().unwrap()),
        ("BUILD.bazel", written.as_str()),
    ]);
    assert_eq!(output.status.code(), Some(0), "{out}");
    assert!(
        out.contains("BUILD.bazel has the target's directives already.\nMODULE.aspect sets this run order already.\n"),
        "{out}"
    );
    assert!(!out.contains("Wrote to"), "{out}");
    assert_eq!(read[1].as_deref(), Some(written.as_str()));
}

/// A language the target runs that no module declares stops setup, which
/// writes nothing, when its download fails, saying so and how to add the
/// language from a checkout of aspect-cli.
#[test]
fn setup_generate_writes_nothing_when_a_built_in_language_cannot_be_downloaded() {
    let (output, read) = run_reading(
        &[
            ("MODULE.aspect", ""),
            ("MODULE.bazel", ""),
            ("BUILD.bazel", GAZELLE_BUILD),
        ],
        &["setup", "generate", "//:gazelle"],
        &["BUILD.bazel"],
    );
    let out = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains(&format!("ERROR: //:gazelle runs visibility, which no module in use declares. Setup adds a generate language built into aspect from aspect-cli's GitHub release of the running aspect, but downloading {NO_ARCHIVES}/v")),
        "{out}"
    );
    assert!(
        out.contains("; run it again, or add it to MODULE.aspect yourself, from a checkout of aspect-cli at <aspect-cli>:\n    axl_local_dep(name = \"generate_visibility\", path = \"<aspect-cli>/orion/extensions/visibility\", auto_use_generate_languages = True)\n"),
        "{out}"
    );
    assert_eq!(read[0].as_deref(), Some(GAZELLE_BUILD));

    let build = "gazelle_binary(name = \"bin\", languages = [\"@gazelle//language/bazel/visibility\", \"@rules_python_gazelle_plugin//python\"])\n\ngazelle(name = \"gazelle\", gazelle = \":bin\")\n";
    let (output, out, read) =
        setup_gazelle(&[("MODULE.aspect", USE_VISIBILITY), ("BUILD.bazel", build)]);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("ERROR: //:gazelle runs py, which no module in use declares. Setup adds"),
        "{out}"
    );
    assert!(
        out.contains("    axl_local_dep(name = \"generate_python\", path = \"<aspect-cli>/orion/extensions/python\", auto_use_generate_languages = True)\n"),
        "{out}"
    );
    assert_eq!(
        read,
        [Some(USE_VISIBILITY.to_owned()), Some(build.to_owned())]
    );
}

/// A local server standing in for GitHub's archives of aspect-cli's tags,
/// at `base`: it answers each request with the status and body `answer`
/// gives its path, and records the paths in `requests`. It serves until
/// the test process ends.
struct Archives {
    base: String,
    requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

fn serve_archives(answer: impl Fn(&str) -> (u16, Vec<u8>) + Send + 'static) -> Archives {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().unwrap());
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let path = String::from_utf8_lossy(&request)
                .split(' ')
                .nth(1)
                .unwrap_or("")
                .to_owned();
            recorded.lock().unwrap().push(path.clone());
            let (status, body) = answer(&path);
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(&body);
        }
    });
    Archives { base, requests }
}

/// GitHub's source archive of an aspect-cli tag as setup reads one: a
/// `pax_global_header`, then each of `files` under the top directory
/// `aspect-cli-test`.
fn cli_archive(files: &[(String, &str)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    let comment = b"52 comment=0123456789012345678901234567890123456789\n";
    let mut global = tar::Header::new_ustar();
    global.set_entry_type(tar::EntryType::XGlobalHeader);
    global.set_size(comment.len() as u64);
    global.set_cksum();
    builder
        .append_data(&mut global, "pax_global_header", &comment[..])
        .unwrap();
    for (path, body) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(
                &mut header,
                format!("aspect-cli-test/{path}"),
                body.as_bytes(),
            )
            .unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap()
}

/// The files of the visibility language in the archive's
/// `orion/extensions/<folder>`.
fn released_visibility(folder: &str) -> Vec<(String, &'static str)> {
    VISIBILITY
        .iter()
        .map(|(path, body)| {
            let file = path.rsplit('/').next().unwrap();
            (format!("orion/extensions/{folder}/{file}"), *body)
        })
        .collect()
}

/// The archive of a release whose `orion/extensions/` holds the visibility
/// language, and beside it a folder whose name starts with its own, which
/// setup must not take.
fn release_archive() -> Vec<u8> {
    let mut files = released_visibility("visibility");
    files.extend(released_visibility("visibility_more"));
    files.push(("MODULE.aspect".to_owned(), ""));
    cli_archive(&files)
}

/// A language the target runs that no module declares is added from the
/// running CLI's release: setup appends to the root `MODULE.aspect` the
/// `axl_archive_dep` `aspect axl add` would write, on GitHub's archive of
/// the release's tag with `strip_prefix` naming the language's folder, and
/// the order it writes puts the language at its place in the target's
/// order, before the root's `proto`, though it is declared after it. The
/// CLI then loads the dependency from that folder of the archive, which it
/// downloads again.
#[test]
fn setup_generate_adds_a_built_in_language_from_the_release() {
    let archives = serve_archives(|path| {
        if path.ends_with("-pre.tar.gz") {
            (404, Vec::new())
        } else {
            (200, release_archive())
        }
    });
    let module = "use_generate_language(\"tools/proto.axl\", \"proto\")\n";
    let proto = language_file("proto");
    let build = "gazelle_binary(name = \"bin\", languages = [\"@gazelle//language/bazel/visibility\", \"@gazelle//language/proto\"])\n\ngazelle(name = \"gazelle\", gazelle = \":bin\")\n";
    let (outputs, read) = run_each(
        &[
            ("MODULE.aspect", module),
            ("MODULE.bazel", ""),
            ("BUILD.bazel", build),
            ("tools/proto.axl", proto.as_str()),
        ],
        &[],
        &[
            &["setup", "generate", "//:gazelle"],
            &["generate", "--mode=languages"],
        ],
        &["MODULE.aspect"],
        &[(ARCHIVES_URL, &archives.base)],
    );
    assert_ok(&outputs[0]);
    let requests = archives.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(requests[0], requests[1]);
    let tag = requests[0]
        .strip_prefix('/')
        .and_then(|p| p.strip_suffix(".tar.gz"))
        .expect("an archive of a tag");
    let written = read[0].as_deref().expect("MODULE.aspect");
    let integrity = written
        .lines()
        .find_map(|l| l.strip_prefix("    integrity = \"sha512-"))
        .and_then(|l| l.strip_suffix("\","))
        .expect("an integrity");
    assert_eq!(integrity.len(), 88, "{written}");
    assert_eq!(
        written,
        format!(
            "{module}\naxl_archive_dep(\n    name = \"generate_visibility\",\n    urls = [\"{}/{tag}.tar.gz\"],\n    integrity = \"sha512-{integrity}\",\n    strip_prefix = \"aspect-cli-test/orion/extensions/visibility\",\n    auto_use_generate_languages = True,\n    dev = True,\n)\n\ngenerate_language_order([\n    \"visibility\",\n    \"proto\",\n])\n",
            archives.base
        )
    );
    let out = String::from_utf8_lossy(&outputs[0].stdout).into_owned()
        + &String::from_utf8_lossy(&outputs[0].stderr);
    assert!(
        out.contains(&format!("Added generate_visibility to MODULE.aspect from aspect-cli {tag}, which runs its generate languages visibility.\n")),
        "{out}"
    );
    assert_ok(&outputs[1]);
    assert_eq!(
        String::from_utf8_lossy(&outputs[1].stdout),
        "Run order, from generate_language_order in the root MODULE.aspect:\n  visibility  module generate_visibility, visibility.axl\n  proto       the root module, tools/proto.axl\n"
    );
}

/// In a root `MODULE.aspect` whose lines end in `\r\n`, every line setup
/// adds ends so too, the added dependency's and the order's, and the CLI
/// loads the result.
#[test]
fn setup_generate_adds_lines_ending_as_the_module_file_does() {
    let archives = serve_archives(|_| (200, release_archive()));
    let module = "use_generate_language(\"tools/proto.axl\", \"proto\")\r\n";
    let proto = language_file("proto");
    let build = "gazelle_binary(name = \"bin\", languages = [\"@gazelle//language/bazel/visibility\", \"@gazelle//language/proto\"])\n\ngazelle(name = \"gazelle\", gazelle = \":bin\")\n";
    let (outputs, read) = run_each(
        &[
            ("MODULE.aspect", module),
            ("MODULE.bazel", ""),
            ("BUILD.bazel", build),
            ("tools/proto.axl", proto.as_str()),
        ],
        &[],
        &[
            &["setup", "generate", "//:gazelle"],
            &["generate", "--mode=languages"],
        ],
        &["MODULE.aspect"],
        &[(ARCHIVES_URL, &archives.base)],
    );
    assert_ok(&outputs[0]);
    let written = read[0].as_deref().expect("MODULE.aspect");
    assert!(written.starts_with(module), "{written:?}");
    assert!(written.contains("    dev = True,\r\n)\r\n\r\ngenerate_language_order([\r\n    \"visibility\",\r\n    \"proto\",\r\n])\r\n"), "{written:?}");
    assert_eq!(
        written.matches('\n').count(),
        written.matches("\r\n").count(),
        "{written:?}"
    );
    assert_ok(&outputs[1]);
}

/// Setup reads the root `MODULE.aspect` again, and writes nothing to a
/// root that does not load, here one a task changed after the CLI loaded
/// it.
#[test]
fn setup_writes_nothing_to_a_root_module_file_that_does_not_load() {
    let broken = "undefined_function()\n";
    let probe = format!(
        r#"def _impl(ctx: TaskContext) -> int:
    ctx.std.fs.write("MODULE.aspect", {broken:?})
    ctx.aspect.generate.setup(target = "//:gazelle")
    return 0

probe = task(implementation = _impl, summary = "Probe setup.")
"#
    );
    let mut files = vec![
        ("MODULE.aspect", USE_VISIBILITY),
        ("MODULE.bazel", ""),
        ("BUILD.bazel", GAZELLE_BUILD),
        (".aspect/probe.axl", probe.as_str()),
    ];
    files.extend_from_slice(VISIBILITY);
    let (output, read) = run_reading(&files, &["probe"], &["MODULE.aspect", "BUILD.bazel"]);
    let err = String::from_utf8_lossy(&output.stderr);
    assert_ne!(output.status.code(), Some(0), "{err}");
    assert!(
        err.contains("the root MODULE.aspect does not load; fix it: "),
        "{err}"
    );
    assert!(err.contains("Nothing was written"), "{err}");
    assert_eq!(
        read,
        [Some(broken.to_owned()), Some(GAZELLE_BUILD.to_owned())]
    );
}

/// Setup writes nothing, and says how to add the language by hand, when
/// the CLI is a development build, for which it asks GitHub for nothing,
/// when GitHub has no archive of the running CLI's tag, under either
/// spelling, and when the release has no folder of the language. It
/// downloads nothing, saying to unset it, when the variable for tests names
/// another machine, and when the root declares a dependency of the name it
/// would add, which then provides another language.
#[test]
fn setup_generate_writes_nothing_when_the_release_has_no_built_in_language() {
    let line = "    axl_local_dep(name = \"generate_visibility\", path = \"<aspect-cli>/orion/extensions/visibility\", auto_use_generate_languages = True)\n";
    let files = [
        ("MODULE.aspect", ""),
        ("MODULE.bazel", ""),
        ("BUILD.bazel", GAZELLE_BUILD),
    ];
    let read = ["MODULE.aspect", "BUILD.bazel"];
    let unchanged = [Some(String::new()), Some(GAZELLE_BUILD.to_owned())];

    // The tests run an unstamped CLI; a proxy no connection can be made to
    // fails any request that would reach GitHub.
    let (output, contents) = run_linked(
        &files,
        &[],
        &["setup", "generate", "//:gazelle"],
        &read,
        &[
            (ARCHIVES_URL, ""),
            ("HTTPS_PROXY", NO_ARCHIVES),
            ("NO_PROXY", ""),
        ],
    );
    let out = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains(&format!("ERROR: //:gazelle runs visibility, which no module in use declares. Setup adds a generate language built into aspect from aspect-cli's GitHub release of the running aspect, but this aspect is a development build, 0.0.0-dev, which has no release; add it to MODULE.aspect yourself, from a checkout of aspect-cli at <aspect-cli>:\n{line}")),
        "{out}"
    );
    assert!(out.contains("Nothing was written"), "{out}");
    assert_eq!(contents, unchanged);

    let none = serve_archives(|_| (404, Vec::new()));
    let (output, contents) = run_linked(
        &files,
        &[],
        &["setup", "generate", "//:gazelle"],
        &read,
        &[(ARCHIVES_URL, &none.base)],
    );
    let out = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{out}");
    let requests = none.requests.lock().unwrap().clone();
    let [plain, pre] = requests.as_slice() else {
        panic!("{requests:?}");
    };
    let tag = plain
        .strip_prefix('/')
        .and_then(|p| p.strip_suffix(".tar.gz"))
        .expect("an archive of a tag");
    assert_eq!(pre, &format!("/{tag}-pre.tar.gz"));
    let version = tag.strip_prefix('v').expect("a v tag");
    assert!(
        out.contains(&format!("ERROR: //:gazelle runs visibility, which no module in use declares. Setup adds a generate language built into aspect from aspect-cli's GitHub release of the running aspect, {version}, but GitHub has no archive of its tag {tag} or {tag}-pre, as for a development build; add it to MODULE.aspect yourself, from a checkout of aspect-cli at <aspect-cli>:\n{line}")),
        "{out}"
    );
    assert!(out.contains("Nothing was written"), "{out}");
    assert_eq!(contents, unchanged);

    let other = serve_archives(|_| (200, cli_archive(&released_visibility("visibility_more"))));
    let (output, contents) = run_linked(
        &files,
        &[],
        &["setup", "generate", "//:gazelle"],
        &read,
        &[(ARCHIVES_URL, &other.base)],
    );
    let out = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains(&format!("ERROR: //:gazelle runs visibility, which no module in use declares. Setup adds a generate language built into aspect from aspect-cli's GitHub release of the running aspect, {tag}, but it has no orion/extensions/visibility; add it to MODULE.aspect yourself, from a checkout of aspect-cli at <aspect-cli>:\n{line}")),
        "{out}"
    );
    assert!(out.contains("Nothing was written"), "{out}");
    assert_eq!(contents, unchanged);

    let elsewhere = "http://127.0.0.1@example.invalid";
    let (output, contents) = run_linked(
        &files,
        &[],
        &["setup", "generate", "//:gazelle"],
        &read,
        &[
            (ARCHIVES_URL, elsewhere),
            ("HTTP_PROXY", NO_ARCHIVES),
            ("NO_PROXY", ""),
        ],
    );
    let out = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains(&format!("ERROR: //:gazelle runs visibility, which no module in use declares. Setup adds a generate language built into aspect from aspect-cli's GitHub release of the running aspect, but {ARCHIVES_URL} is {elsewhere}, which is no http or https URL on this machine, so setup downloads nothing: that variable is for tests that serve archives on this machine; unset it\n")),
        "{out}"
    );
    assert!(out.contains("Nothing was written"), "{out}");
    assert_eq!(contents, unchanged);

    let module = "axl_local_dep(name = \"generate_visibility\", path = \"ext/example\", auto_use_generate_languages = True)\n";
    let mut taken = vec![
        ("MODULE.aspect", module),
        ("MODULE.bazel", ""),
        ("BUILD.bazel", GAZELLE_BUILD),
    ];
    taken.extend_from_slice(EXAMPLE);
    let release = serve_archives(|_| (200, release_archive()));
    let (output, contents) = run_linked(
        &taken,
        &[],
        &["setup", "generate", "//:gazelle"],
        &read,
        &[(ARCHIVES_URL, &release.base)],
    );
    let out = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("ERROR: //:gazelle runs visibility, which no module in use declares, but the root MODULE.aspect declares a dependency named `generate_visibility` already, so setup cannot add aspect-cli's visibility under that name: rename that dependency, or make it provide visibility\n"),
        "{out}"
    );
    assert!(release.requests.lock().unwrap().is_empty());
    assert_eq!(
        contents,
        [Some(module.to_owned()), Some(GAZELLE_BUILD.to_owned())]
    );
}

/// An AXL file that declares the generate language `name`.
fn language_file(name: &str) -> String {
    format!(
        "load(\"@aspect//generate/api.axl\", \"generate\")\n{name} = generate.language(name = \"{name}\", api = 0)\n"
    )
}

const USE_VISIBILITY: &str = "axl_local_dep(name = \"generate_visibility\", path = \"ext/visibility\", auto_use_generate_languages = True)\n";

/// aspect-gazelle runs its extensions after its languages, so the order
/// written puts the ported ones after `visibility`, in the order of the
/// rule's `extensions`, in the places the run order gave the languages the
/// rule runs; `other`, which it does not run, keeps its place.
#[test]
fn setup_generate_counts_the_ported_extensions_an_aspect_gazelle_rule_runs() {
    let (ported, in_module, other) = (
        language_file("ported"),
        language_file("in_module"),
        language_file("other"),
    );
    let mut files = vec![
        (
            "MODULE.aspect",
            "use_generate_language(\"tools/ported.axl\", \"ported\")\nuse_generate_language(\"tools/other.axl\", \"other\")\naxl_local_dep(name = \"generate_visibility\", path = \"ext/visibility\", auto_use_generate_languages = True)\naxl_local_dep(name = \"own\", path = \"tools/own\", auto_use_generate_languages = True)\n",
        ),
        ("MODULE.bazel", ""),
        (
            "BUILD.bazel",
            "aspect_gazelle(name = \"gazelle\", languages = [\"visibility_extension\"], extensions = [\"//tools:ported.axl\", \"//tools/own:in_module.axl\"])\n",
        ),
        ("tools/ported.axl", ported.as_str()),
        ("tools/other.axl", other.as_str()),
        (
            "tools/own/MODULE.aspect",
            "use_generate_language(\"in_module.axl\", \"in_module\")\n",
        ),
        ("tools/own/in_module.axl", in_module.as_str()),
    ];
    files.extend_from_slice(VISIBILITY);
    let (output, read) = run_reading(
        &files,
        &["setup", "generate", "//:gazelle"],
        &["MODULE.aspect"],
    );
    assert_ok(&output);
    assert!(
        read[0].as_deref().is_some_and(|m| m.ends_with(
            "auto_use_generate_languages = True)\n\ngenerate_language_order([\n    \"visibility\",\n    \"other\",\n    \"ported\",\n    \"in_module\",\n])\n"
        )),
        "{read:?}"
    );
    let out = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert!(
        out.contains("Wrote to MODULE.aspect: generate_language_order([\"visibility\", \"other\", \"ported\", \"in_module\"])"),
        "{out}"
    );
    assert!(!out.contains("ported is configured"), "{out}");
    assert!(!out.contains("in_module is configured"), "{out}");
    assert!(
        out.contains("other is configured but //:gazelle does not run it"),
        "{out}"
    );
}

/// A target that lists aspect-gazelle's extension host `orion` among its
/// languages runs its extensions there, so the ported language takes that
/// place, and `orion` itself is no language a module must declare.
#[test]
fn setup_generate_puts_the_ported_extensions_where_the_rule_lists_orion() {
    let ported = language_file("ported");
    let mut files = vec![
        (
            "MODULE.aspect",
            "axl_local_dep(name = \"generate_visibility\", path = \"ext/visibility\", auto_use_generate_languages = True)\nuse_generate_language(\"tools/ported.axl\", \"ported\")\n",
        ),
        ("MODULE.bazel", ""),
        (
            "BUILD.bazel",
            "aspect_gazelle(name = \"gazelle\", languages = [\"orion\", \"visibility_extension\"], extensions = [\"//tools:ported.axl\"])\n",
        ),
        ("tools/ported.axl", ported.as_str()),
    ];
    files.extend_from_slice(VISIBILITY);
    let (output, read) = run_reading(
        &files,
        &["setup", "generate", "//:gazelle"],
        &["MODULE.aspect"],
    );
    assert_ok(&output);
    assert!(
        read[0].as_deref().is_some_and(|m| m.ends_with(
            "\n\ngenerate_language_order([\n    \"ported\",\n    \"visibility\",\n])\n"
        )),
        "{read:?}"
    );
}

/// `aspect setup generate //:gazelle` in a workspace holding `files` and
/// the visibility extension, with its stdout and stderr together and the
/// root `MODULE.aspect` and `BUILD.bazel` after the run.
fn setup_gazelle(files: &[(&str, &str)]) -> (Output, String, Vec<Option<String>>) {
    let mut files = files.to_vec();
    files.push(("MODULE.bazel", ""));
    files.extend_from_slice(VISIBILITY);
    let (output, read) = run_reading(
        &files,
        &["setup", "generate", "//:gazelle"],
        &["MODULE.aspect", "BUILD.bazel"],
    );
    let out = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    (output, out, read)
}

/// An extension file the target runs that no module declares a language
/// from stops the setup, which names every such file once, with the
/// languages no module declares, and writes nothing.
#[test]
fn setup_generate_writes_nothing_for_extension_files_no_module_declares() {
    let ported = language_file("ported");
    let module =
        format!("{USE_VISIBILITY}use_generate_language(\"tools/ported.axl\", \"ported\")\n");
    let build = "aspect_gazelle(name = \"gazelle\", languages = [\"visibility_extension\"], extensions = [\"//tools:ported.axl\", \"//tools:old.axl\", \":root.axl\", \"//tools:old.axl\"])\n";
    let (output, out, read) = setup_gazelle(&[
        ("MODULE.aspect", module.as_str()),
        ("BUILD.bazel", build),
        ("tools/ported.axl", ported.as_str()),
        ("tools/old.axl", ""),
    ]);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("ERROR: //:gazelle runs tools/old.axl, root.axl, which no module in use declares: rewrite each in place and declare its languages with use_generate_language in MODULE.aspect (a port at another path does not count: move it to the path of the file it ports), or remove each from the rule's extensions\n"),
        "{out}"
    );
    assert!(
        !out.contains("which no module in use declares: declare"),
        "{out}"
    );
    assert!(out.contains("Nothing was written"), "{out}");
    assert_eq!(read, [Some(module), Some(build.to_owned())]);

    let build = "aspect_gazelle(name = \"gazelle\", languages = [\"visibility_extension\"], extensions = [\"//tools:old.axl\"])\n";
    let (output, out, read) = setup_gazelle(&[("MODULE.aspect", ""), ("BUILD.bazel", build)]);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains(
            "ERROR: //:gazelle runs visibility, which no module in use declares. Setup adds"
        ),
        "{out}"
    );
    assert!(
        out.contains("ERROR: //:gazelle runs tools/old.axl, which no module in use declares: rewrite it in place and declare its languages with use_generate_language in MODULE.aspect (a port at another path does not count: move it to tools/old.axl), or remove it from the rule's extensions\n"),
        "{out}"
    );
    assert_eq!(read, [Some(String::new()), Some(build.to_owned())]);
}

/// A language the target runs that only a dependency without
/// `auto_use_generate_languages` declares is used by setting the flag on
/// that dependency's call, which setup reports, and the order it writes
/// counts the dependency's languages where it is declared: `other`, which
/// the target does not run, keeps its place after them.
#[test]
fn setup_generate_sets_auto_use_generate_languages_on_the_dependency_that_declares_a_language() {
    let (proto, other) = (language_file("proto"), language_file("other"));
    let module = "use_generate_language(\"tools/proto.axl\", \"proto\")\naxl_local_dep(\n    name = \"generate_visibility\",\n    path = \"ext/visibility\",\n)\nuse_generate_language(\"tools/other.axl\", \"other\")\n";
    let build = "gazelle_binary(name = \"bin\", languages = [\"@gazelle//language/bazel/visibility\", \"@gazelle//language/proto\"])\n\ngazelle(name = \"gazelle\", gazelle = \":bin\")\n";
    let (output, out, read) = setup_gazelle(&[
        ("MODULE.aspect", module),
        ("BUILD.bazel", build),
        ("tools/proto.axl", proto.as_str()),
        ("tools/other.axl", other.as_str()),
    ]);
    assert_ok(&output);
    assert_eq!(
        read[0].as_deref(),
        Some(
            "use_generate_language(\"tools/proto.axl\", \"proto\")\naxl_local_dep(\n    name = \"generate_visibility\",\n    path = \"ext/visibility\",\n    auto_use_generate_languages = True,\n)\nuse_generate_language(\"tools/other.axl\", \"other\")\n\ngenerate_language_order([\n    \"visibility\",\n    \"proto\",\n    \"other\",\n])\n"
        )
    );
    assert!(
        out.contains("Set auto_use_generate_languages = True on generate_visibility in MODULE.aspect, which runs its generate languages visibility.\n"),
        "{out}"
    );
    assert!(
        out.contains("NOTE: other is configured but //:gazelle does not run it"),
        "{out}"
    );
}

/// Setup never guesses which dependency's language to run: a language two
/// dependencies without the flag declare, one a dependency would add beside
/// a module in use that declares it, and an explicit
/// `auto_use_generate_languages = False` stop it, and it writes nothing.
#[test]
fn setup_generate_does_not_choose_which_dependency_runs_a_language() {
    let vis = language_file("visibility");
    let both = "axl_local_dep(name = \"generate_visibility\", path = \"ext/visibility\")\naxl_local_dep(name = \"copy\", path = \"copy\")\n";
    let (output, out, read) = setup_gazelle(&[
        ("MODULE.aspect", both),
        ("BUILD.bazel", GAZELLE_BUILD),
        (
            "copy/MODULE.aspect",
            "use_generate_language(\"v.axl\", \"visibility\")\n",
        ),
        ("copy/v.axl", vis.as_str()),
    ]);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("ERROR: //:gazelle runs visibility, which the dependencies `generate_visibility` and `copy` each declare, and the root uses the generate languages of none of them: setup does not choose one; set auto_use_generate_languages = True in the root MODULE.aspect on the one whose visibility is to run\n"),
        "{out}"
    );
    assert!(!out.contains("which no module in use declares"), "{out}");
    assert_eq!(
        read,
        [Some(both.to_owned()), Some(GAZELLE_BUILD.to_owned())]
    );

    let x = language_file("x");
    let clash = "use_generate_language(\"tools/x.axl\", \"x\")\naxl_local_dep(name = \"more\", path = \"more\")\n";
    let (output, out, read) = setup_gazelle(&[
        ("MODULE.aspect", clash),
        ("BUILD.bazel", GAZELLE_BUILD),
        ("tools/x.axl", x.as_str()),
        (
            "more/MODULE.aspect",
            "use_generate_language(\"v.axl\", \"visibility\")\nuse_generate_language(\"x.axl\", \"x\")\n",
        ),
        ("more/v.axl", vis.as_str()),
        ("more/x.axl", x.as_str()),
    ]);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("ERROR: //:gazelle runs visibility, which the dependency `more` declares, but auto_use_generate_languages = True on it would add its x, which module `root` declares too: setup does not choose between them; keep one module that declares x\n"),
        "{out}"
    );
    assert_eq!(read[0].as_deref(), Some(clash));

    let off = "axl_local_dep(name = \"generate_visibility\", path = \"ext/visibility\", auto_use_generate_languages = False)\n";
    let (output, out, read) =
        setup_gazelle(&[("MODULE.aspect", off), ("BUILD.bazel", GAZELLE_BUILD)]);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("ERROR: //:gazelle runs visibility, which the dependency `generate_visibility` declares, but the axl_local_dep of `generate_visibility` in MODULE.aspect sets auto_use_generate_languages = False, which setup does not overturn; set it to True to run its languages\n"),
        "{out}"
    );
    assert_eq!(read[0].as_deref(), Some(off));
}

/// `ctx.aspect.generate.setup` lists a dependency in `auto_used` only when
/// it sets the flag on it: with another problem it writes nothing, so it
/// lists none.
#[test]
fn setup_lists_no_dependency_it_would_set_the_flag_on_when_it_writes_nothing() {
    let probe = r#"def _impl(ctx: TaskContext) -> int:
    r = ctx.aspect.generate.setup(target = "//:gazelle")
    print("problems=%d auto_used=%s" % (len(r.problems), [d.dependency for d in r.auto_used]))
    return 0

probe = task(implementation = _impl, summary = "Probe setup.")
"#;
    let module = "axl_local_dep(name = \"generate_visibility\", path = \"ext/visibility\")\n";
    let build = |prefix: &str| {
        format!(
            "gazelle_binary(name = \"bin\", languages = [\"@gazelle//language/bazel/visibility\"])\n\ngazelle(name = \"gazelle\", gazelle = \":bin\", prefix = {prefix})\n"
        )
    };
    for (prefix, says) in [
        (
            "\"example.com/m\"",
            "problems=0 auto_used=[\"generate_visibility\"]\n",
        ),
        ("PREFIX", "problems=1 auto_used=[]\n"),
    ] {
        let build = build(prefix);
        let mut files = vec![
            ("MODULE.aspect", module),
            ("MODULE.bazel", ""),
            ("BUILD.bazel", build.as_str()),
            (".aspect/probe.axl", probe),
        ];
        files.extend_from_slice(VISIBILITY);
        let output = run(&files, &["probe"]);
        let err = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{err}");
        assert!(err.contains(says), "{prefix}: {err}");
    }
}

/// A rule that runs bazel-gazelle's own binary runs the default languages of
/// the release the root module takes, which setup knows from v0.46.0 on: an
/// older one stops it, naming the version, and it writes nothing.
#[test]
fn setup_generate_stops_on_default_languages_of_an_older_release() {
    let build = "load(\"@gazelle//:def.bzl\", \"gazelle\")\n\ngazelle(name = \"gazelle\", prefix = \"example.com/m\")\n";
    let mut files = vec![
        ("MODULE.aspect", USE_VISIBILITY),
        (
            "MODULE.bazel",
            "bazel_dep(name = \"gazelle\", version = \"0.45.0\")\n",
        ),
        ("BUILD.bazel", build),
    ];
    files.extend_from_slice(VISIBILITY);
    let (output, read) = run_reading(
        &files,
        &["setup", "generate", "//:gazelle"],
        &["MODULE.aspect", "BUILD.bazel"],
    );
    let out = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("ERROR: //:gazelle runs bazel-gazelle's own binary, built with its DEFAULT_LANGUAGES, which change across bazel-gazelle's releases, and MODULE.bazel depends on gazelle 0.45.0, before 0.46.0; setup knows those of 0.46.0 and later: name a gazelle_binary that lists the language labels in the rule's gazelle\n"),
        "{out}"
    );
    assert!(out.contains("Nothing was written"), "{out}");
    assert_eq!(
        read,
        [Some(USE_VISIBILITY.to_owned()), Some(build.to_owned())]
    );
}

/// A port of the target's extension file at another path is not the file
/// the target runs: the setup says to move it, and does not note the
/// ported language as one the target does not run.
#[test]
fn setup_generate_refuses_a_port_at_another_path() {
    let port = language_file("moved");
    let module =
        format!("{USE_VISIBILITY}use_generate_language(\"tools/generate/moved.axl\", \"moved\")\n");
    let build = "aspect_gazelle(name = \"gazelle\", languages = [\"visibility_extension\"], extensions = [\"//tools:moved.axl\"])\n";
    let (output, out, read) = setup_gazelle(&[
        ("MODULE.aspect", module.as_str()),
        ("BUILD.bazel", build),
        ("tools/generate/moved.axl", port.as_str()),
    ]);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("//:gazelle runs tools/moved.axl, which no module in use declares: rewrite it in place and declare its languages with use_generate_language in MODULE.aspect (a port at another path does not count: move it to tools/moved.axl), or remove it from the rule's extensions\n"),
        "{out}"
    );
    assert!(!out.contains("is configured but"), "{out}");
    assert_eq!(read, [Some(module), Some(build.to_owned())]);
}

/// When setup cannot tell all that the target runs (its languages are not
/// written out, such as a constant of the repository's own, or an
/// extension is a file of another repository or a rule setup cannot
/// follow), it writes nothing and does not note a configured language as
/// one the target does not run, since it may be.
#[test]
fn setup_generate_notes_no_language_the_target_may_run() {
    let other = language_file("other");
    let module = format!("{USE_VISIBILITY}use_generate_language(\"tools/other.axl\", \"other\")\n");
    for (rule, problem) in [
        (
            "aspect_gazelle(name = \"gazelle\", languages = LANGUAGES)",
            "ERROR: languages: not a literal list of language names, so setup cannot tell which languages the rule runs; write the names out (aspect-gazelle's DEFAULT_LANGUAGES, loaded from its def.bzl, may stay)\n",
        ),
        (
            "aspect_gazelle(name = \"gazelle\", languages = [\"visibility_extension\"], extensions = [\"@far//:x.axl\"])",
            "ERROR: extensions @far//:x.axl: a file of another repository",
        ),
        (
            "aspect_gazelle(name = \"gazelle\", languages = [\"visibility_extension\"], extensions = [\"//tools:gen\"])",
            "ERROR: extensions //tools:gen: names a rule setup cannot follow to one file",
        ),
    ] {
        let build = format!(
            "load(\"@aspect_gazelle_prebuilt//:def.bzl\", \"aspect_gazelle\")\nload(\"//tools:languages.bzl\", \"LANGUAGES\")\n\n{rule}\n"
        );
        let (output, out, read) = setup_gazelle(&[
            ("MODULE.aspect", module.as_str()),
            ("BUILD.bazel", build.as_str()),
            ("tools/other.axl", other.as_str()),
            ("tools/BUILD.bazel", "genrule(name = \"gen\")\n"),
        ]);
        assert_eq!(output.status.code(), Some(1), "{out}");
        assert!(out.contains(problem), "{out}");
        assert!(!out.contains("is configured but"), "{out}");
        assert_eq!(read, [Some(module.clone()), Some(build)]);
    }
}

/// An `aspect_gazelle` loaded from aspect-gazelle's source runner module
/// never loads its `extensions`, so setup says so and writes nothing, even
/// with a port of each declared in place.
#[test]
fn setup_generate_refuses_extensions_of_the_source_runner_module() {
    let ported = language_file("ported");
    let module =
        format!("{USE_VISIBILITY}use_generate_language(\"tools/ported.axl\", \"ported\")\n");
    let build = "load(\"@aspect_gazelle_runner//:def.bzl\", \"aspect_gazelle\")\n\naspect_gazelle(\n    languages = [\"visibility_extension\"],\n    extensions = [\"//tools:ported.axl\"],\n)\n";
    let (output, out, read) = setup_gazelle(&[
        ("MODULE.aspect", module.as_str()),
        ("BUILD.bazel", build),
        ("tools/ported.axl", ported.as_str()),
    ]);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("ERROR: extensions: an aspect_gazelle loaded from @aspect_gazelle_runner//:def.bzl never loads its extensions, a limitation of aspect-gazelle's source runner module (it passes ORION_EXTENSIONS on as unexpanded $(rootpath ...) text) that its prebuilt module does not have; remove extensions, or load aspect_gazelle from @aspect_gazelle_prebuilt//:def.bzl\n"),
        "{out}"
    );
    assert!(!out.contains("which no module in use declares"), "{out}");
    assert_eq!(read, [Some(module), Some(build.to_owned())]);
}

/// The files of an `ORION_EXTENSIONS` entry in the rule's `env` are the
/// extension files it runs: undeclared, they stop the setup, which names
/// that entry; ported in place, they run after the rule's languages.
#[test]
fn setup_generate_reads_the_extension_files_of_orion_extensions() {
    let build = "gazelle(name = \"gazelle\", gazelle = \"@multitool//tools/gazelle\", env = {\"ENABLE_LANGUAGES\": \"visibility_extension\", \"ORION_EXTENSIONS\": \"tools/ported.axl\"})\n";
    let (output, out, read) =
        setup_gazelle(&[("MODULE.aspect", USE_VISIBILITY), ("BUILD.bazel", build)]);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("//:gazelle runs tools/ported.axl, which no module in use declares: rewrite it in place and declare its languages with use_generate_language in MODULE.aspect (a port at another path does not count: move it to tools/ported.axl), or remove it from the rule's ORION_EXTENSIONS\n"),
        "{out}"
    );
    assert_eq!(read[0].as_deref(), Some(USE_VISIBILITY));

    let ported = language_file("ported");
    let module =
        format!("{USE_VISIBILITY}use_generate_language(\"tools/ported.axl\", \"ported\")\n");
    let (output, out, read) = setup_gazelle(&[
        ("MODULE.aspect", module.as_str()),
        ("BUILD.bazel", build),
        ("tools/ported.axl", ported.as_str()),
    ]);
    assert_eq!(output.status.code(), Some(0), "{out}");
    assert_eq!(
        read[0],
        Some(format!(
            "{module}\ngenerate_language_order([\n    \"visibility\",\n    \"ported\",\n])\n"
        ))
    );
}

/// A `gazelle_binary` runs the languages it is built with and ignores
/// `ENABLE_LANGUAGES`, so a rule that sets it beside one stops the setup,
/// which writes nothing.
#[test]
fn setup_generate_refuses_enable_languages_beside_a_gazelle_binary() {
    let build = "gazelle_binary(name = \"bin\", languages = [\"@gazelle//language/bazel/visibility\"])\n\ngazelle(\n    name = \"gazelle\",\n    env = {\"ENABLE_LANGUAGES\": \"visibility_extension\"},\n    gazelle = \":bin\",\n)\n";
    let (output, out, read) =
        setup_gazelle(&[("MODULE.aspect", USE_VISIBILITY), ("BUILD.bazel", build)]);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("env ENABLE_LANGUAGES: :bin (a gazelle_binary) runs the languages it is built with and ignores ENABLE_LANGUAGES"),
        "{out}"
    );
    assert_eq!(
        read,
        [Some(USE_VISIBILITY.to_owned()), Some(build.to_owned())]
    );
}

/// aspect-gazelle's runner reads its `--progress` and `--cache` options,
/// which change nothing it generates, so setup leaves them out of an
/// aspect-gazelle rule, or a `gazelle` that names the runner binary, and
/// stops on them for a `gazelle_binary`, which does not read them.
#[test]
fn setup_generate_leaves_out_only_the_runner_options_the_runner_reads() {
    let build = "aspect_gazelle(\n    name = \"gazelle\",\n    extra_args = [\n        \"--progress\",\n        \"--cache=watchman\",\n        \"-exclude=gen\",\n    ],\n    languages = [\"visibility_extension\"],\n)\n";
    let (output, out, read) =
        setup_gazelle(&[("MODULE.aspect", USE_VISIBILITY), ("BUILD.bazel", build)]);
    assert_eq!(output.status.code(), Some(0), "{out}");
    assert_eq!(read[1], Some(format!("# aspect:exclude gen\n\n{build}")));
    assert!(out.contains("Run `aspect generate`"), "{out}");

    let build = gazelle_rule("\"--progress\", \"-exclude=gen\"");
    let (output, out, read) = setup_gazelle(&[
        ("MODULE.aspect", USE_VISIBILITY),
        ("BUILD.bazel", build.as_str()),
    ]);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("ERROR: -progress: an aspect-gazelle runner option, but //:gazelle runs :bin (a gazelle_binary), which does not read it; remove it\n"),
        "{out}"
    );
    assert!(!out.contains("not a flag Gazelle"), "{out}");
    assert_eq!(read, [Some(USE_VISIBILITY.to_owned()), Some(build)]);

    let build = "gazelle(\n    name = \"gazelle\",\n    args = [\n        \"--progress\",\n        \"-exclude=gen\",\n    ],\n    env = {\"ENABLE_LANGUAGES\": \"visibility_extension\"},\n    gazelle = \"@aspect_gazelle_runner//bin/gazelle\",\n)\n";
    let (output, out, read) =
        setup_gazelle(&[("MODULE.aspect", USE_VISIBILITY), ("BUILD.bazel", build)]);
    assert_eq!(output.status.code(), Some(0), "{out}");
    assert_eq!(read[1], Some(format!("# aspect:exclude gen\n\n{build}")));
    assert!(!out.contains(".gitignore"), "{out}");
}

/// A failure after the run order is worked out, here a root
/// `format_profile` directive naming no profile, leaves `MODULE.aspect` as
/// it was too.
#[test]
fn setup_generate_writes_nothing_when_the_root_build_file_fails() {
    let build = format!("# aspect:format_profile nonesuch\n\n{GAZELLE_BUILD}");
    let (output, out, read) = setup_gazelle(&[
        ("MODULE.aspect", USE_VISIBILITY),
        ("BUILD.bazel", build.as_str()),
    ]);
    assert_ne!(output.status.code(), Some(0), "{out}");
    assert!(
        out.contains("\"nonesuch\" is not a builtin formatting profile"),
        "{out}"
    );
    assert!(out.contains(" Nothing was written.\n"), "{out}");
    assert_eq!(read, [Some(USE_VISIBILITY.to_owned()), Some(build)]);
}

/// A target setup cannot read, here a rule of no Gazelle kind, stops it
/// with an error that ends saying nothing was written, as a list of
/// problems does.
#[test]
fn setup_generate_says_nothing_was_written_when_it_stops_on_an_error() {
    let build = "genrule(name = \"gazelle\")\n";
    let (output, out, read) =
        setup_gazelle(&[("MODULE.aspect", USE_VISIBILITY), ("BUILD.bazel", build)]);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("ERROR: //:gazelle is a genrule, which setup does not read: name a gazelle or gazelle_test rule of bazel-gazelle, or an aspect_gazelle or aspect_gazelle_runner of aspect-gazelle. Nothing was written.\n"),
        "{out}"
    );
    assert_eq!(
        read,
        [Some(USE_VISIBILITY.to_owned()), Some(build.to_owned())]
    );
}

/// An extension that does not load stops setup with its traceback, which
/// ends with a line of the code it points at, and then, on a line of its
/// own, the sentence that nothing was written.
#[test]
fn setup_generate_says_nothing_was_written_after_a_traceback() {
    let module = format!("{USE_VISIBILITY}use_generate_language(\"tools/bad.axl\", \"bad\")\n");
    let bad = "load(\"@aspect//generate/api.axl\", \"generate\")\nbad = generate.language(name = \"bad\", api = 0, nonsense = 1)\n";
    let (output, out, read) = setup_gazelle(&[
        ("MODULE.aspect", module.as_str()),
        ("BUILD.bazel", GAZELLE_BUILD),
        ("tools/bad.axl", bad),
    ]);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(out.contains("extra named parameter"), "{out}");
    assert!(out.contains("  |\nNothing was written.\n"), "{out}");
    assert_eq!(read, [Some(module), Some(GAZELLE_BUILD.to_owned())]);
}

/// A file setup cannot write, here a root `BUILD.bazel` that is a
/// directory, stops it with an error that names the file and why, and leaves
/// `MODULE.aspect` as it was, though its run order was worked out.
#[test]
fn setup_generate_writes_nothing_when_a_file_cannot_be_written() {
    let mut files = vec![
        ("MODULE.aspect", USE_VISIBILITY),
        ("MODULE.bazel", ""),
        ("tools/BUILD.bazel", GAZELLE_BUILD),
        ("BUILD.bazel/README", ""),
    ];
    files.extend_from_slice(VISIBILITY);
    let (output, read) = run_reading(
        &files,
        &["setup", "generate", "//tools:gazelle"],
        &["MODULE.aspect"],
    );
    let out = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("/BUILD.bazel: Is a directory (os error 21). Nothing was written.\n"),
        "{out}"
    );
    assert!(out.contains("writing /"), "{out}");
    assert_eq!(read, [Some(USE_VISIBILITY.to_owned())]);
}

/// A root `BUILD.bazel` that is a symbolic link to no file stops setup,
/// which says so, naming the path it leads to, makes no file there and
/// leaves `MODULE.aspect` as it was.
#[test]
fn setup_generate_writes_nothing_through_a_link_to_no_file() {
    let mut files = vec![
        ("MODULE.aspect", USE_VISIBILITY),
        ("MODULE.bazel", ""),
        ("tools/BUILD.bazel", GAZELLE_BUILD),
    ];
    files.extend_from_slice(VISIBILITY);
    let (output, read) = run_linked(
        &files,
        &[("BUILD.bazel", "gone/BUILD.bazel")],
        &["setup", "generate", "//tools:gazelle"],
        &["MODULE.aspect", "gone/BUILD.bazel"],
        &[],
    );
    let out = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{out}");
    assert!(
        out.contains("/BUILD.bazel is a symbolic link that leads to /"),
        "{out}"
    );
    assert!(
        out.contains("/gone/BUILD.bazel, which does not exist. Nothing was written.\n"),
        "{out}"
    );
    assert_eq!(read, [Some(USE_VISIBILITY.to_owned()), None]);
}

#[test]
fn languages_run_in_the_order_their_modules_are_declared() {
    let mut files = vec![(
        "MODULE.aspect",
        "axl_local_dep(name = \"z_example\", path = \"ext/example\", auto_use_generate_languages = True)\naxl_local_dep(name = \"a_visibility\", path = \"ext/visibility\", auto_use_generate_languages = True)\n",
    )];
    files.extend_from_slice(EXAMPLE);
    files.extend_from_slice(VISIBILITY);
    assert_exit_1_with(
        &run(&files, &["generate", "--lang=nope"]),
        &["(configured: example, visibility)"],
    );
}

/// A language that adds `filegroup(name = "<name>")` to `pkg`, listing as
/// its `srcs` the rules of the languages that ran before it
/// (`ctx.other_gen`), so a new BUILD file shows the run order twice: in the
/// order of its rules, and in what each rule saw.
fn seeing(name: &str) -> String {
    format!(
        "load(\"@aspect//generate/api.axl\", \"generate\")\ndef _generate_rules(ctx):\n    if ctx.rel == \"pkg\":\n        ctx.targets.add(\"filegroup\", \"{name}\", attrs = {{\"srcs\": [\":\" + r.name for r in ctx.other_gen]}})\n{name} = generate.language(name = \"{name}\", api = 0, generate_rules = _generate_rules)\n"
    )
}

/// A workspace whose root `MODULE.aspect` declares `a`, then the module
/// `mid`, which declares `b`, then `c`, followed by `root_extra`; `mid`'s
/// own `MODULE.aspect` ends with `mid_extra`.
fn interleaved(root_extra: &str, mid_extra: &str) -> Vec<(String, String)> {
    [
        (
            "MODULE.aspect",
            format!(
                "use_generate_language(\"tools/a.axl\", \"a\")\naxl_local_dep(name = \"mid\", path = \"mid\", auto_use_generate_languages = True)\nuse_generate_language(\"tools/c.axl\", \"c\")\n{root_extra}"
            ),
        ),
        (
            "mid/MODULE.aspect",
            format!("use_generate_language(\"b.axl\", \"b\")\n{mid_extra}"),
        ),
        ("MODULE.bazel", String::new()),
        ("tools/a.axl", seeing("a")),
        ("mid/b.axl", seeing("b")),
        ("tools/c.axl", seeing("c")),
        ("pkg/x.txt", String::new()),
    ]
    .into_iter()
    .map(|(p, c)| (p.to_owned(), c))
    .collect()
}

fn borrowed(files: &[(String, String)]) -> Vec<(&str, &str)> {
    files
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect()
}

/// `pkg/BUILD.bazel` when `a`, `b` and `c` of [`interleaved`] run in that
/// order.
const ABC_BUILD: &str = "filegroup(
    name = \"a\",
    srcs = [],
)

filegroup(
    name = \"b\",
    srcs = [\":a\"],
)

filegroup(
    name = \"c\",
    srcs = [
        \":a\",
        \":b\",
    ],
)
";

/// `pkg/BUILD.bazel` when `c`, `b` and `a` of [`interleaved`] run in that
/// order.
const CBA_BUILD: &str = "filegroup(
    name = \"c\",
    srcs = [],
)

filegroup(
    name = \"b\",
    srcs = [\":c\"],
)

filegroup(
    name = \"a\",
    srcs = [
        \":b\",
        \":c\",
    ],
)
";

const REVERSED: &str = "generate_language_order([\"c\", \"b\", \"a\"])\n";

#[test]
fn root_languages_take_their_place_among_the_dependencies() {
    let files = interleaved("", "");
    let (output, read) = run_reading(&borrowed(&files), &["generate"], &["pkg/BUILD.bazel"]);
    assert_ok(&output);
    assert_eq!(read[0].as_deref(), Some(ABC_BUILD));
    let output = run(&borrowed(&files), &["generate", "--mode=languages"]);
    assert_ok(&output);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "Run order, from declaration order (the root MODULE.aspect has no generate_language_order):\n  a  the root module, tools/a.axl\n  b  module mid, b.axl\n  c  the root module, tools/c.axl\n"
    );
}

/// A dependency's languages run only under `auto_use_generate_languages`.
/// Without it, a debug line names them when the dependency's
/// `MODULE.aspect` is read for another flag, and a `generate_language_order`
/// or `--lang` naming one fails, naming the dependency and the flag, whether
/// that file was read or not. With it, an order that leaves them out fails.
#[test]
fn a_dependency_contributes_its_languages_only_under_auto_use_generate_languages() {
    let with = |flags: &str, root_extra: &str| {
        let mut files = interleaved(root_extra, "");
        files[0].1 = files[0]
            .1
            .replace("auto_use_generate_languages = True", flags);
        files
    };
    let hint = "Module `mid` declares b, but the root does not use its generate languages: set auto_use_generate_languages = True on its dependency in the root MODULE.aspect.";
    for flags in ["", "auto_use_tasks = True"] {
        let files = with(flags, "");
        let (output, _) = run_linked(
            &borrowed(&files),
            &[],
            &["generate", "--mode=languages"],
            &[],
            &[("ASPECT_DEBUG", "1")],
        );
        assert_ok(&output);
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "Run order, from declaration order (the root MODULE.aspect has no generate_language_order):\n  a  the root module, tools/a.axl\n  c  the root module, tools/c.axl\n",
            "{flags}"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).contains(
                "DEBUG: module @mid: not using its generate languages b (set auto_use_generate_languages = True to use them)"
            ),
            !flags.is_empty(),
            "{flags}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_exit_1_with(
            &run(
                &borrowed(&with(
                    flags,
                    "generate_language_order([\"a\", \"b\", \"c\"])\n",
                )),
                &["generate"],
            ),
            &["it names b, which no module in use declares", hint],
        );
        assert_exit_1_with(
            &run(&borrowed(&files), &["generate", "--lang=b"]),
            &[
                "--lang=b: no configured generate language is named `b`",
                hint,
            ],
        );
    }
    assert_exit_1_with(
        &run(
            &borrowed(&with(
                "auto_use_generate_languages = True",
                "generate_language_order([\"a\", \"c\"])\n",
            )),
            &["generate"],
        ),
        &["it leaves out b (from b.axl of module mid)"],
    );
}

/// The error over a language no used module declares names each
/// dependency without `auto_use_generate_languages` that declares it, in
/// declaration order, and none for a name no dependency declares; a
/// dependency that declares other languages is not named.
#[test]
fn an_unused_language_error_names_each_dependency_that_declares_it_and_no_other() {
    let mut files = interleaved("", "");
    files[0].1 = files[0].1.replace(
        "axl_local_dep(name = \"mid\", path = \"mid\", auto_use_generate_languages = True)\n",
        "axl_local_dep(name = \"mid\", path = \"mid\")\naxl_local_dep(name = \"other\", path = \"other\")\naxl_local_dep(name = \"again\", path = \"again\")\n",
    );
    files.extend(
        [
            (
                "again/MODULE.aspect",
                "use_generate_language(\"b.axl\", \"b\")\n".to_owned(),
            ),
            ("again/b.axl", seeing("b")),
            (
                "other/MODULE.aspect",
                "use_generate_language(\"d.axl\", \"d\")\n".to_owned(),
            ),
            ("other/d.axl", seeing("d")),
        ]
        .map(|(p, c)| (p.to_owned(), c)),
    );
    let hint = |module: &str| {
        format!(
            "Module `{module}` declares b, but the root does not use its generate languages: set auto_use_generate_languages = True on its dependency in the root MODULE.aspect."
        )
    };
    let output = run(&borrowed(&files), &["generate", "--lang=b"]);
    assert_exit_1_with(&output, &[&format!("{} {}", hint("mid"), hint("again"))]);
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("Module `other`"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output = run(&borrowed(&files), &["generate", "--lang=z"]);
    assert_exit_1_with(
        &output,
        &["--lang=z: no configured generate language is named `z`"],
    );
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("auto_use_generate_languages"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn an_explicit_order_replaces_declaration_order() {
    let files = interleaved(REVERSED, "");
    let (output, read) = run_reading(&borrowed(&files), &["generate"], &["pkg/BUILD.bazel"]);
    assert_ok(&output);
    assert_eq!(read[0].as_deref(), Some(CBA_BUILD));
    let output = run(&borrowed(&files), &["generate", "--mode=languages"]);
    assert_ok(&output);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "Run order, from generate_language_order in the root MODULE.aspect:\n  c  the root module, tools/c.axl\n  b  module mid, b.axl\n  a  the root module, tools/a.axl\n"
    );
}

#[test]
fn lang_selects_languages_that_keep_the_explicit_order() {
    let files = interleaved(REVERSED, "");
    let (output, read) = run_reading(
        &borrowed(&files),
        &["generate", "--lang=a", "--lang=c"],
        &["pkg/BUILD.bazel"],
    );
    assert_ok(&output);
    assert_eq!(
        read[0].as_deref(),
        Some(
            "filegroup(\n    name = \"c\",\n    srcs = [],\n)\n\nfilegroup(\n    name = \"a\",\n    srcs = [\":c\"],\n)\n"
        )
    );
    let output = run(
        &borrowed(&files),
        &["generate", "--mode=languages", "--lang=a", "--lang=c"],
    );
    assert_ok(&output);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "Run order, from generate_language_order in the root MODULE.aspect:\n  c  the root module, tools/c.axl\n  a  the root module, tools/a.axl\n"
    );
}

#[test]
fn an_explicit_order_must_name_every_language_once() {
    let files = interleaved("generate_language_order([\"c\", \"x\", \"c\"])\n", "");
    let (output, read) = run_reading(&borrowed(&files), &["generate"], &["pkg/BUILD.bazel"]);
    assert_exit_1_with(
        &output,
        &[
            "generate_language_order in the root MODULE.aspect must name every generate language the modules in use declare, each once: it leaves out a (from tools/a.axl of module root), b (from b.axl of module mid); it names x, which no module in use declares; it names c more than once. Fix the call in the root MODULE.aspect.",
        ],
    );
    assert_eq!(read[0], None);
    assert_exit_1_with(
        &run(&borrowed(&files), &["generate", "--mode=languages"]),
        &["it leaves out a (from tools/a.axl of module root)"],
    );
}

#[test]
fn only_the_root_module_sets_the_order_once() {
    let output = run(
        &borrowed(&interleaved("", "generate_language_order([\"b\"])\n")),
        &["generate"],
    );
    let err = String::from_utf8_lossy(&output.stderr);
    assert_ne!(output.status.code(), Some(0), "{err}");
    assert!(
        err.contains("generate_language_order: only the root MODULE.aspect sets the order generate languages run in; remove the call from the MODULE.aspect of module `mid`"),
        "{err}"
    );
    let output = run(
        &borrowed(&interleaved(&format!("{REVERSED}{REVERSED}"), "")),
        &["generate"],
    );
    let err = String::from_utf8_lossy(&output.stderr);
    assert_ne!(output.status.code(), Some(0), "{err}");
    assert!(
        err.contains(
            "generate_language_order is called more than once in the root MODULE.aspect; keep one call"
        ),
        "{err}"
    );
}

#[test]
fn watch_runs_the_languages_in_the_explicit_order() {
    let dir = tempfile::tempdir().expect("temp dir");
    let base = dir.path().canonicalize().expect("canonical");
    let root = base.join("repo");
    let stderr_path = base.join("stderr.txt");
    let files = interleaved(REVERSED, "");
    let _session = start_session(
        &root,
        &borrowed(&files),
        &["generate", "--watch=no-rescan"],
        &stderr_path,
    );
    wait_for("the first cycle", &stderr_path, || {
        std::fs::read_to_string(&stderr_path).is_ok_and(|e| e.contains("Watching for changes"))
    });
    assert_eq!(
        std::fs::read_to_string(root.join("pkg/BUILD.bazel"))
            .ok()
            .as_deref(),
        Some(CBA_BUILD)
    );
}

#[test]
fn languages_mode_does_not_watch() {
    assert_exit_1_with(
        &run(
            &borrowed(&interleaved("", "")),
            &["generate", "--mode=languages", "--watch"],
        ),
        &["--mode=languages prints the run order once; drop --watch"],
    );
}

#[test]
fn two_modules_with_a_task_of_one_name_are_an_error_naming_both() {
    let files = [
        (
            "MODULE.aspect",
            "axl_local_dep(name = \"z_one\", path = \"z_one\", auto_use_tasks = True)\naxl_local_dep(name = \"a_two\", path = \"a_two\", auto_use_tasks = True)\n",
        ),
        (
            "z_one/MODULE.aspect",
            "use_task(\"tasks.axl\", \"hello\")\n",
        ),
        (
            "a_two/MODULE.aspect",
            "use_task(\"tasks.axl\", \"hello\")\n",
        ),
        (
            "z_one/tasks.axl",
            "hello = task(implementation = lambda ctx: 0, args = {})\n",
        ),
        (
            "a_two/tasks.axl",
            "hello = task(implementation = lambda ctx: 0, args = {})\n",
        ),
    ];
    let output = run(&files, &["hello"]);
    let err = String::from_utf8_lossy(&output.stderr);
    assert_ne!(output.status.code(), Some(0), "{err}");
    assert!(
        err.contains(
            "task \"hello\" in @a_two//tasks.axl conflicts with task \"hello\" in @z_one//tasks.axl"
        ),
        "{err}"
    );
}

/// The watcher never reports a change under `bazel-out/` (it leaves out
/// Bazel's output symlinks by name), while the walk lists a real directory
/// of that name: a change there stands for one the watcher lost.
#[test]
fn a_watch_rescan_finds_a_change_the_watcher_did_not_report() {
    let dir = tempfile::tempdir().expect("temp dir");
    let base = dir.path().canonicalize().expect("canonical");
    let root = base.join("repo");
    let stderr_path = base.join("stderr.txt");
    let mut files = with_example(&[("MODULE.bazel", ""), ("bazel-out/lib/a.ex", "")]);
    files.push(("bazel-out/lib/BUILD.bazel", ""));
    let _session = start_session(&root, &files, &["generate", "--watch=1"], &stderr_path);
    let stderr = || std::fs::read_to_string(&stderr_path).unwrap_or_default();
    let build = root.join("bazel-out/lib/BUILD.bazel");
    wait_for("the first cycle", &stderr_path, || {
        stderr().contains("Watching for changes")
    });
    assert!(
        std::fs::read_to_string(&build).is_ok_and(|b| b.contains("\"a.ex\"")),
        "{}",
        stderr()
    );
    std::fs::write(root.join("bazel-out/lib/b.ex"), "").expect("add a source");
    wait_for("a rescan to find the new source", &stderr_path, || {
        std::fs::read_to_string(&build).is_ok_and(|b| b.contains("\"b.ex\""))
    });
    wait_for("its summary", &stderr_path, || {
        stderr().matches("wrote bazel-out/lib/BUILD.bazel").count() == 2
    });
}

#[test]
fn a_quiet_watch_rescan_writes_and_prints_nothing() {
    let dir = tempfile::tempdir().expect("temp dir");
    let base = dir.path().canonicalize().expect("canonical");
    let root = base.join("repo");
    let stderr_path = base.join("stderr.txt");
    let mut files = with_example(SOURCES);
    files.push(("lib/strings/BUILD.bazel", LIBRARY_BUILD));
    let _session = start_session(&root, &files, &["generate", "--watch=1"], &stderr_path);
    let stderr = || std::fs::read_to_string(&stderr_path).unwrap_or_default();
    wait_for("the first cycle", &stderr_path, || {
        stderr().contains("Watching for changes")
    });
    let printed = stderr();
    let build = root.join("lib/strings/BUILD.bazel");
    let modified = std::fs::metadata(&build).and_then(|m| m.modified()).ok();
    // Three rescans at least, one a second.
    std::thread::sleep(Duration::from_millis(3500));
    assert_eq!(stderr(), printed, "a quiet rescan printed");
    assert_eq!(
        std::fs::read_to_string(&build).ok().as_deref(),
        Some(LIBRARY_BUILD)
    );
    assert_eq!(
        std::fs::metadata(&build).and_then(|m| m.modified()).ok(),
        modified,
        "a quiet rescan wrote"
    );
}

#[test]
fn watch_takes_true_false_no_rescan_or_seconds() {
    assert_exit_1_with(
        &run(&with_example(SOURCES), &["generate", "--watch=sometimes"]),
        &["--watch=sometimes: pass true, false, no-rescan or a number of seconds"],
    );
    let (output, files) = run_reading(
        &with_example(SOURCES),
        &["generate", "--watch=false"],
        &["lib/strings/BUILD.bazel"],
    );
    assert_ok(&output);
    assert_eq!(files[0].as_deref(), Some(LIBRARY_BUILD));
}

#[test]
fn gitignore_files_leave_out_what_they_match_unless_turned_off() {
    let mut files = with_example(SOURCES);
    files.extend_from_slice(&[
        (".gitignore", "b.ex\n"),
        ("lib/ignored/.gitignore", "*\n"),
        ("lib/ignored/c.ex", ""),
    ]);
    let read = ["lib/strings/BUILD.bazel", "lib/ignored/BUILD.bazel"];
    let (output, on) = run_reading(&files, &["generate"], &read);
    assert_ok(&output);
    let on_build = on[0].as_deref().expect("a BUILD file");
    assert!(!on_build.contains("\"b.ex\""), "{on_build}");
    assert_eq!(on[1], None, "a directory whose files are all ignored");

    let (output, off) = run_reading(&files, &["generate", "--gitignore=false"], &read);
    assert_ok(&output);
    assert_eq!(off[0].as_deref(), Some(LIBRARY_BUILD));
    assert!(
        off[1].as_deref().is_some_and(|b| b.contains("\"c.ex\"")),
        "{off:?}"
    );
}

/// Rescans every second, as `watch_ends_with_the_last_cycles_result` does.
#[test]
fn watch_follows_an_edited_gitignore_file() {
    let dir = tempfile::tempdir().expect("temp dir");
    let base = dir.path().canonicalize().expect("canonical");
    let root = base.join("repo");
    let stderr_path = base.join("stderr.txt");
    let mut files = with_example(SOURCES);
    files.push((".gitignore", "*.log\n"));
    let _session = start_session(&root, &files, &["generate", "--watch=1"], &stderr_path);
    let stderr = || std::fs::read_to_string(&stderr_path).unwrap_or_default();
    let build = root.join("lib/strings/BUILD.bazel");
    wait_for("the first cycle", &stderr_path, || {
        stderr().contains("Watching for changes")
    });
    assert_eq!(
        std::fs::read_to_string(&build).ok().as_deref(),
        Some(LIBRARY_BUILD)
    );

    std::fs::write(root.join(".gitignore"), "*.log\nb.ex\n").expect("edit .gitignore");
    wait_for("a cycle that leaves out b.ex", &stderr_path, || {
        std::fs::read_to_string(&build).is_ok_and(|b| !b.contains("\"b.ex\""))
    });

    std::fs::write(root.join(".gitignore"), "*.log\n").expect("restore .gitignore");
    wait_for("a cycle that lists b.ex again", &stderr_path, || {
        std::fs::read_to_string(&build).is_ok_and(|b| b == LIBRARY_BUILD)
    });
}

/// A task file or `config.axl` cannot load the generate language API: the
/// files under `@aspect//generate/` are for the languages `aspect generate`
/// runs, and the load fails naming what to use instead.
#[test]
fn task_code_cannot_load_the_generate_language_api() {
    for load in ["@aspect//generate/api.axl", "@aspect//generate/paths.axl"] {
        let config: &str = format!("load(\"{load}\", \"x\")\n").leak();
        let files = with_example(&[(".aspect/config.axl", config)]);
        let output = run(&files, &["generate", "--mode=languages"]);
        let err = String::from_utf8_lossy(&output.stderr);
        assert_ne!(output.status.code(), Some(0), "{err}");
        assert!(
            err.contains("belongs to the generate language API, which only the languages `aspect generate` runs can load; task files and config.axl reach `aspect generate` through `ctx.aspect.generate`"),
            "{load}: {err}"
        );
    }
}
