use std::path::Path;

use bazel_starlark::{FileType, Profile, profiles};

use super::*;

/// The checked-in generated profiles, compiled in: `env!` paths would embed the
/// build path in the binary.
const GENERATED: &str = include_str!("../../bazel-starlark/src/profiles_generated.rs");

/// Where `ORION_UPDATE_PROFILES=1` writes them, from the `CARGO_MANIFEST_DIR`
/// cargo sets when the test runs.
fn generated_path() -> std::path::PathBuf {
    let dir =
        std::env::var_os("CARGO_MANIFEST_DIR").expect("ORION_UPDATE_PROFILES runs under cargo");
    Path::new(&dir).join("../bazel-starlark/src/profiles_generated.rs")
}

/// bazel-starlark's compiled-in profiles are generated from the AXL files;
/// `ORION_UPDATE_PROFILES=1` rewrites them.
#[test]
fn generated_profiles_are_up_to_date() {
    let want = render().unwrap();
    if std::env::var_os("ORION_UPDATE_PROFILES").is_some() {
        std::fs::write(generated_path(), &want).unwrap();
        return;
    }
    assert!(
        GENERATED == want,
        "crates/bazel-starlark/src/profiles_generated.rs is out of date; run ORION_UPDATE_PROFILES=1 cargo test -p bazel-starlark-profile"
    );
}

/// Every builtin profile checks, and equals its compiled-in copy.
#[test]
fn builtin_profiles_resolve() {
    let names = builtin_names().unwrap();
    assert!(names.contains(&"axl".to_owned()), "{names:?}");
    for name in names {
        let spec = builtin(&name).unwrap();
        let profile = Profile::from_spec(&spec).unwrap();
        if let Some(compiled) = profiles::get(&name) {
            assert_eq!(*compiled, profile, "{name}");
        }
    }
    assert!(
        builtin_names()
            .unwrap()
            .contains(&builtin_default().unwrap())
    );
}

fn write(dir: &Path, name: &str, text: &str) {
    std::fs::write(dir.join(name), text).unwrap();
}

/// A profile derived from a builtin one adds table entries, changes features
/// and replaces fields.
#[test]
fn derive_adds_tables_and_replaces_fields() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "mine.axl",
        r#"load("@aspect//starlark_format/buildtools_eaa4d125b423.axl", "PROFILE")
load("@aspect//starlark_format/profile.axl", "derive")

MINE = derive(
    PROFILE,
    "mine",
    disable = ["bzl_visibility_sort"],
    add = {
        "sortable_list_args": ["my_srcs", "deps"],
        "label_args": ["my_label"],
        "name_priority": {"my_rule.tool": -50},
    },
    layouts = {"bzl": "declarative"},
)
"#,
    );
    let spec = load(&dir.path().join("mine.axl"), "MINE").unwrap();
    let base = builtin("buildtools_eaa4d125b423").unwrap();
    assert_eq!(spec.name, "mine");
    assert!(!spec.features.contains(&"bzl_visibility_sort".to_owned()));
    assert_eq!(spec.features.len(), base.features.len() - 1);
    let deps = spec
        .tables
        .sortable_list_args
        .iter()
        .filter(|a| *a == "deps");
    assert_eq!(deps.count(), 1);
    assert_eq!(
        spec.tables.sortable_list_args.len(),
        base.tables.sortable_list_args.len() + 1
    );
    assert!(spec.tables.label_args.contains(&"my_label".to_owned()));
    let p = Profile::from_spec(&spec).unwrap();
    assert_eq!(p.tables.name_priority["my_rule.tool"], -50);
    // `layouts` was replaced, so BUILD files print in the default layout.
    assert_eq!(p.style(FileType::Bzl), starlark_cst::Style::Declarative);
    assert_eq!(p.style(FileType::Build), starlark_cst::Style::Default);
    let out = bazel_starlark::format_with(
        "BUILD",
        b"my_rule(name = 'x', my_srcs = ['b', 'a'], tool = '//x', my_label = '//a/b:b')\n",
        &p,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "my_rule(name = \"x\", tool = \"//x\", my_label = \"//a/b\", my_srcs = [\"a\", \"b\"])\n"
    );
}

/// Unknown names and unsupported grammar combinations are refused.
#[test]
fn profiles_with_unknown_names_are_refused() {
    let base = builtin("buildtools_2eb4fccefb52").unwrap();
    let mut spec = base.clone();
    spec.features.push("nope".into());
    assert!(
        Profile::from_spec(&spec)
            .unwrap_err()
            .contains("unknown feature `nope`")
    );
    let mut spec = base.clone();
    spec.features.push("cast_isinstance".into());
    assert!(
        Profile::from_spec(&spec)
            .unwrap_err()
            .contains("no parser tables")
    );
    let mut spec = base.clone();
    spec.rewrites
        .push(("sortEverything".into(), vec!["build".into()]));
    assert!(
        Profile::from_spec(&spec)
            .unwrap_err()
            .contains("unknown rewrite")
    );
    let mut spec = base;
    spec.file_types
        .push(("glob".into(), "*".into(), "build".into()));
    assert!(
        Profile::from_spec(&spec)
            .unwrap_err()
            .contains("unknown file name match")
    );
}

/// The builtin profile files are formatted as the `axl` profile formats them.
#[test]
fn builtin_files_are_formatted() {
    let axl = Profile::from_spec(&builtin("axl").unwrap()).unwrap();
    for f in BUILTIN.files() {
        let name = f.path().display().to_string();
        let out = bazel_starlark::format_with(&name, f.contents(), &axl).unwrap();
        assert!(
            out == f.contents(),
            "{name} is not formatted:\n{}",
            String::from_utf8_lossy(&out)
        );
    }
}
