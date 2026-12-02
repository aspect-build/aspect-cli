//! A `config.axl` assignment to a task or feature arg is checked against the
//! arg's declared type at the assignment: `args.custom` types (records, lists
//! of records, callables) as well as the typed CLI args. Every value is
//! checked again once the configs have run, for a list mutated in place. A
//! value that matches reaches the task intact, lambdas and records defined in
//! other modules included, and so does an int too wide for its CLI flag.
//!
//! Spawns the real CLI so the error reaches the user as it would in a repo.

mod common;

use common::{aspect_cli, base_env};
use std::process::{Command, Output};

const RECORDS: &str = r#"
Item = record(
    name = str,
    render = typing.Callable,
)

def item(name, render):
    return Item(name = name, render = render)
"#;

const ITEMS: &str = r#"
load("./records.axl", "item")

_PREFIX = ["check"]

shared = item(name = "shared", render = lambda files: _PREFIX + files)
"#;

const TASKS: &str = r#"
load("./records.axl", "Item")

def _impl(ctx):
    for i in ctx.args.items or []:
        print("item {} {} {}".format(i.name, i.render(["a.py"]), isinstance(i, Item)))
    if ctx.args.transform:
        print("transformed " + ctx.args.transform("x"))
    print("verbose {} count {} wide {}".format(repr(ctx.args.verbose), ctx.args.count, ctx.args.wide))
    print("counts {} offsets {}".format(ctx.args.counts, ctx.args.offsets))
    return 0

check = task(
    implementation = _impl,
    summary = "Print the configured items.",
    args = {
        "items": args.custom(list[Item], default = []),
        "loose": args.custom(list, default = []),
        "transform": args.custom(typing.Callable[[str], str] | None, default = None),
        "mode": args.string(default = "x"),
        "verbose": args.string(default = "auto", values = ["auto", "true", "false"], bare = "true"),
        "count": args.uint(default = 1),
        "wide": args.int(default = 1),
        "tags": args.string_list(),
        "counts": args.uint_list(),
        "offsets": args.int_list(),
    },
)
"#;

const FEATURE: &str = r#"
def _impl(ctx):
    pass

Tagger = feature(
    implementation = _impl,
    summary = "Holds tags.",
    enabled = False,
    args = {"tags": args.string_list()},
)
"#;

/// Run `aspect check` in a scratch workspace whose `config(ctx)` runs
/// `config_body`, under an empty `$HOME` so no user-level `config.axl` applies.
fn run(config_body: &str) -> Output {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(
        dir.path().join("MODULE.aspect"),
        "use_feature(\".aspect/feature.axl\", \"Tagger\")\n",
    )
    .expect("MODULE.aspect");
    let aspect = dir.path().join(".aspect");
    std::fs::create_dir(&aspect).expect(".aspect");
    std::fs::write(aspect.join("records.axl"), RECORDS).expect("records.axl");
    std::fs::write(aspect.join("items.axl"), ITEMS).expect("items.axl");
    std::fs::write(aspect.join("tasks.axl"), TASKS).expect("tasks.axl");
    std::fs::write(aspect.join("feature.axl"), FEATURE).expect("feature.axl");
    let config = format!(
        "load(\"./items.axl\", \"shared\")\nload(\"./records.axl\", \"item\")\nload(\"./feature.axl\", \"Tagger\")\n\ndef config(ctx):\n    pass\n{}",
        config_body
            .lines()
            .map(|l| format!("    {l}\n"))
            .collect::<String>()
    );
    std::fs::write(aspect.join("config.axl"), config).expect("config.axl");
    let output = Command::new(aspect_cli())
        .arg("check")
        .current_dir(dir.path())
        .env_clear()
        .envs(base_env())
        .env("ASPECT_CLI_CACHE", dir.path().join("cache"))
        .env("HOME", dir.path().join("home"))
        .output()
        .unwrap_or_else(|e| panic!("running `aspect check`: {e}"));
    dir.close().expect("removing temp dir");
    output
}

fn assert_fails_with(output: &Output, want: &str) {
    let err = String::from_utf8_lossy(&output.stderr);
    assert_ne!(output.status.code(), Some(0), "{err}");
    assert!(err.contains(want), "want {want:?} in:\n{err}");
}

#[test]
fn records_and_lambdas_reach_the_task() {
    let output = run(
        r#"local = item(name = "local", render = lambda files: ["-f"] + files)
ctx.tasks["check"].args.items = [shared, local]
ctx.tasks["check"].args.transform = lambda s: s + "!""#,
    );
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(
        err.contains(r#"item shared ["check", "a.py"] True"#),
        "{err}"
    );
    assert!(err.contains(r#"item local ["-f", "a.py"] True"#), "{err}");
    assert!(err.contains("transformed x!"), "{err}");
}

#[test]
fn a_wrong_element_in_a_record_list_is_rejected() {
    let output = run(r#"ctx.tasks["check"].args.items = [shared, "not-an-item"]"#);
    assert_fails_with(
        &output,
        r#"arg "items": value `[record[Item](name="shared""#,
    );
    assert_fails_with(
        &output,
        r#""not-an-item"]` does not match arg type `list[Item]`"#,
    );
    assert_fails_with(
        &output,
        r#"ctx.tasks["check"].args.items = [shared, "not-an-item"]"#,
    );
}

#[test]
fn a_long_rejected_value_is_cut_short() {
    let output = run(r#"ctx.tasks["check"].args.items = [shared] * 50 + ["not-an-item"]"#);
    assert_fails_with(&output, "...` does not match arg type `list[Item]`");
    let err = String::from_utf8_lossy(&output.stderr);
    let line = err
        .lines()
        .find(|l| l.contains("does not match"))
        .expect("the mismatch line");
    assert!(line.chars().count() < 400, "{line}");
}

#[test]
fn a_plain_custom_type_is_enforced() {
    assert_fails_with(
        &run(r#"ctx.tasks["check"].args.loose = {"x": 1}"#),
        r#"arg "loose": value `{"x": 1}` does not match arg type `list`"#,
    );
    assert_fails_with(
        &run(r#"ctx.tasks["check"].args.transform = "upper""#),
        r#"arg "transform": value `"upper"` does not match arg type"#,
    );
}

#[test]
fn a_typed_cli_arg_is_enforced() {
    assert_fails_with(
        &run(r#"ctx.tasks["check"].args.mode = 3"#),
        r#"arg "mode": expected string, got 'int'"#,
    );
}

#[test]
fn a_list_mutated_in_place_is_checked_after_the_configs() {
    let output = run(r#"ctx.tasks["check"].args.items = [shared]
ctx.tasks["check"].args.items.append("not-an-item")"#);
    assert_fails_with(
        &output,
        r#"after running config files, task "check" arg "items": value `[record[Item](name="shared""#,
    );
    assert_fails_with(&output, r#"does not match arg type `list[Item]`"#);
}

#[test]
fn a_wrong_list_item_is_named_by_index() {
    assert_fails_with(
        &run(r#"ctx.tasks["check"].args.tags = ["a", 3]"#),
        r#"arg "tags": expected list of string, got 'int' at index 1"#,
    );
    let output = run(r#"ctx.tasks["check"].args.tags = ["a"]
ctx.tasks["check"].args.tags.append(True)"#);
    assert_fails_with(
        &output,
        r#"after running config files, task "check" arg "tags": expected list of string, got 'bool' at index 1"#,
    );
}

#[test]
fn a_feature_arg_is_checked_too() {
    assert_fails_with(
        &run(r#"ctx.features[Tagger].args.tags = "a""#),
        r#"arg "tags": expected list of string, got 'string'"#,
    );
    let output = run(r#"ctx.features[Tagger].args.tags = ["a"]
ctx.features[Tagger].args.tags.append(3)"#);
    assert_fails_with(
        &output,
        r#"after running config files, feature "tagger" arg "tags": expected list of string, got 'int' at index 1"#,
    );
}

/// Config may pass an int wider than the CLI flag's 32 bits; the task owns
/// its bounds.
#[test]
fn a_wide_int_reaches_the_task() {
    let output = run(r#"ctx.tasks["check"].args.count = 4294967296
ctx.tasks["check"].args.wide = -1099511627776
ctx.tasks["check"].args.counts = [1, 4294967296]
ctx.tasks["check"].args.offsets = [-1099511627776, 2]"#);
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(
        err.contains("count 4294967296 wide -1099511627776"),
        "{err}"
    );
    assert!(
        err.contains("counts [1, 4294967296] offsets [-1099511627776, 2]"),
        "{err}"
    );
}

/// A uint has no 32-bit bound in config, but it has a sign.
#[test]
fn a_negative_uint_is_rejected() {
    let output = run(r#"ctx.tasks["check"].args.count = -1"#);
    assert_fails_with(&output, r#"arg "count": expected uint, got -1"#);
    assert_fails_with(&output, r#"ctx.tasks["check"].args.count = -1"#);
    assert_fails_with(
        &run(r#"ctx.tasks["check"].args.counts = [1, -1099511627776]"#),
        r#"arg "counts": expected list of uint, got -1099511627776 at index 1"#,
    );
}

#[test]
fn a_tri_state_string_keeps_its_boolean_spelling() {
    let output = run(r#"ctx.tasks["check"].args.verbose = False"#);
    let err = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{err}");
    assert!(err.contains(r#"verbose "false""#), "{err}");
    assert_fails_with(
        &run(r#"ctx.tasks["check"].args.verbose = "maybe""#),
        r#"arg "verbose": value "maybe" is not one of the allowed values"#,
    );
}
