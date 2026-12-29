//! The pipeline end to end, with real AXL languages: the visibility, bzl,
//! proto, python, Go, Kotlin, cc and buf extensions' testdata cases, a
//! language setting another's configuration, what `generate_rules`
//! learns of its directory's name, other directories and `alias_kind`, an AST
//! query over a shared grammar, the output modes and their exit codes, errors
//! and their severities, `ctx.report`, `fix`, the lifecycle callbacks,
//! `map_kind` and `alias_kind` and the ownership query through them,
//! the kind-change step through them, resolution through the index, lazy
//! indexing,
//! drivers of their own, a parallel run giving exactly what a serial run
//! gives, messages quoting as their references' Go releases do, and
//! `ctx.relative` and `ctx.is_self` reading the label of an empty-named rule.
//!
//! Each test builds its own repository in a temporary directory and passes
//! the repository root explicitly, so nothing on the machine answers.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use orion_axl::{Driver, ExtensionRef, LanguageSpec};
use orion_core::{Index, Mode, Options, Output, Recursive, run};

/// `orion/`, read when the test runs: cargo sets `CARGO_MANIFEST_DIR` for test
/// binaries, and a Bazel-run test starts at the root of its runfiles. Never
/// `env!`, which would embed the build path in the binary.
fn orion_dir() -> PathBuf {
    match std::env::var_os("CARGO_MANIFEST_DIR") {
        Some(dir) => Path::new(&dir).join("../../orion"),
        None => std::env::current_dir().unwrap().join("orion"),
    }
}

/// The languages `refs` name: (module directory under `orion/`, file,
/// symbol).
fn repo_languages(refs: &[(&str, &str, &str)]) -> Vec<LanguageSpec> {
    let refs: Vec<ExtensionRef> = refs
        .iter()
        .map(|(root, file, symbol)| ExtensionRef {
            module: "test".into(),
            root: orion_dir().join(root),
            file: PathBuf::from(file),
            symbols: vec![symbol.to_string()],
        })
        .collect();
    orion_axl::load(&refs)
        .unwrap()
        .languages
        .into_iter()
        .map(|l| l.spec)
        .collect()
}

/// A language written in the test, from AXL source `src` exporting `lang`.
fn inline_language(src: &str) -> (tempfile::TempDir, Vec<LanguageSpec>) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lang.axl"), src).unwrap();
    let specs = orion_axl::load(&[ExtensionRef {
        module: "inline".into(),
        root: dir.path().to_path_buf(),
        file: PathBuf::from("lang.axl"),
        symbols: vec!["lang".into()],
    }])
    .unwrap()
    .languages
    .into_iter()
    .map(|l| l.spec)
    .collect();
    (dir, specs)
}

fn codes(codes: &[&str]) -> BTreeSet<String> {
    codes.iter().map(|c| c.to_string()).collect()
}

fn write_tree(root: &Path, files: &[(&str, &str)]) {
    for (p, c) in files {
        let p = root.join(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, c).unwrap();
    }
}

fn read_tree(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let rel = p
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, std::fs::read_to_string(&p).unwrap_or_default());
            }
        }
    }
    out
}

fn options(root: &Path) -> Options {
    Options {
        work_dir: root.to_path_buf(),
        repo_root: Some(root.to_path_buf()),
        log_prefix: "generate: ".into(),
        jobs: 1,
        ..Options::default()
    }
}

/// Runs each case of `orion/extensions/<ext>/testdata`: `X.in` files are
/// inputs `X`, `X.out` files what `X` must be after a fix run, other files
/// inputs that must not change. The run may create no other file. Each case
/// runs serially, then again on four threads with the listing started ahead
/// of the run ([`orion_core::Prefetch`]), which must write the same.
fn run_testdata(ext: &str, specs: &[LanguageSpec]) {
    let testdata = orion_dir().join("extensions").join(ext).join("testdata");
    let mut cases: Vec<_> = std::fs::read_dir(&testdata)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    cases.sort();
    assert!(!cases.is_empty());
    for case in cases {
        for parallel in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            let mut want = BTreeMap::new();
            for (rel, content) in read_tree(&case) {
                if let Some(input) = rel.strip_suffix(".in") {
                    write_tree(&root, &[(input, &content)]);
                } else if let Some(output) = rel.strip_suffix(".out") {
                    want.insert(output.to_owned(), content);
                } else {
                    write_tree(&root, &[(&rel, &content)]);
                    want.insert(rel, content);
                }
            }
            let mut opts = options(&root);
            if parallel {
                opts.jobs = 4;
                opts.prefetch = Some(orion_core::Prefetch::start(&opts));
            }
            let out = run(specs, &opts);
            assert_eq!(out.exit_code, 0, "{}: {}", case.display(), out.stderr);
            let got = read_tree(&root);
            for (path, content) in &want {
                assert_eq!(got.get(path), Some(content), "{}: {path}", case.display());
            }
            let extra: Vec<&String> = got.keys().filter(|p| !want.contains_key(*p)).collect();
            assert!(
                extra.is_empty(),
                "{}: unexpected files {extra:?}",
                case.display()
            );
        }
    }
}

#[test]
fn visibility_testdata() {
    let specs = repo_languages(&[("extensions/visibility", "visibility.axl", "visibility")]);
    run_testdata("visibility", &specs);
}

#[test]
fn go_testdata() {
    let specs = repo_languages(&[("extensions/go", "go.axl", "go")]);
    run_testdata("go", &specs);
}

#[test]
fn proto_testdata() {
    let specs = repo_languages(&[("extensions/proto", "proto.axl", "proto")]);
    run_testdata("proto", &specs);
}

#[test]
fn bzl_testdata() {
    let specs = repo_languages(&[("extensions/bzl", "bzl.axl", "bzl")]);
    run_testdata("bzl", &specs);
}

#[test]
fn python_testdata() {
    let specs = repo_languages(&[("extensions/python", "python.axl", "python")]);
    run_testdata("python", &specs);
}

#[test]
fn buf_testdata() {
    let specs = repo_languages(&[
        ("extensions/proto", "proto.axl", "proto"),
        ("extensions/buf", "buf.axl", "buf"),
    ]);
    run_testdata("buf", &specs);
}

/// With buf before proto, as aspect-gazelle's runner orders them, buf sets
/// proto's `strip_import_prefix` for the module root and the directories
/// below it, before the module root's own directives, which still win; the
/// parent directory and the module root's siblings keep theirs.
#[test]
fn a_language_sets_a_later_languages_config_for_its_directory() {
    let specs = repo_languages(&[
        ("extensions/buf", "buf.axl", "buf"),
        ("extensions/proto", "proto.axl", "proto"),
    ]);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let proto = |pkg: &str| format!("syntax = \"proto3\";\n\npackage {pkg};\n");
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            (
                "buf.yaml",
                "version: v2\nmodules:\n  - path: m\n  - path: n\n",
            ),
            ("root.proto", &proto("root")),
            ("m/v1/m.proto", &proto("m.v1")),
            (
                "n/BUILD.bazel",
                "# gazelle:proto_strip_import_prefix /n/v1\n",
            ),
            ("n/v1/n.proto", &proto("n.v1")),
            ("z/z.proto", &proto("z")),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let got = read_tree(&root);
    let strip = |rel: &str| {
        got[rel]
            .lines()
            .find_map(|l| l.trim().strip_prefix("strip_import_prefix = "))
            .map(str::to_owned)
    };
    assert_eq!(strip("m/v1/BUILD.bazel").as_deref(), Some("\"/m\","));
    assert_eq!(strip("n/v1/BUILD.bazel").as_deref(), Some("\"/n/v1\","));
    assert_eq!(strip("BUILD.bazel"), None);
    assert_eq!(strip("z/BUILD.bazel"), None);
}

#[test]
fn kotlin_testdata() {
    let specs = repo_languages(&[("extensions/kotlin", "kotlin.axl", "kotlin")]);
    run_testdata("kotlin", &specs);
}

#[test]
fn kotlin_fails_on_a_bad_lock_file_or_an_invalid_directive_and_writes_nothing() {
    let specs = repo_languages(&[("extensions/kotlin", "kotlin.axl", "kotlin")]);
    for (files, want, code) in [
        (
            vec![(
                "maven_install.json",
                r#"{"version": "2", "artifacts": {"short": {"version": "1"}}, "packages": {"short": ["a"]}}"#,
            )],
            r#"invalid Maven coordinate "short:1""#,
            "kotlin/maven-lockfile-unparsable",
        ),
        (
            vec![("BUILD.bazel", "# gazelle:kotlin maybe\n")],
            "Invalid directive kotlin enabled/disabled value: maybe",
            "kotlin/invalid-directive",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(&root, &[("MODULE.bazel", ""), ("a/A.kt", "package a\n")]);
        write_tree(&root, &files);
        let out = run(&specs, &options(&root));
        assert_eq!(out.exit_code, 1, "{}", out.stderr);
        assert!(out.stderr.contains(want), "{}", out.stderr);
        assert_eq!(out.failure_codes, codes(&[code]));
        assert!(!root.join("a/BUILD.bazel").exists());
    }
}

/// Messages quote what they refuse as their reference's `%q` does, keeping
/// the printable non-ASCII characters Starlark's `%r` escapes: JS with the
/// Unicode 17.0.0 tables of Go 1.27, which aspect-gazelle is built with (it
/// keeps U+1C89, U+2427 and U+20C1), Go with Gazelle v2's Unicode 15.0.0
/// (which escapes U+20C1). bzl logs a load it cannot resolve as the skylib
/// plugin's `log.Printf` does, after the log prefix.
#[test]
fn messages_quote_as_their_references_go_does() {
    let js = repo_languages(&[("extensions/js", "js.axl", "js")]);
    let go = repo_languages(&[("extensions/go", "go.axl", "go")]);
    let bzl = repo_languages(&[("extensions/bzl", "bzl.axl", "bzl")]);
    let ts = ("x.ts", "export const x = 1;\n");
    let cases: [(&[LanguageSpec], Vec<(&str, &str)>, i32, &str, &[&str]); 6] = [
        (
            &js,
            vec![
                ts,
                (
                    "BUILD.bazel",
                    "# gazelle:js_visibility //a:b\u{1c89}\u{2427}\u{20c1}\n",
                ),
            ],
            1,
            "Invalid js_visibility: invalid label \"//a:b\u{1c89}\u{2427}\u{20c1}\" for visibility: label parse error: name has invalid characters: \"//a:b\u{1c89}\u{2427}\u{20c1}\"",
            &["js/invalid-directive"],
        ),
        (
            &js,
            vec![ts, ("BUILD.bazel", "# gazelle:js_proto \u{e9}x\u{ad}\n")],
            1,
            "Invalid js_proto value: \"\u{e9}x\\u00ad\" (expected enabled, disabled, or aspect)",
            &["js/invalid-directive"],
        ),
        (
            &js,
            vec![
                ts,
                (
                    "BUILD.bazel",
                    "# gazelle:js_tsconfig_ignore \u{e9}t\u{e9}\n",
                ),
            ],
            0,
            "Unknown ts_project attribute to ignore: \"\u{e9}t\u{e9}\"\n",
            &[],
        ),
        (
            &js,
            vec![("caf\u{e9}.ts", "import \"./n\u{e9}e\";\n")],
            1,
            "Import \"./n\u{e9}e\" from \"caf\u{e9}.ts\" is an unknown js dependency",
            &["js/unknown-dependency"],
        ),
        (
            &go,
            vec![
                ("g.go", "package g\n"),
                (
                    "BUILD.bazel",
                    "# gazelle:go_naming_convention \u{e9}\u{20c1}\n",
                ),
            ],
            0,
            "\ngenerate: unknown naming convention \"\u{e9}\\u20c1\"\n",
            &[],
        ),
        (
            &bzl,
            vec![("a/a.bzl", "load(\":missing.bzl\", \"x\")\n")],
            0,
            "\ngenerate: //a: \":missing.bzl\" (//a:missing.bzl) was not found in dependency index.",
            &[],
        ),
    ];
    for (specs, files, code, want, failure_codes) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(&root, &[("MODULE.bazel", "")]);
        write_tree(&root, &files);
        let out = run(specs, &options(&root));
        let stderr = format!("\n{}", out.stderr);
        assert_eq!(out.exit_code, code, "{stderr}");
        assert!(stderr.contains(want), "want {want:?} in:{stderr}");
        assert_eq!(out.failure_codes, codes(failure_codes), "{stderr}");
    }
}

/// Messages name a rule of a package a label parser refuses, here a
/// non-ASCII one, from the label the index holds: Kotlin's ambiguous
/// import with the module name, as aspect-gazelle prints Gazelle's label
/// values, and Orion's own JS validation error for a provider lacking the
/// imported file without it, as for any package.
#[test]
fn messages_name_rules_of_non_ascii_packages() {
    let kotlin = repo_languages(&[("extensions/kotlin", "kotlin.axl", "kotlin")]);
    let js = repo_languages(&[("extensions/js", "js.axl", "js")]);
    let cases = [
        (
            &kotlin,
            vec![
                ("caf\u{e9}/Lib.kt", "package x.lib\n\nclass Lib\n"),
                ("th\u{e9}/Other.kt", "package x.lib\n\nclass Other\n"),
                (
                    "app/Helper.kt",
                    "package x.app\n\nimport x.lib.Other\n\nclass Helper(val o: Other)\n",
                ),
            ],
            "resolved to multiple targets (@m//caf\u{e9}, @m//th\u{e9})",
            "kotlin/ambiguous-import",
        ),
        (
            &js,
            vec![
                (
                    "caf\u{e9}/BUILD.bazel",
                    "load(\"@aspect_rules_ts//ts:defs.bzl\", \"ts_project\")\n\nts_project(\n    name = \"caf\u{e9}\",\n    # keep\n    srcs = [\"index.ts\"],\n)\n",
                ),
                (
                    "caf\u{e9}/index.ts",
                    "import data from \"./data.json\";\n\nexport const lib = data;\n",
                ),
                ("caf\u{e9}/data.json", "{}\n"),
                (
                    "app/main.ts",
                    "import data from \"../caf\u{e9}/data.json\";\n\nexport const app = data;\n",
                ),
            ],
            ": //caf\u{e9}'s kept srcs don't hold data.json; add it to //caf\u{e9}'s srcs",
            "js/provider-lacks-file",
        ),
    ];
    for (specs, files, want, code) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(&root, &[("MODULE.bazel", "module(name = \"m\")\n")]);
        write_tree(&root, &files);
        let out = run(specs, &options(&root));
        assert_eq!(out.exit_code, 1, "{}", out.stderr);
        assert!(
            out.stderr.contains(want),
            "want {want:?} in:\n{}",
            out.stderr
        );
        assert_eq!(out.failure_codes, codes(&[code]), "{}", out.stderr);
    }
}

/// `ctx.relative` and `ctx.is_self` read the label `//p:` of a rule the core
/// names with an empty name, from that rule and from one in another package.
#[test]
fn relative_and_is_self_take_a_core_label_with_an_empty_name() {
    let (_dir, specs) = inline_language(
        r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    if ctx.rel in ["p", "q"]:
        ctx.targets.add("lib", "" if ctx.rel == "p" else "b", attrs = {"srcs": ["x"]})

def _resolve(ctx, rule):
    rule.set_attr("deps", [ctx.relative("//p:")])
    rule.set_attr("is_self", ctx.is_self("//p:"))

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lib", mergeable = ["srcs", "is_self"], resolve = ["deps"])],
    generate_rules = _generate_rules,
    resolve = _resolve,
)
"#,
    );
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(&root, &[("WORKSPACE", ""), ("p/x", ""), ("q/x", "")]);
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    for (dir, want) in [
        ("p", "is_self = True,\n    deps = [\":\"],"),
        ("q", "is_self = False,\n    deps = [\"//p:\"],"),
    ] {
        let build = std::fs::read_to_string(root.join(dir).join("BUILD.bazel")).unwrap();
        assert!(build.contains(want), "{dir}: {want} not in {build}");
    }
}

#[test]
fn go_takes_a_directory_named_like_a_source_for_no_source() {
    let go = repo_languages(&[("extensions/go", "go.axl", "go")]);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("repo");
    let target = tmp.path().join("target");
    std::fs::create_dir_all(&target).unwrap();
    write_tree(&root, &[("MODULE.bazel", ""), ("g.go", "package g\n")]);
    std::os::unix::fs::symlink(&target, root.join("bazel-x.go")).unwrap();
    std::os::unix::fs::symlink(&target, root.join("y.s")).unwrap();
    let root = root.canonicalize().unwrap();
    let out = run(&go, &options(&root));
    let stderr = format!("\n{}", out.stderr);
    assert_eq!(out.exit_code, 0, "{stderr}");
    assert!(out.failure_codes.is_empty(), "{stderr}");
    assert!(!stderr.contains("bazel-x.go"), "{stderr}");
    assert!(
        stderr.contains("y.s: error reading file: read y.s: is a directory"),
        "{stderr}"
    );
    let build = std::fs::read_to_string(root.join("BUILD.bazel")).unwrap();
    assert!(build.contains("\"g.go\""), "{build}");
    assert!(build.contains("\"y.s\""), "{build}");
    assert!(!build.contains("bazel-x.go"), "{build}");
}

#[test]
fn cc_testdata() {
    let specs = repo_languages(&[("extensions/cc", "cc.axl", "cc")]);
    run_testdata("cc", &specs);
}

/// Under `cc_parsing_errors error` and `cc_unresolved_deps error` the C/C++
/// language logs every package's errors in one block after everything else,
/// as gazelle_cc's `AfterResolvingDeps` does: one `Found N error(s):` line,
/// the sources that fail to parse (by absolute path) and then the includes
/// nothing provides, each in walk order. The parity fixtures
/// `orion-regressions/cc_failing_errors_*` hold the reference's output.
#[test]
fn cc_logs_the_errors_of_a_run_in_one_block() {
    let specs = repo_languages(&[("extensions/cc", "cc.axl", "cc")]);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("MODULE.bazel", ""),
            (
                "BUILD.bazel",
                "# gazelle:cc_unresolved_deps error\n# gazelle:cc_parsing_errors error\n",
            ),
            ("a/a.cc", "#include \"missing_a.h\"\n"),
            ("a/bad.cc", "#include missing_quote.h\"\n"),
            ("a/sub/s.cc", "#include \"missing_sub.h\"\n"),
            ("b/main.cc", "#include \"missing_b.h\"\nint main() {}\n"),
            ("c/c.cc", "#include q\"\n"),
            ("d/BUILD.bazel", "# gazelle:cc_unresolved_deps warn\n"),
            ("d/d.cc", "#include \"missing_d.h\"\n"),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 1, "{}", out.stderr);
    let root = root.display();
    let parse = "1:10: expected <system_include_path> or \"string literal\", got identifier";
    let missing = "could not find a library providing header";
    assert_eq!(
        out.stderr,
        format!(
            "generate: //d: {missing} - '#include \"missing_d.h\"' at d/d.cc:1\n\
             generate: Found 5 error(s):\n\
             generate:   {root}/a/bad.cc:{parse}\n\
             generate:   {root}/c/c.cc:{parse}\n\
             generate:   //a/sub: {missing} - '#include \"missing_sub.h\"' at a/sub/s.cc:1\n\
             generate:   //a: {missing} - '#include \"missing_a.h\"' at a/a.cc:1\n\
             generate:   //b:main: {missing} - '#include \"missing_b.h\"' at b/main.cc:1\n"
        )
    );
    for dir in ["a", "a/sub", "b", "c", "d"] {
        assert!(tmp.path().join(dir).join("BUILD.bazel").exists(), "{dir}");
    }
}

#[test]
fn generate_sees_its_directory_name_other_directories_and_alias_kinds() {
    let (_dir, specs) = inline_language(
        r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    if ctx.rel != "":
        return
    sub = ctx.dir("a")
    ctx.targets.add("info", ctx.dir_name, attrs = {
        "regular": sub.regular,
        "subdirs": sub.subdirs,
        "nested": ctx.dir("a/b").regular,
        "missing": ctx.dir("nope") == None,
        "alias": ctx.alias_kind("wrapper") or "",
        "plain": ctx.alias_kind("info") == None,
    })

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "info", mergeable = ["regular", "subdirs", "nested", "missing", "alias", "plain"])],
    generate_rules = _generate_rules,
)
"#,
    );
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("myrepo");
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("BUILD.bazel", "# gazelle:alias_kind wrapper info\n"),
            ("a/x.txt", ""),
            ("a/b/y.txt", ""),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let build = std::fs::read_to_string(root.join("BUILD.bazel")).unwrap();
    for want in [
        "name = \"myrepo\"",
        "regular = [\"x.txt\"]",
        "subdirs = [\"b\"]",
        "nested = [\"y.txt\"]",
        "missing = True",
        "alias = \"info\"",
        "plain = True",
    ] {
        assert!(build.contains(want), "{want} not in {build}");
    }
}

/// `ctx.dir(rel).build_file_name` is the file the walk found in `rel`, by
/// the `build_file_name` directives in effect there, also once a one-shot
/// run has taken that directory's parsed file to generate it.
#[test]
fn dir_names_the_build_file_the_walk_found() {
    let (_dir, specs) = inline_language(
        r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    if ctx.rel != "":
        return
    ctx.targets.add("info", "names", attrs = {
        "own": ctx.files.build_file_name,
        "a": ctx.dir("a").build_file_name,
        "custom": ctx.dir("a/b").build_file_name,
        "none": ctx.dir("c").build_file_name == None,
    })

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "info", mergeable = ["own", "a", "custom", "none"])],
    generate_rules = _generate_rules,
)
"#,
    );
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("BUILD.bazel", ""),
            ("a/BUILD.bazel", "# gazelle:build_file_name BUILD.custom\n"),
            ("a/b/BUILD.bazel", ""),
            ("a/b/BUILD.custom", ""),
            ("c/x.txt", ""),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let build = std::fs::read_to_string(root.join("BUILD.bazel")).unwrap();
    for want in [
        "own = \"BUILD.bazel\"",
        "a = \"BUILD.bazel\"",
        "custom = \"BUILD.custom\"",
        "none = True",
    ] {
        assert!(build.contains(want), "{want} not in {build}");
    }
}

#[test]
fn source_groups_skip_build_files_and_glob_excludes() {
    let (_dir, specs) = inline_language(
        r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    all = [s.path for s in ctx.sources.all]
    if all:
        ctx.targets.add("filegroup", "all", attrs = {"srcs": all})

lang = generate.language(
    name = "lang",
    api = 0,
    sources = {"all": generate.match.globs("**/*", exclude = ["**/*.gen"])},
    generate_rules = _generate_rules,
)
"#,
    );
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("myrepo");
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("BUILD.bazel", ""),
            ("a.txt", ""),
            ("b.gen", ""),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let build = std::fs::read_to_string(root.join("BUILD.bazel")).unwrap();
    assert!(
        build.contains("srcs = [\n        \"WORKSPACE\",\n        \"a.txt\",\n    ]"),
        "{build}"
    );
}

fn filegroup() -> Vec<LanguageSpec> {
    repo_languages(&[("parity/languages", "test_filegroup.axl", "test_filegroup")])
}

#[test]
fn diff_mode_prints_and_exits_1_and_print_mode_prints_everything() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(&root, &[("WORKSPACE", ""), ("a/x.txt", "")]);
    let out = run(
        &filegroup(),
        &Options {
            mode: Mode::Diff,
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 1, "{}", out.stderr);
    assert_eq!(out.failure_codes, codes(&["core/diff"]));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.starts_with("--- /dev/null\t1970-01-01 00:00:00.000000001 +0000\n+++ a/BUILD.bazel"),
        "{stdout}"
    );
    assert!(stdout.contains("\n+++ BUILD.bazel\t"), "{stdout}");
    assert!(!root.join("BUILD.bazel").exists());

    let out = run(
        &filegroup(),
        &Options {
            mode: Mode::Print,
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 0);
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(
        stdout.contains(&format!(">>> {}\n", root.join("a/BUILD.bazel").display())),
        "{stdout}"
    );
}

#[test]
fn only_the_given_directories_update_unless_recursive() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[("WORKSPACE", ""), ("a/x", ""), ("a/b/y", ""), ("c/z", "")],
    );
    let out = run(
        &filegroup(),
        &Options {
            dirs: vec!["a".into()],
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(root.join("a/BUILD.bazel").exists());
    assert!(!root.join("a/b/BUILD.bazel").exists());
    assert!(!root.join("c/BUILD.bazel").exists());
    assert!(!root.join("BUILD.bazel").exists());
    let out = run(
        &filegroup(),
        &Options {
            dirs: vec!["a".into()],
            recursive: Recursive::True,
            index: Index::All,
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(root.join("a/b/BUILD.bazel").exists());
    assert!(!root.join("c/BUILD.bazel").exists());
}

/// From `a/lnk`, a link to `b/c`, a directory argument and a relative
/// `repo_root` join the working directory as named, so `..` is `a`; a
/// relative `repo_config` is opened through the link's target, so `../cfg`
/// is `b/cfg`. The pinned Gazelle v2 does the same from `a/lnk` with `$PWD`
/// naming it: `update ..` writes `a/BUILD.bazel`, `-repo_root=.. .` fails
/// with `.: not a subdirectory of repo root <repo>/a`, and
/// `-repo_config=../cfg` reads `b/cfg`. Without a `repo_root`, the root is
/// looked for above the working directory as named: from a link outside
/// the repository to `a`, Gazelle finds none.
#[test]
fn paths_join_a_linked_working_directory_as_gazelle_joins_them() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("a/x", ""),
            ("a/cfg", "not starlark ((("),
            ("b/cfg", ""),
            ("b/c/z", ""),
        ],
    );
    std::os::unix::fs::symlink("../b/c", root.join("a/lnk")).unwrap();
    let lnk = root.join("a/lnk");
    let out = run(
        &filegroup(),
        &Options {
            dirs: vec!["..".into()],
            work_dir: lnk.clone(),
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(root.join("a/BUILD.bazel").exists());
    assert!(!root.join("b/BUILD.bazel").exists());

    let out = run(
        &filegroup(),
        &Options {
            dirs: vec![".".into()],
            work_dir: lnk.clone(),
            repo_root: Some("..".into()),
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 1);
    let error = format!(
        ".: not a subdirectory of repo root {}",
        root.join("a").display()
    );
    assert!(out.stderr.contains(&error), "{}", out.stderr);

    for (repo_config, exit_code) in [(PathBuf::from("../cfg"), 0), (root.join("a/cfg"), 1)] {
        let out = run(
            &filegroup(),
            &Options {
                dirs: vec![".".into()],
                work_dir: lnk.clone(),
                repo_config: Some(repo_config.clone()),
                ..options(&root)
            },
        );
        let path = repo_config.display();
        assert_eq!(out.exit_code, exit_code, "{path}: {}", out.stderr);
    }

    let outside = tempfile::tempdir().unwrap();
    let outside_lnk = outside.path().canonicalize().unwrap().join("lnk");
    std::os::unix::fs::symlink(root.join("a"), &outside_lnk).unwrap();
    let out = run(
        &filegroup(),
        &Options {
            work_dir: outside_lnk,
            repo_root: None,
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 1);
    assert!(
        out.stderr
            .contains("-repo_root not specified, and WORKSPACE cannot be found"),
        "{}",
        out.stderr
    );
}

/// A language of `lib` rules of each directory's `.src` files that reports
/// what `report.txt` names: a coded `info` line about a file and a coded
/// warning; that fails a directory holding `bad.src`; and whose `resolve`
/// reports an error.
const DIAGNOSING: &str = r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    srcs = sorted([s.path for s in ctx.sources.src])
    if "bad.src" in srcs:
        fail("bad source in " + ctx.rel, code = "bad-source")
    if "note.src" in srcs:
        ctx.report("info", "noted", path = ctx.rel + "/note.src", code = ["seen", "also-seen"])
        ctx.report("warning", "warned", code = "warned")
        ctx.report("info", "uncoded")
    if srcs:
        ctx.targets.add("lib", ctx.rel.split("/")[-1], attrs = {"srcs": srcs})

def _resolve(ctx, rule):
    ctx.report("error", "resolved", code = "resolved")

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lib", non_empty = ["srcs"], mergeable = ["srcs", "data"])],
    sources = {"src": generate.match.extensions(".src")},
    generate_rules = _generate_rules,
    resolve = _resolve,
)
"#;

/// A run's diagnostics: every coded message with its level and the
/// directory it is about, a report without a path about the directory or
/// rule package its callback runs for, each `resolve` call's report listed,
/// and the core's merge line among them; a critical error ends the run
/// before resolution reports anything.
#[test]
fn diagnostics_list_coded_messages_and_a_critical_error_stops_resolution() {
    use orion_core::failure::{Diagnostic, Level};
    let (_dir, specs) = inline_language(DIAGNOSING);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("a/note.src", ""),
            ("b/x.src", ""),
            (
                "b/BUILD.bazel",
                "lib(\n    name = \"b\",\n    srcs = [\"x.src\"],\n    data = glob([\"*.txt\"]),\n)\n",
            ),
        ],
    );
    let out = run(&specs, &options(&root));
    let d = |level, code: &str, subject: Option<&str>| Diagnostic {
        level,
        code: code.into(),
        subject: subject.map(str::to_owned),
    };
    assert_eq!(
        out.diagnostics,
        [
            d(Level::Error, "core/unmergeable-expression", Some("b")),
            d(Level::Error, "lang/resolved", Some("a")),
            d(Level::Error, "lang/resolved", Some("b")),
            d(Level::Warning, "lang/warned", Some("a")),
            d(Level::Info, "lang/also-seen", Some("a")),
            d(Level::Info, "lang/seen", Some("a")),
        ],
        "{}",
        out.stderr
    );
    assert_eq!(
        out.failure_codes,
        codes(&["core/unmergeable-expression", "lang/resolved"])
    );

    std::fs::write(root.join("b/bad.src"), "").unwrap();
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 1);
    assert!(!out.stderr.contains("resolved"), "{}", out.stderr);
    assert_eq!(out.failure_codes, codes(&["lang/bad-source"]));
}

#[test]
fn errors_fail_only_under_strict_or_as_aspect_gazelle_fails_and_a_failed_run_writes_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("BUILD.bazel", "# gazelle:no_such_directive x\n"),
            ("a/x", ""),
        ],
    );
    let out = run(&filegroup(), &options(&root));
    assert_eq!(out.exit_code, 0);
    assert!(
        out.stderr
            .contains("unknown directive: gazelle:no_such_directive"),
        "{}",
        out.stderr
    );
    assert_eq!(out.failure_codes, codes(&["core/unknown-directive"]));
    std::fs::remove_file(root.join("a/BUILD.bazel")).unwrap();
    let out = run(
        &filegroup(),
        &Options {
            strict: true,
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 1);
    assert!(!root.join("a/BUILD.bazel").exists());

    // aspect-gazelle's runner logs an unknown directive and goes on, fails on
    // a walk error, and stops at its removed `gitignore` directive.
    let aspect_gazelle = Options {
        aspect_gazelle: true,
        ..options(&root)
    };
    let out = run(&filegroup(), &aspect_gazelle);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(
        out.stderr
            .contains("unknown directive: gazelle:no_such_directive"),
        "{}",
        out.stderr
    );
    std::fs::remove_file(root.join("a/BUILD.bazel")).unwrap();
    std::fs::create_dir_all(root.join("c")).unwrap();
    std::fs::write(root.join("c/BUILD.bazel"), "filegroup(\n").unwrap();
    let out = run(&filegroup(), &aspect_gazelle);
    assert_eq!(out.exit_code, 1, "{}", out.stderr);
    assert_eq!(out.failure_codes, codes(&["core/build-file"]));
    assert!(!root.join("a/BUILD.bazel").exists());
    std::fs::remove_dir_all(root.join("c")).unwrap();
    std::fs::write(root.join("BUILD.bazel"), "# gazelle:gitignore enabled\n").unwrap();
    let out = run(&filegroup(), &aspect_gazelle);
    assert_eq!(out.exit_code, 1, "{}", out.stderr);
    assert!(
        out.stderr
            .contains("the # gazelle:gitignore directive has been removed (found in //)"),
        "{}",
        out.stderr
    );
    assert_eq!(out.failure_codes, codes(&["core/removed-directive"]));
    assert!(!root.join("a/BUILD.bazel").exists());
}

/// A language whose `resolve` reports an error of severity `failing` for
/// each `<name>.bad` source and gives the rule a dep for each other.
const FAILING: &str = r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    srcs = [s.path for s in ctx.sources.src]
    if srcs:
        ctx.targets.add("lib", ctx.rel.split("/")[-1] or "root", attrs = {"srcs": srcs})

def _resolve(ctx, rule):
    deps = []
    for s in rule.attr("srcs"):
        if s.endswith(".bad"):
            ctx.report("failing", "%s: cannot resolve %s" % (ctx.label, s), code = "bad-source")
        else:
            deps.append("//dep:" + s.removesuffix(".src"))
    rule.set_attr("deps", deps)

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lib", mergeable = ["srcs"], resolve = ["deps"])],
    sources = {"src": generate.match.extensions(".src", ".bad")},
    generate_rules = _generate_rules,
    resolve = _resolve,
)
"#;

/// An error of severity `failing` fails the run only once every file is
/// written, with or without `strict`, the rule keeping what did resolve;
/// a diff run prints every diff, logs the held errors and exits non-zero.
#[test]
fn a_failing_error_writes_every_file_then_fails_the_run() {
    let (_dir, specs) = inline_language(FAILING);
    for strict in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(
            &root,
            &[
                ("WORKSPACE", ""),
                ("a/ok.src", ""),
                ("a/x.bad", ""),
                ("b/fine.src", ""),
            ],
        );
        let out = run(
            &specs,
            &Options {
                strict,
                ..options(&root)
            },
        );
        assert_eq!(out.exit_code, 1, "strict = {strict}: {}", out.stderr);
        assert_eq!(out.failure_codes, codes(&["lang/bad-source"]));
        assert!(
            out.stderr.contains("generate: //a: cannot resolve x.bad\n"),
            "logged as a plain line: {}",
            out.stderr
        );
        let a = std::fs::read_to_string(root.join("a/BUILD.bazel")).unwrap();
        assert!(a.contains("deps = [\"//dep:ok\"]"), "{a}");
        assert!(root.join("b/BUILD.bazel").exists());

        std::fs::remove_file(root.join("b/BUILD.bazel")).unwrap();
        let out = run(
            &specs,
            &Options {
                mode: Mode::Diff,
                strict,
                ..options(&root)
            },
        );
        assert_eq!(out.exit_code, 1, "{}", out.stderr);
        assert_eq!(out.failure_codes, codes(&["core/diff", "lang/bad-source"]));
        assert!(
            out.stderr.contains("generate: //a: cannot resolve x.bad\n"),
            "a diff does not fail the run so that held errors go: {}",
            out.stderr
        );
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert!(stdout.contains("+++ b/BUILD.bazel"), "{stdout}");
        assert!(!root.join("b/BUILD.bazel").exists());
    }
}

/// A language's errors of severity `failing` are held back and logged
/// together right after its `on_finish`, which sees them as `ctx.failing`:
/// after every other line the run logs, those `generate_rules` reported before
/// those `resolve` did, each in walk order, as gazelle_cc logs the errors it
/// collects in `AfterResolvingDeps`.
#[test]
fn failing_errors_are_logged_together_after_on_finish() {
    let (_dir, specs) = inline_language(
        r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    srcs = [s.path for s in ctx.sources.src]
    for s in srcs:
        if s.endswith(".bad"):
            ctx.report("failing", "  generate %s/%s" % (ctx.rel, s))
    if srcs:
        ctx.targets.add("lib", ctx.rel.split("/")[-1], attrs = {"srcs": srcs})

def _resolve(ctx, rule):
    for s in rule.attr("srcs"):
        if s.endswith(".bad"):
            ctx.report("failing", "  resolve %s %s" % (ctx.label, s))
    ctx.report("info", "resolved %s" % ctx.label)

def _on_finish(ctx):
    ctx.report("info", "Found %d error(s):" % len(ctx.failing))

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lib", mergeable = ["srcs"])],
    sources = {"src": generate.match.extensions(".src", ".bad")},
    generate_rules = _generate_rules,
    resolve = _resolve,
    on_finish = _on_finish,
)
"#,
    );
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("a/x.bad", ""),
            ("a/sub/y.bad", ""),
            ("b/ok.src", ""),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 1, "{}", out.stderr);
    assert_eq!(
        out.stderr,
        "generate: resolved //a/sub\n\
         generate: resolved //a\n\
         generate: resolved //b\n\
         generate: Found 4 error(s):\n\
         generate:   generate a/sub/y.bad\n\
         generate:   generate a/x.bad\n\
         generate:   resolve //a/sub y.bad\n\
         generate:   resolve //a x.bad\n"
    );
}

/// The callbacks of [`holding_languages`]: `generate_rules` holds an error of
/// severity failing for every `.bad` file, and `on_finish` reports how many
/// it sees, after failing or reporting an error in its variants.
const HOLDING_LANGUAGES: &str = r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    for s in ctx.sources.src:
        ctx.report("failing", "  generate %s/%s" % (ctx.rel, s.path))

def _on_finish(ctx):
    ctx.report("info", "Found %d error(s):" % len(ctx.failing))

def _fail_on_finish(ctx):
    fail("on_finish failed")

def _error_on_finish(ctx):
    ctx.report("error", "on_finish error")
    _on_finish(ctx)

def _language(name, on_finish):
    return generate.language(
        name = name,
        api = 0,
        sources = {"src": generate.match.extensions(".bad")},
        generate_rules = _generate_rules,
        on_finish = on_finish,
    )
"#;

/// The languages `first` and `second` of [`HOLDING_LANGUAGES`], in that
/// order, `first`'s `on_finish` being `first_on_finish`: `_on_finish`,
/// `_fail_on_finish` or `_error_on_finish`.
fn holding_languages(first_on_finish: &str) -> (tempfile::TempDir, Vec<LanguageSpec>) {
    let dir = tempfile::tempdir().unwrap();
    let src = format!(
        "{HOLDING_LANGUAGES}\nfirst = _language(\"first\", {first_on_finish})\n\
         second = _language(\"second\", _on_finish)\n"
    );
    std::fs::write(dir.path().join("lang.axl"), src).unwrap();
    let specs = orion_axl::load(&[ExtensionRef {
        module: "inline".into(),
        root: dir.path().to_path_buf(),
        file: PathBuf::from("lang.axl"),
        symbols: vec!["first".into(), "second".into()],
    }])
    .unwrap()
    .languages
    .into_iter()
    .map(|l| l.spec)
    .collect();
    (dir, specs)
}

/// A run that fails logs none of the held errors of severity failing, as
/// Gazelle prints none of the errors a language collected when it ends on
/// a fatal error, and keeps their failure codes: a run that `strict` fails
/// on a BUILD file's syntax error before `on_finish`, and one in which a
/// language's `on_finish` fails, after which what later languages'
/// `on_finish` says is not reported either. The failure is logged with no
/// language prefix, as Gazelle's error handler logs an `OnFinish` error.
#[test]
fn a_failed_run_logs_no_held_failing_errors() {
    let tree: &[(&str, &str)] = &[("WORKSPACE", ""), ("a/x.bad", ""), ("b/y.bad", "")];

    let (_dir, specs) = holding_languages("_on_finish");
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(&root, tree);
    write_tree(&root, &[("zz/BUILD.bazel", "foo(\n")]);
    let out = run(
        &specs,
        &Options {
            strict: true,
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 1, "{}", out.stderr);
    assert_eq!(
        out.stderr,
        format!(
            "generate: {}/zz/BUILD.bazel:3:1: syntax error near EOF\n",
            root.display()
        )
    );
    assert!(
        out.failure_codes.contains("first/report-error"),
        "{:?}",
        out.failure_codes
    );

    let (_dir, specs) = holding_languages("_fail_on_finish");
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(&root, tree);
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 1, "{}", out.stderr);
    assert!(
        out.stderr
            .contains("generate: : critical: language `first`: on_finish failed: "),
        "{}",
        out.stderr
    );
    for absent in ["generate a/x.bad", "generate b/y.bad", "Found"] {
        assert!(!out.stderr.contains(absent), "{absent}: {}", out.stderr);
    }
    assert!(
        out.failure_codes.contains("second/report-error"),
        "{:?}",
        out.failure_codes
    );
}

/// Under `strict`, an error one language's `on_finish` reports fails the
/// run but stops neither later languages' `on_finish` nor the logging of
/// any language's held errors, as Gazelle v2 calls every language's
/// `OnFinish` unless one returns a critical error. The error names no
/// language, as Gazelle's error handler logs an `OnFinish` error.
#[test]
fn an_on_finish_error_under_strict_lets_every_language_finish() {
    let (_dir, specs) = holding_languages("_error_on_finish");
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[("WORKSPACE", ""), ("a/x.bad", ""), ("b/y.bad", "")],
    );
    let out = run(
        &specs,
        &Options {
            strict: true,
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 1, "{}", out.stderr);
    let found = "Found 2 error(s):\ngenerate:   generate a/x.bad\ngenerate:   generate b/y.bad\n";
    assert_eq!(
        out.stderr,
        format!("generate: on_finish error\ngenerate: {found}generate: {found}")
    );
}

/// The C/C++ language's tree of `orion-regressions/cc_failing_errors_unresolved_only`.
const CC_UNRESOLVED_ONLY: &[(&str, &str)] = &[
    ("MODULE.bazel", ""),
    ("BUILD.bazel", "# gazelle:cc_unresolved_deps error\n"),
    ("a/a.h", "#include \"missing_a_h.h\"\n"),
    ("a/a.cc", "#include \"a.h\"\n#include \"missing_a_cc.h\"\n"),
    (
        "a/a_test.cc",
        "#include \"missing_test.h\"\nint main() {}\n",
    ),
    ("a/bad.cc", "#include missing_quote.h\"\n"),
    ("a/sub/s.cc", "#include \"missing_sub.h\"\n"),
    ("a/sub/sbad.cc", "#include q\"\n"),
    ("b/bad2.cc", "#include oops\"\n"),
    ("b/main.cc", "#include \"missing_b.h\"\nint main() {}\n"),
    ("c/c.cc", "#include \"zz.h\n"),
    ("d/BUILD.bazel", "# gazelle:cc_unresolved_deps warn\n"),
    ("d/d.cc", "#include \"missing_d.h\"\n"),
];

/// Under `strict`, a file the run cannot write fails the run but lets it
/// write the others and call `on_finish`, so the C/C++ language still logs
/// gazelle_cc's `Found N error(s):` block, as Gazelle v2's error handler
/// goes on after an error while it emits: a fix that cannot write
/// `d/BUILD.bazel`, read-only or, on macOS, immutable (`chflags uchg`,
/// `EPERM`), and a diff that cannot write its patch file, named by the
/// flag's path joined to the working directory and cleaned, through a link
/// the working directory is named by. The pinned `gazelle -strict` logs
/// the same lines (`gazelle: ` for `generate: `).
#[test]
fn a_write_error_under_strict_still_logs_the_held_errors() {
    use std::os::unix::fs::PermissionsExt;
    let specs = repo_languages(&[("extensions/cc", "cc.axl", "cc")]);
    let block = |error: &str| {
        let missing = "could not find a library providing header";
        format!(
            "generate: //d: {missing} - '#include \"missing_d.h\"' at d/d.cc:1\n\
             generate: {error}\n\
             generate: Found 5 error(s):\n\
             generate:   //a/sub: {missing} - '#include \"missing_sub.h\"' at a/sub/s.cc:1\n\
             generate:   //a: {missing} - '#include \"missing_a_h.h\"' at a/a.h:1\n\
             generate:   //a: {missing} - '#include \"missing_a_cc.h\"' at a/a.cc:2\n\
             generate:   //a:a_test: {missing} - '#include \"missing_test.h\"' at a/a_test.cc:1\n\
             generate:   //b:main: {missing} - '#include \"missing_b.h\"' at b/main.cc:1\n"
        )
    };
    let strict = |root: &Path| Options {
        strict: true,
        ..options(root)
    };

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(&root, CC_UNRESOLVED_ONLY);
    let links = tempfile::tempdir().unwrap();
    let link = links.path().canonicalize().unwrap().join("lnk");
    std::os::unix::fs::symlink(&root, &link).unwrap();
    for (work_dir, patch) in [
        (&root, "MODULE.bazel/x.patch"),
        (&root, "./MODULE.bazel/x.patch"),
        (&root, "sub/../MODULE.bazel/x.patch"),
        (&link, "MODULE.bazel/x.patch"),
    ] {
        let out = run(
            &specs,
            &Options {
                mode: Mode::Diff,
                patch: Some(PathBuf::from(patch)),
                work_dir: work_dir.clone(),
                ..strict(&root)
            },
        );
        let error = format!(
            "open {}/MODULE.bazel/x.patch: not a directory",
            work_dir.display()
        );
        assert_eq!(out.stderr, block(&error), "{patch}");
        assert_eq!(out.exit_code, 1);
        assert!(
            out.failure_codes.contains("core/emit"),
            "{:?}",
            out.failure_codes
        );
    }

    #[cfg(target_os = "macos")]
    {
        /// Clears the user immutable flag `chflags uchg` set on its path.
        struct Immutable(PathBuf);
        impl Drop for Immutable {
            fn drop(&mut self) {
                let _ = std::process::Command::new("chflags")
                    .arg("nouchg")
                    .arg(&self.0)
                    .status();
            }
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(&root, CC_UNRESOLVED_ONLY);
        let locked = Immutable(root.join("d/BUILD.bazel"));
        let status = std::process::Command::new("chflags")
            .arg("uchg")
            .arg(&locked.0)
            .status()
            .unwrap();
        assert!(status.success());
        let out = run(&specs, &strict(&root));
        let error = format!("open {}: operation not permitted", locked.0.display());
        assert_eq!(out.stderr, block(&error));
        assert_eq!(out.exit_code, 1);
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(&root, CC_UNRESOLVED_ONLY);
    let ro = root.join("d/BUILD.bazel");
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o444)).unwrap();
    if std::fs::OpenOptions::new().write(true).open(&ro).is_ok() {
        eprintln!("skipped the fix: a user who can write a read-only file runs this test");
        return;
    }
    let out = run(&specs, &strict(&root));
    let error = format!("open {}: permission denied", ro.display());
    assert_eq!(out.stderr, block(&error));
    assert_eq!(out.exit_code, 1);
    for dir in ["a", "a/sub", "b", "c"] {
        assert!(root.join(dir).join("BUILD.bazel").exists(), "{dir}");
    }
}

#[test]
fn a_gitignore_file_that_cannot_be_read_is_printed_and_logged_as_aspect_gazelle_reports_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[("WORKSPACE", ""), ("a/x.txt", ""), ("sub/.gitignore/x", "")],
    );
    let out = run(
        &filegroup(),
        &Options {
            aspect_gazelle: true,
            gitignore: true,
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let line = format!(
        "Failed to read sub/.gitignore: read {}/sub/.gitignore: is a directory\n",
        root.display()
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), line);
    let logged: Vec<_> = out
        .stderr
        .lines()
        .filter(|l| l.contains(".gitignore"))
        .collect();
    assert!(
        matches!(logged[..], [l] if l.ends_with(line.trim_end())),
        "{}",
        out.stderr
    );
}

#[test]
fn a_failing_callback_is_critical() {
    let (_dir, specs) = inline_language(
        r#"load("@aspect//generate/api.axl", "generate")
def _generate_rules(ctx):
    print("about to fail in " + ctx.rel)
    fail("boom")
lang = generate.language(name = "lang", api = 0, generate_rules = _generate_rules)
"#,
    );
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(&root, &[("WORKSPACE", "")]);
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 1);
    assert!(out.stderr.contains("about to fail in \n"), "{}", out.stderr);
    assert!(out.stderr.contains(": critical: lang"), "{}", out.stderr);
    assert!(out.stderr.contains("boom"), "{}", out.stderr);
    assert_eq!(out.failure_codes, codes(&["lang/callback-error"]));
}

/// A failure's codes name its causes: `fail()`'s `code`, one or a list,
/// and `ctx.report`'s on an error, or `report-error` when it gives none,
/// each qualified with the language; a warning's code is no failure's. The
/// message reads as without codes, and a code that is not lowercase words
/// joined by `-` is refused.
#[test]
fn failure_codes_name_the_causes_a_language_gives() {
    let (_dir, specs) = inline_language(
        r#"load("@aspect//generate/api.axl", "generate")
def _generate_rules(ctx):
    if ctx.rel == "warn":
        ctx.report("warning", "just a warning", code = "harmless")
    if ctx.rel == "error":
        ctx.report("error", "an error", code = "bad-input")
    if ctx.rel == "uncoded":
        ctx.report("error", "an uncoded error")
    if ctx.rel == "uncoded-failing":
        ctx.report("failing", "an uncoded failing error")
    if ctx.rel == "one":
        fail("one cause", code = "first-cause")
    if ctx.rel == "two":
        fail("two causes", code = ["second-cause", "first-cause"])
    if ctx.rel == "invalid":
        fail("no", code = "Not_A_Code")
lang = generate.language(name = "lang", api = 0, generate_rules = _generate_rules)
"#,
    );
    for (dir, strict, exit, want, message) in [
        ("warn", true, 0, &[][..], "just a warning"),
        ("error", false, 0, &["lang/bad-input"][..], "an error"),
        ("error", true, 1, &["lang/bad-input"][..], "an error"),
        (
            "uncoded",
            false,
            0,
            &["lang/report-error"][..],
            "an uncoded error",
        ),
        (
            "uncoded",
            true,
            1,
            &["lang/report-error"][..],
            "an uncoded error",
        ),
        (
            "uncoded-failing",
            false,
            1,
            &["lang/report-error"][..],
            "an uncoded failing error",
        ),
        (
            "one",
            false,
            1,
            &["lang/first-cause"][..],
            "fail: one cause",
        ),
        (
            "two",
            false,
            1,
            &["lang/first-cause", "lang/second-cause"][..],
            "fail: two causes",
        ),
        (
            "invalid",
            false,
            1,
            &["lang/callback-error"][..],
            "invalid failure code \"Not_A_Code\"",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(&root, &[("WORKSPACE", ""), (&format!("{dir}/x"), "")]);
        let out = run(
            &specs,
            &Options {
                strict,
                ..options(&root)
            },
        );
        assert_eq!(out.exit_code, exit, "{dir}: {}", out.stderr);
        assert_eq!(out.failure_codes, codes(want), "{dir}: {}", out.stderr);
        assert!(out.stderr.contains(message), "{dir}: {}", out.stderr);
    }
}

#[test]
fn a_failing_configure_stops_the_run_before_generate() {
    let (_dir, specs) = inline_language(
        r#"load("@aspect//generate/api.axl", "generate")
def _configure(ctx):
    print("configuring " + ctx.rel)
    if ctx.rel == "b":
        fail("boom")
def _generate_rules(ctx):
    print("generating " + ctx.rel)
lang = generate.language(name = "lang", api = 0, configure = _configure, generate_rules = _generate_rules)
"#,
    );
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(&root, &[("WORKSPACE", ""), ("a/x", ""), ("b/x", "")]);
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 1);
    assert!(out.stderr.contains("configuring b\n"), "{}", out.stderr);
    assert_eq!(
        out.stderr.matches(": critical: lang").count(),
        1,
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("configure failed"), "{}", out.stderr);
    assert!(out.stderr.contains("boom"), "{}", out.stderr);
    assert!(!out.stderr.contains("generating"), "{}", out.stderr);
    assert!(!out.stderr.contains("the driver failed"), "{}", out.stderr);
    assert!(!root.join("BUILD.bazel").exists());
}

const LIBRARY: &str = r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    srcs = [s.path for s in ctx.sources.src]
    if not srcs:
        return
    deps = []
    for s in srcs:
        if s.startswith("use_"):
            deps.append(generate.Import("lang", s.removeprefix("use_").removesuffix(".src")))
    name = ctx.rel.split("/")[-1] if ctx.rel else "root"
    ctx.targets.add(
        "lib",
        name,
        attrs = {"srcs": srcs, "deps": deps},
        provides = [generate.Symbol("lang", name)],
    )

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(
        name = "lib",
        loaded_from = "@rules_lang//:defs.bzl",
        non_empty = ["srcs"],
        mergeable = ["srcs"],
        resolve = ["deps"],
    )],
    sources = {"src": generate.match.extensions(".src")},
    generate_rules = _generate_rules,
)
"#;

/// An existing value the merge cannot merge is an error, as in Gazelle v2:
/// the run logs it with the reason, a rule's errors in one message, and
/// fails under `strict`, writing nothing. aspect-gazelle's Gazelle v1 core
/// logs a line without the reason instead, and goes on under `strict`.
#[test]
fn an_unmergeable_value_is_an_error_that_fails_under_strict() {
    let (_dir, specs) = inline_language(LIBRARY);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let build = "load(\"@rules_lang//:defs.bzl\", \"lib\")\n\nlib(\n    name = \"a\",\n    srcs = f(),\n)\n";
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("a/a.src", ""),
            ("a/BUILD.bazel", build),
            ("b/b.src", ""),
        ],
    );
    let path = root.join("a/BUILD.bazel");
    let line = format!(
        ": {}:5.12-5.15: could not merge expression: expression could not be matched: callee other than select or wrong number of args\n",
        path.display()
    );
    let strict = Options {
        strict: true,
        ..options(&root)
    };
    let out = run(&specs, &strict);
    assert_eq!(out.exit_code, 1, "{}", out.stderr);
    assert!(out.stderr.contains(&line), "{}", out.stderr);
    assert_eq!(out.failure_codes, codes(&["core/unmergeable-expression"]));
    assert!(!root.join("b/BUILD.bazel").exists());

    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(out.stderr.contains(&line), "{}", out.stderr);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), build);
    assert!(root.join("b/BUILD.bazel").exists());

    std::fs::remove_file(root.join("b/BUILD.bazel")).unwrap();
    let out = run(
        &specs,
        &Options {
            aspect_gazelle: true,
            ..strict
        },
    );
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(
        out.stderr.contains(&format!(
            ": {}:5.12-5.15: could not merge expression\n",
            path.display()
        )),
        "{}",
        out.stderr
    );
    assert!(out.failure_codes.is_empty(), "{:?}", out.failure_codes);
    assert!(root.join("b/BUILD.bazel").exists());
}

/// A directive above a statement the run deletes, here a load nothing uses
/// any more, stays in its place, as in Gazelle 2.0.0-beta.3; under
/// aspect-gazelle's Gazelle v1 core it goes with the statement.
#[test]
fn a_deleted_statement_keeps_its_directives_except_under_aspect_gazelle() {
    let (_dir, specs) = inline_language(LIBRARY);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let build = "# gazelle:exclude gen\nload(\"@rules_lang//:defs.bzl\", \"lib\")\n";
    write_tree(&root, &[("WORKSPACE", ""), ("a/BUILD.bazel", build)]);
    let path = root.join("a/BUILD.bazel");
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# gazelle:exclude gen\n"
    );

    std::fs::write(&path, build).unwrap();
    let out = run(
        &specs,
        &Options {
            aspect_gazelle: true,
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
}

#[test]
fn imports_resolve_through_the_index_and_overrides() {
    let (_dir, specs) = inline_language(LIBRARY);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            (
                "MODULE.bazel",
                "bazel_dep(name = \"rules_lang\", version = \"1\", repo_name = \"my_rules\")\n",
            ),
            (
                "BUILD.bazel",
                "# gazelle:resolve lang ext //third_party:ext\n",
            ),
            ("a/a.src", ""),
            ("b/b.src", ""),
            ("b/use_a.src", ""),
            ("b/use_ext.src", ""),
            ("b/use_missing.src", ""),
        ],
    );
    let out = run(
        &specs,
        &Options {
            index: Index::All,
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(root.join("b/BUILD.bazel")).unwrap(),
        r#"load("@my_rules//:defs.bzl", "lib")

lib(
    name = "b",
    srcs = [
        "b.src",
        "use_a.src",
        "use_ext.src",
        "use_missing.src",
    ],
    deps = [
        "//a",
        "//third_party:ext",
    ],
)
"#
    );
    let again = run(
        &specs,
        &Options {
            mode: Mode::Diff,
            index: Index::All,
            ..options(&root)
        },
    );
    assert_eq!(
        (again.exit_code, again.stdout.len()),
        (0, 0),
        "a fixed tree has no diff"
    );
}

/// `ctx.find` fails with the failure code of what a deferred provider
/// meets: `ambiguous-import` when its import of one rule resolves to
/// several, `import-cycle` when deferred providers import each other.
#[test]
fn ctx_find_failures_name_their_cause() {
    let (_dir, specs) = inline_language(
        r#"load("@aspect//generate/api.axl", "generate")
load("@aspect//generate/resolve.axl", "resolution")

def _generate_rules(ctx):
    for f in ctx.sources.src:
        name, ext = f.path.rsplit(".", 1)
        if ext == "lib":
            ctx.targets.add("lib", name + "_" + ctx.rel, provides = [generate.Symbol("x", name)])
        elif ext == "reexport":
            sym, lang, imp = name.split("--")
            ctx.targets.provide(generate.Import(lang, imp), [generate.Symbol("y", sym)])
        else:
            ctx.targets.add("use", "use_" + name, attrs = {"dep": generate.Import("y", name)})

def _resolve(ctx, rule):
    resolution.resolve_rule(ctx, rule)

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lib"), generate.kind(name = "use", resolve = ["dep"])],
    sources = {"src": generate.match.extensions(".lib", ".reexport", ".use")},
    generate_rules = _generate_rules,
    resolve = _resolve,
)
"#,
    );
    for (files, code, message) in [
        (
            &[
                ("a/dup.lib", ""),
                ("b/dup.lib", ""),
                ("r/s--x--dup.reexport", ""),
                ("c/s.use", ""),
            ][..],
            "lang/ambiguous-import",
            "which several rules provide",
        ),
        (
            &[
                ("r/ping--y--pong.reexport", ""),
                ("r/pong--y--ping.reexport", ""),
                ("c/ping.use", ""),
            ][..],
            "lang/import-cycle",
            "deferred providers form an import cycle",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(&root, &[("WORKSPACE", "")]);
        write_tree(&root, files);
        let out = run(
            &specs,
            &Options {
                index: Index::All,
                ..options(&root)
            },
        );
        assert_eq!(out.exit_code, 1, "{code}: {}", out.stderr);
        assert_eq!(out.failure_codes, codes(&[code]), "{}", out.stderr);
        assert!(out.stderr.contains(message), "{code}: {}", out.stderr);
    }
}

#[test]
fn map_kind_renames_rules_and_loads_the_replacement() {
    let (_dir, specs) = inline_language(LIBRARY);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            (
                "BUILD.bazel",
                "# gazelle:map_kind lib my_lib //tools:lib.bzl\n",
            ),
            ("a/a.src", ""),
            (
                "w/BUILD.bazel",
                "# gazelle:alias_kind wrapped_lib lib\n\nwrapped_lib(\n    name = \"w\",\n    srcs = [\"gone.src\"],\n)\n",
            ),
            ("w/w.src", ""),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(root.join("a/BUILD.bazel")).unwrap(),
        "load(\"//tools:lib.bzl\", \"my_lib\")\n\nmy_lib(\n    name = \"a\",\n    srcs = [\"a.src\"],\n)\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("w/BUILD.bazel")).unwrap(),
        "# gazelle:alias_kind wrapped_lib lib\n\nwrapped_lib(\n    name = \"w\",\n    srcs = [\"w.src\"],\n)\n"
    );
}

/// Generates a `lib` named `n` from a directory's `.src` files, but over an
/// existing rule named `n` the query calls `unmanaged`, and a `report` whose
/// `state` is what the ownership query says the merge does with the
/// `assets` of the existing rule named `n`.
const OWNERSHIP_REPORTER: &str = r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    srcs = [s.path for s in ctx.sources.src]
    if not srcs:
        return
    state = None
    for r in ctx.build_file.rules if ctx.build_file else []:
        if r.name == "n":
            state = r.ownership("assets").state
            ctx.targets.add("report", "report", attrs = {"state": state})
    if state != "unmanaged":
        ctx.targets.add("lib", "n", attrs = {"srcs": srcs})

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [
        generate.kind(name = "lib", non_empty = ["srcs"], mergeable = ["srcs", "assets"]),
        generate.kind(name = "report", mergeable = ["state"]),
    ],
    sources = {"src": generate.match.extensions(".src")},
    generate_rules = _generate_rules,
)
"#;

/// The ownership query answers for an existing rule with the kind info the
/// merge uses for it, through chains of `map_kind` replacements, an
/// `alias_kind` wrapper of a kind in such a chain and a `map_kind` loop: a
/// `lib` drops an `assets` it did not generate. The language generates no
/// `lib` over a rule of a kind no declared kind merges as, which keeps its
/// `assets`, as a `lib` of its name would fail the run.
#[test]
fn the_ownership_query_follows_map_kind_chains_as_the_merge_does() {
    const CHAIN2: &str =
        "# gazelle:map_kind lib my_lib //:m.bzl\n# gazelle:map_kind my_lib my_lib2 //:m.bzl\n";
    const CHAIN3: &str = "# gazelle:map_kind lib my_a //:m.bzl\n# gazelle:map_kind my_a my_b //:m.bzl\n# gazelle:map_kind my_b my_c //:m.bzl\n";
    const LOOP: &str =
        "# gazelle:map_kind lib my_lib //:m.bzl\n# gazelle:map_kind my_lib lib //:m.bzl\n";
    let alias_end = format!("{CHAIN2}# gazelle:alias_kind wrapped my_lib2\n");
    let alias_mid = format!("{CHAIN2}# gazelle:alias_kind wrapped my_lib\n");
    // (directory, directives, existing kind, the query's answer)
    let cases: [(&str, &str, &str, &str); 11] = [
        ("plain", "", "lib", "owned"),
        ("undeclared", "", "other", "unmanaged"),
        ("chain2_end", CHAIN2, "my_lib2", "owned"),
        ("chain2_mid", CHAIN2, "my_lib", "owned"),
        ("chain3_end", CHAIN3, "my_c", "owned"),
        ("chain3_mid", CHAIN3, "my_b", "owned"),
        ("chain3_first", CHAIN3, "my_a", "owned"),
        ("alias_end", &alias_end, "wrapped", "owned"),
        ("alias_mid", &alias_mid, "wrapped", "owned"),
        ("loop_declared", LOOP, "lib", "owned"),
        ("loop_mapped", LOOP, "my_lib", "unmanaged"),
    ];
    let (_dir, specs) = inline_language(OWNERSHIP_REPORTER);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let mut files = vec![("WORKSPACE".to_owned(), String::new())];
    for (dir, directives, kind, _) in &cases {
        files.push((
            format!("{dir}/BUILD.bazel"),
            format!(
                "{directives}\n{kind}(\n    name = \"n\",\n    srcs = [\"old.src\"],\n    assets = [\"x.json\"],\n)\n"
            ),
        ));
        files.push((format!("{dir}/a.src"), String::new()));
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    write_tree(&root, &files);
    let out = run(&specs, &options(&root));
    assert!(
        out.stderr.contains("found loop of map_kind replacements"),
        "{}",
        out.stderr
    );
    for (dir, _, kind, want) in &cases {
        let build = std::fs::read_to_string(root.join(dir).join("BUILD.bazel")).unwrap();
        assert!(
            build.contains(&format!("state = \"{want}\"")),
            "{dir} ({kind}): want {want} in\n{build}"
        );
        assert_eq!(
            build.contains("x.json"),
            *want == "unmanaged",
            "{dir} ({kind}): the merge disagrees with {want}:\n{build}"
        );
    }
}

/// Generates a `bin` named `n` from a directory's `.src` files, asking for
/// the existing rule's kind to change, and with a `lacks.marker` file in the
/// directory saying `bin` lacks `assets`.
const KIND_CHANGER: &str = r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    srcs = [s.path for s in ctx.sources.src]
    if not srcs:
        return
    lacks = ["assets"] if "lacks.marker" in ctx.files.regular else []
    ctx.targets.add("bin", "n", attrs = {"srcs": srcs}, change_kind = True, lacks = lacks)

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [
        generate.kind(name = "lib", non_empty = ["srcs"], mergeable = ["srcs", "assets", "opt"]),
        generate.kind(name = "bin", non_empty = ["srcs"], mergeable = ["srcs"]),
    ],
    sources = {"src": generate.match.extensions(".src")},
    generate_rules = _generate_rules,
)
"#;

/// The kind-change step compares the existing and generated kinds as the
/// merge matches them, through `map_kind` chains and `alias_kind`
/// wrappers, drops the values the generator owns of attributes the new kind
/// lacks (with `lacks`, also without a kind change), leaves a kept rule as
/// it is, and fails a run with a value it cannot remove, which then writes
/// nothing.
#[test]
fn a_kind_change_follows_map_kind_and_alias_kind_and_a_refusal_writes_nothing() {
    const CHAIN: &str =
        "# gazelle:map_kind lib my_lib //:m.bzl\n# gazelle:map_kind my_lib my_lib2 //:m.bzl\n";
    const SAME: &str =
        "# gazelle:map_kind lib my_k //:m.bzl\n# gazelle:map_kind bin my_k //:m.bzl\n";
    let alias = format!("{CHAIN}# gazelle:alias_kind wrapped my_lib2\n");
    // (directory, directives, the existing rule's kind and marks, whether
    // `bin` lacks `assets`, the kind it ends as, whether it keeps `assets`
    // and `opt`; with `lacks` and no kind change, it keeps `opt` alone)
    let cases: [(&str, &str, &str, bool, &str, bool); 8] = [
        ("plain", "", "lib", false, "bin", false),
        ("chain_end", CHAIN, "my_lib2", false, "bin", false),
        ("chain_mid", CHAIN, "my_lib", false, "bin", false),
        ("alias", &alias, "wrapped", false, "bin", false),
        ("same_mapped", SAME, "my_k", false, "my_k", true),
        ("same_mapped_lacks", SAME, "my_k", true, "my_k", false),
        ("bin_lacks", "", "bin", true, "bin", false),
        ("kept", "", "# keep\nlib", false, "lib", false),
    ];
    let (_dir, specs) = inline_language(KIND_CHANGER);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let mut files = vec![("WORKSPACE".to_owned(), String::new())];
    for (dir, directives, kind, lacks, _, _) in &cases {
        let attrs = if kind.starts_with("# keep") {
            "    assets = [],\n"
        } else {
            "    assets = [\"x.json\"],\n    opt = OPT,\n"
        };
        files.push((
            format!("{dir}/BUILD.bazel"),
            format!(
                "{directives}\n{kind}(\n    name = \"n\",\n    srcs = [\"old.src\"],\n{attrs})\n"
            ),
        ));
        files.push((format!("{dir}/a.src"), String::new()));
        if *lacks {
            files.push((format!("{dir}/lacks.marker"), String::new()));
        }
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    write_tree(&root, &files);
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    for (dir, _, _, _, want_kind, keeps) in &cases {
        let build = std::fs::read_to_string(root.join(dir).join("BUILD.bazel")).unwrap();
        assert!(
            build.lines().any(|l| l == format!("{want_kind}(")),
            "{dir}: want kind {want_kind} in\n{build}"
        );
        if dir.ends_with("_lacks") {
            assert!(
                build.contains("opt") && !build.contains("x.json"),
                "{dir}:\n{build}"
            );
        } else if *dir == "kept" {
            assert!(build.contains("assets = []"), "{dir}:\n{build}");
        } else {
            assert_eq!(build.contains("x.json"), *keeps, "{dir}:\n{build}");
            assert_eq!(build.contains("opt"), *keeps, "{dir}:\n{build}");
        }
    }

    std::fs::write(
        root.join("plain/BUILD.bazel"),
        "lib(\n    name = \"n\",\n    srcs = [\"old.src\"],\n    assets = [\"x.json\"],  # keep\n    opt = glob([\"*\"]),\n)\n",
    )
    .unwrap();
    std::fs::write(root.join("chain_mid/b.src"), "").unwrap();
    let before = read_tree(&root);
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 1, "{}", out.stderr);
    assert!(!out.stderr.contains("//kept"), "{}", out.stderr);
    for (dir, attr, why) in [
        ("plain", "assets", "the attribute is marked # keep"),
        ("plain", "opt", "its value is not a plain list"),
    ] {
        assert!(
            out.stderr.contains(&format!(
                "rule //{dir}:n becomes a bin, which has no attribute \"{attr}\", and its \"{attr}\" can't be removed because {why}"
            )),
            "{}",
            out.stderr
        );
    }
    assert_eq!(read_tree(&root), before);
}

/// Generates a `lib` named `n` from a directory's `.src` files, renamed by
/// the `map_kind_key` `lib:unit` (`lib:other` with an `other.marker` file),
/// and marks it empty, asking for a kind change, when there are none.
const KEYED: &str = r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    srcs = [s.path for s in ctx.sources.src]
    key = "lib:other" if "other.marker" in ctx.files.regular else "lib:unit"
    if srcs:
        ctx.targets.add("lib", "n", attrs = {"srcs": srcs}, change_kind = True, map_kind_key = key)
    else:
        ctx.targets.empty("lib", "n", map_kind_key = key, change_kind = True)

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lib", loaded_from = "//:lib.bzl", non_empty = ["srcs"], mergeable = ["srcs"], qualified_map_kind = True)],
    sources = {"src": generate.match.extensions(".src")},
    generate_rules = _generate_rules,
)
"#;

/// A rule emitted with a `map_kind_key` is renamed by the `map_kind` of the
/// key, its chain followed and its load fixed, and by its kind's when no
/// directive maps the key; an existing rule of another kind takes the keyed
/// kind through the kind-change step, unless kept; an empty rule with the key
/// deletes the rule of the keyed kind, after a kind change when it asks for
/// one, and drops the load nothing uses any more. An empty rule that asks
/// for a kind change with a key no directive maps follows its kind's whole
/// chain, as the existing rule the step changed does, and deletes it; the
/// load of the rule's old kind, which no mapping here names, stays.
#[test]
fn a_map_kind_key_renames_a_rule_by_the_keys_mapping() {
    let (_dir, specs) = inline_language(KEYED);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let unit_load = "load(\"//:unit.bzl\", \"unit_lib\")\n\n";
    let rule =
        |kind: &str, src: &str| format!("{kind}(\n    name = \"n\",\n    srcs = [\"{src}\"],\n)\n");
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            (
                "BUILD.bazel",
                "# aspect:map_kind lib:unit unit_lib //:unit.bzl\n",
            ),
            ("new/a.src", ""),
            ("changed/a.src", ""),
            ("changed/BUILD.bazel", &rule("lib", "old.src")),
            ("chained/a.src", ""),
            (
                "chained/BUILD.bazel",
                "# aspect:map_kind unit_lib unit_lib2 //:unit2.bzl\n",
            ),
            ("fallback/a.src", ""),
            ("fallback/other.marker", ""),
            (
                "fallback/BUILD.bazel",
                "# aspect:map_kind lib my_lib //:my.bzl\n",
            ),
            (
                "emptied/BUILD.bazel",
                &format!("{unit_load}{}", rule("unit_lib", "gone.src")),
            ),
            ("emptied_other_kind/BUILD.bazel", &rule("lib", "gone.src")),
            ("emptied_chain/other.marker", ""),
            (
                "emptied_chain/BUILD.bazel",
                &format!(
                    "# aspect:map_kind lib my_lib //:my.bzl\n# aspect:map_kind my_lib my_lib2 //:my2.bzl\n\n{unit_load}{}",
                    rule("unit_lib", "gone.src")
                ),
            ),
            ("kept/a.src", ""),
            (
                "kept/BUILD.bazel",
                &format!("# keep\n{}", rule("lib", "old.src")),
            ),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let build = |dir: &str| std::fs::read_to_string(root.join(dir).join("BUILD.bazel")).unwrap();
    assert_eq!(
        build("new"),
        format!("{unit_load}{}", rule("unit_lib", "a.src"))
    );
    assert_eq!(
        build("changed"),
        format!("{unit_load}{}", rule("unit_lib", "a.src"))
    );
    assert_eq!(
        build("chained"),
        format!(
            "load(\"//:unit2.bzl\", \"unit_lib2\")\n\n# aspect:map_kind unit_lib unit_lib2 //:unit2.bzl\n\n{}",
            rule("unit_lib2", "a.src")
        )
    );
    assert_eq!(
        build("fallback"),
        format!(
            "load(\"//:my.bzl\", \"my_lib\")\n\n# aspect:map_kind lib my_lib //:my.bzl\n\n{}",
            rule("my_lib", "a.src")
        )
    );
    assert_eq!(build("emptied"), "");
    assert_eq!(build("emptied_other_kind"), "");
    assert_eq!(
        build("emptied_chain"),
        format!(
            "# aspect:map_kind lib my_lib //:my.bzl\n# aspect:map_kind my_lib my_lib2 //:my2.bzl\n\n{}",
            unit_load.trim_end()
        ) + "\n"
    );
    assert_eq!(
        build("kept"),
        format!(
            "load(\"//:lib.bzl\", \"lib\")\n\n# keep\n{}",
            rule("lib", "old.src")
        )
    );
}

/// When a `ts_project` becomes a `js_library`, JS reports `assets` the kind
/// change can't remove before a `js_asset_files` match its pinned `srcs`
/// can't take, as aspect-gazelle does, and leaves a rule marked `# keep`, a
/// `ts_project` still, as it is.
#[test]
fn js_kind_change_errors_and_kept_rules() {
    let js = repo_languages(&[("extensions/js", "js.axl", "js")]);
    let ts_project = |marks: &str, attrs: &str| {
        format!(
            "load(\"@aspect_rules_ts//ts:defs.bzl\", \"ts_project\")\n\n{marks}ts_project(\n    name = \"lib\",\n{attrs})\n"
        )
    };
    let dts = ("lib/index.d.ts", "export declare const x: number;\n");
    let glob = ts_project(
        "",
        "    srcs = [\"index.d.ts\"],  # keep\n    assets = glob([\"*.svg\"]),\n",
    );
    let kept = ts_project(
        "# keep\n",
        "    srcs = [\"index.ts\"],\n    declaration = True,\n    tsconfig = TS,\n",
    );
    let cases: [(Vec<(&str, &str)>, i32, &str); 2] = [
        (
            vec![
                dts,
                ("lib/x.png", ""),
                ("BUILD.bazel", "# gazelle:js_asset_files **/*.png\n"),
                ("lib/BUILD.bazel", &glob),
            ],
            1,
            "gazelle can't remove its \"assets\" because they are kept or not a plain list",
        ),
        (vec![dts, ("lib/BUILD.bazel", &kept)], 0, ""),
    ];
    for (files, code, want) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(&root, &[("MODULE.bazel", "")]);
        write_tree(&root, &files);
        let before = read_tree(&root);
        let opts = Options {
            aspect_gazelle: true,
            ..options(&root)
        };
        let out = run(&js, &opts);
        assert_eq!(out.exit_code, code, "{}", out.stderr);
        assert!(
            out.stderr.contains(want),
            "want {want:?} in:\n{}",
            out.stderr
        );
        assert!(!out.stderr.contains("js_asset_files"), "{}", out.stderr);
        assert_eq!(read_tree(&root), before);
    }
}

/// A tree of `n` directories, each with a source and a use of its parent's.
fn wide_tree(root: &Path, n: usize) {
    write_tree(root, &[("WORKSPACE", "")]);
    for i in 0..n {
        let dir = format!("p{}/q{}", i % 7, i);
        write_tree(
            root,
            &[
                (&format!("{dir}/q{i}.src"), ""),
                (&format!("{dir}/use_p{}.src", i % 7), ""),
                (&format!("p{}/p{}.src", i % 7, i % 7), ""),
            ],
        );
    }
}

fn run_with_jobs(jobs: usize) -> (Output, BTreeMap<String, String>) {
    let (_dir, specs) = inline_language(LIBRARY);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    wide_tree(&root, 120);
    let out = run(
        &specs,
        &Options {
            jobs,
            index: Index::All,
            log_prefix: String::new(),
            ..options(&root)
        },
    );
    (out, read_tree(&root))
}

#[test]
fn a_parallel_run_gives_what_a_serial_run_gives() {
    let (serial, serial_tree) = run_with_jobs(1);
    assert_eq!(serial.exit_code, 0, "{}", serial.stderr);
    assert!(serial_tree["p3/q10/BUILD.bazel"].contains("\"//p3\""));
    for jobs in [2, 8, 16] {
        let (out, tree) = run_with_jobs(jobs);
        assert_eq!(out, serial, "{jobs} jobs");
        assert_eq!(tree, serial_tree, "{jobs} jobs");
    }
}

#[test]
fn aspect_prefix_reads_every_directive_and_gazelle_only_reference_ones() {
    let (_dir, specs) = inline_language(
        r#"load("@aspect//generate/api.axl", "generate")
def _generate_rules(ctx):
    ctx.targets.add("x", "x", attrs = {"orion_only": ctx.config.orion_only, "shared": ctx.config.shared})
lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "x", mergeable = ["orion_only", "shared"])],
    directives = {
        "orion_only": generate.directive.string(default = "unset"),
        "shared": generate.directive.string(default = "unset", gazelle_prefix = True),
    },
    generate_rules = _generate_rules,
)
"#,
    );
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            (
                "a/BUILD.bazel",
                "# aspect:orion_only a\n# gazelle:shared g\n# aspect:shared s\n",
            ),
            (
                "b/BUILD.bazel",
                "# gazelle:orion_only b\n# orion:shared o\n",
            ),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let a = std::fs::read_to_string(root.join("a/BUILD.bazel")).unwrap();
    assert!(a.contains("orion_only = \"a\""), "{a}");
    assert!(
        a.contains("shared = \"s\""),
        "the later of both prefixes wins: {a}"
    );
    let b = std::fs::read_to_string(root.join("b/BUILD.bazel")).unwrap();
    assert!(b.contains("orion_only = \"unset\""), "{b}");
    assert!(
        out.stderr.contains("gazelle:orion_only is a directive of `aspect generate`, which Gazelle does not define; write it as # aspect:orion_only"),
        "{}",
        out.stderr
    );
    let strict = run(
        &specs,
        &Options {
            strict: true,
            ..options(&root)
        },
    );
    assert_eq!(strict.exit_code, 1);
}

const TWO_LANGUAGES: &str = r#"
load("@aspect//generate/api.axl", "generate")

def _first(ctx):
    for s in ctx.sources.src:
        tag = s.extracted.tag
        ctx.targets.add(
            "first",
            s.path.removesuffix(".src"),
            attrs = {"srcs": [s.path]},
            private = {"tag": tag[0].groups[0] if tag else "none", "_gazelle_imports": ["dep"]},
        )

def _second(ctx):
    for r in ctx.other_gen:
        ctx.targets.add("second", r.name + "_2", attrs = {"tag": r.private("tag")})

first = generate.language(
    name = "first",
    api = 0,
    kinds = [generate.kind(name = "first", loaded_from = "@r//:a.bzl", mergeable = ["srcs"])],
    sources = {"src": generate.match.extensions(".src")},
    extract = {"tag": generate.extract.regex("^tag: (\\w+)$", prefilter = "tag:")},
    generate_rules = _first,
)

second = generate.language(
    name = "second",
    api = 0,
    kinds = [generate.kind(name = "second", loaded_from = "@r//:b.bzl", mergeable = ["tag"])],
    generate_rules = _second,
)
"#;

fn two_languages() -> (tempfile::TempDir, Vec<LanguageSpec>) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lang.axl"), TWO_LANGUAGES).unwrap();
    let specs = orion_axl::load(&[ExtensionRef {
        module: "inline".into(),
        root: dir.path().to_path_buf(),
        file: PathBuf::from("lang.axl"),
        symbols: vec!["first".into(), "second".into()],
    }])
    .unwrap()
    .languages
    .into_iter()
    .map(|l| l.spec)
    .collect();
    (dir, specs)
}

#[test]
fn extraction_results_and_private_data_reach_later_callbacks_through_the_cache() {
    let (_dir, specs) = two_languages();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("p/a.src", "tag: hello\n"),
            ("p/b.src", "untagged\n"),
        ],
    );
    let cache_dir = tempfile::tempdir().unwrap();
    let cache = std::sync::Arc::new(orion_extract::Cache::open(cache_dir.path()));
    let opts = Options {
        extract_cache: Some(cache.clone()),
        ..options(&root)
    };
    let out = run(&specs, &opts);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(root.join("p/BUILD.bazel")).unwrap(),
        r#"load("@r//:a.bzl", "first")
load("@r//:b.bzl", "second")

first(
    name = "a",
    srcs = ["a.src"],
)

first(
    name = "b",
    srcs = ["b.src"],
)

second(
    name = "a_2",
    tag = "hello",
)

second(
    name = "b_2",
    tag = "none",
)
"#
    );
    assert_eq!(cache.take_counts().misses, 2);
    assert!(
        cache_dir
            .path()
            .join(orion_extract::cache::FILE_NAME)
            .is_file()
    );
    let reopened = std::sync::Arc::new(orion_extract::Cache::open(cache_dir.path()));
    let again = run(
        &specs,
        &Options {
            extract_cache: Some(reopened.clone()),
            mode: Mode::Diff,
            ..options(&root)
        },
    );
    assert_eq!(
        (again.exit_code, again.stdout.len()),
        (0, 0),
        "{}",
        again.stderr
    );
    assert_eq!(reopened.take_counts().hits, 2);
}

#[test]
fn an_ast_query_reaches_generate() {
    let (_dir, specs) = inline_language(
        r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    for src in ctx.sources.py:
        mods = []
        for m in src.extracted.imports:
            mods.extend([n.text for n in m.captures["m"]])
        ctx.targets.add("py", src.path.removesuffix(".py"), attrs = {"srcs": [src.path], "imports": mods})

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "py", mergeable = ["srcs", "imports"])],
    sources = {"py": generate.match.extensions(".py")},
    extract = {"imports": generate.extract.ast("python", "(import_statement name: (dotted_name) @m)")},
    generate_rules = _generate_rules,
)
"#,
    );
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[("WORKSPACE", ""), ("p/a.py", "import os\nimport a.b\n")],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(root.join("p/BUILD.bazel")).unwrap(),
        "py(\n    name = \"a\",\n    srcs = [\"a.py\"],\n    imports = [\n        \"a.b\",\n        \"os\",\n    ],\n)\n"
    );
}

#[test]
fn generate_rules_renders_each_directory_with_a_build_want() {
    let (_dir, specs) = two_languages();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("p/a.src", "tag: t\n"),
            ("p/BUILD.want", ""),
            ("q/b.src", ""),
        ],
    );
    let (rendered, out) = orion_core::run::generate_rules(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(rendered.keys().collect::<Vec<_>>(), vec!["p"]);
    assert_eq!(
        String::from_utf8(rendered["p"].clone()).unwrap(),
        r#"load("@r//:a.bzl", "first")
load("@r//:b.bzl", "second")

first(
    name = "a",
    srcs = ["a.src"],
    _gazelle_imports = ["dep"],
)

second(
    name = "a_2",
    tag = "t",
)
"#
    );
    assert!(!root.join("p/BUILD.bazel").exists(), "nothing is written");
}

const LAZY: &str = r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    srcs = [s.path for s in ctx.sources.src]
    if not srcs:
        return
    deps = []
    for s in srcs:
        if s.startswith("use_"):
            dep = s.removeprefix("use_").removesuffix(".src")
            deps.append(generate.Import("lang", dep))
            ctx.index_dirs(["third/" + dep])
    ctx.targets.add("lib", ctx.rel.split("/")[-1], attrs = {"srcs": srcs, "deps": deps})

def _imports(ctx, rule):
    return generate.Indexed(imports = [generate.ImportSpec("lang", rule.name)])

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lib", loaded_from = "@rules_lang//:defs.bzl", mergeable = ["srcs"], resolve = ["deps"])],
    sources = {"src": generate.match.extensions(".src")},
    generate_rules = _generate_rules,
    imports = _imports,
)
"#;

#[test]
fn lazy_indexing_visits_the_directories_languages_ask_for() {
    let (_dir, specs) = inline_language(LAZY);
    for (index, deps) in [
        (Index::Lazy, "    deps = [\"//third/a\"],\n"),
        (Index::None, ""),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(
            &root,
            &[
                ("WORKSPACE", ""),
                ("b/use_a.src", ""),
                ("third/a/a.src", ""),
                (
                    "third/a/BUILD.bazel",
                    "lib(name = \"a\", srcs = [\"a.src\"])\n",
                ),
            ],
        );
        let options = Options {
            index,
            recursive: Recursive::False,
            dirs: vec!["b".into()],
            ..options(&root)
        };
        let out = run(&specs, &options);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        assert_eq!(
            std::fs::read_to_string(root.join("b/BUILD.bazel")).unwrap(),
            format!(
                "load(\"@rules_lang//:defs.bzl\", \"lib\")\n\nlib(\n    name = \"b\",\n    srcs = [\"use_a.src\"],\n{deps})\n"
            ),
            "{index:?}"
        );
    }
}

const REPORTER: &str = r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    if ctx.rel == "p":
        ctx.report("info", "note", path = "p/x.src")
        ctx.report("warning", "careful")
        ctx.report("error", "broken")
        ctx.targets.add("lib", "p")

def _on(ctx):
    print("lifecycle")

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lib")],
    generate_rules = _generate_rules,
    on_start = _on,
    on_resolve = _on,
    on_finish = _on,
)
"#;

#[test]
fn reports_use_gazelle_formats_and_only_errors_fail_under_strict() {
    let (_dir, specs) = inline_language(REPORTER);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(&root, &[("WORKSPACE", ""), ("p/x.src", "")]);
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let want = format!(
        "lifecycle\ngenerate: {}/p/x.src: note\ngenerate: : warning: langcareful\ngenerate: : langbroken\nlifecycle\nlifecycle\n",
        root.display()
    );
    assert_eq!(out.stderr, want);
    assert!(root.join("p/BUILD.bazel").exists());
    std::fs::remove_file(root.join("p/BUILD.bazel")).unwrap();
    let strict = run(
        &specs,
        &Options {
            strict: true,
            ..options(&root)
        },
    );
    assert_eq!(strict.exit_code, 1, "{}", strict.stderr);
    assert!(
        !root.join("p/BUILD.bazel").exists(),
        "a failed run writes nothing"
    );
    assert_eq!(
        strict.stderr.matches("lifecycle").count(),
        2,
        "on_finish does not run: {}",
        strict.stderr
    );
}

const FIXER: &str = r#"load("@aspect//generate/api.axl", "generate")

def _fix(ctx):
    for l in ctx.build_file.loads:
        if l.name == "@old//:defs.bzl":
            l.delete()
            ctx.build_file.add_load("@rules_lang//:defs.bzl", ["lib"], index = l.index)
    for r in ctx.build_file.rules:
        if r.kind == "old_lib" and ctx.should_fix:
            r.set_kind("lib")

def _generate_rules(ctx):
    if ctx.build_file:
        print("generate sees " + ",".join([r.kind for r in ctx.build_file.rules]))
    ctx.targets.add("lib", "p", attrs = {"srcs": [s.path for s in ctx.sources.src]})

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lib", loaded_from = "@rules_lang//:defs.bzl", mergeable = ["srcs"])],
    sources = {"src": generate.match.extensions(".src")},
    fix = _fix,
    generate_rules = _generate_rules,
)
"#;

#[test]
fn fix_edits_the_build_file_before_languages_generate() {
    let (_dir, specs) = inline_language(FIXER);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("p/p.src", ""),
            (
                "p/BUILD.bazel",
                "load(\"@old//:defs.bzl\", \"old_lib\")\n\nold_lib(\n    name = \"p\",\n    custom = \"kept\",\n)\n",
            ),
        ],
    );
    let out = run(
        &specs,
        &Options {
            fix: true,
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(out.stderr.contains("generate sees lib\n"), "{}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(root.join("p/BUILD.bazel")).unwrap(),
        "load(\"@rules_lang//:defs.bzl\", \"lib\")\n\nlib(\n    name = \"p\",\n    srcs = [\"p.src\"],\n    custom = \"kept\",\n)\n"
    );
}

const REPORT_DRIVER: &str = r#"load("@aspect//generate/api.axl", "generate")

def run(r: generate.Run) -> None:
    r.on_start()
    dirs = r.walk()
    r.configure(dirs)
    r.extract(dirs)
    r.generate(dirs)
    r.merge(dirs)
    r.index(dirs)
    r.on_resolve()
    r.resolve(dirs)
    rules = 0
    for d in dirs:
        f = r.build_file(d)
        if f != None:
            rules += len(f.rules)
    r.report("info", "%d rules in %d directories, updated: %s" % (rules, len(dirs), ",".join([d.rel for d in dirs if d.update])))
    r.emit(dirs)
    r.on_finish()

def broken(r: generate.Run) -> None:
    r.walk()
    fail("nope")
"#;

#[test]
fn a_driver_of_its_own_composes_the_stages_and_adds_its_own() {
    let (_dir, specs) = inline_language(REPORTER);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("p/x.src", ""),
            ("tools/driver.axl", REPORT_DRIVER),
        ],
    );
    let driver = |symbol: &str| Driver::File {
        root: root.join("tools"),
        file: PathBuf::from("driver.axl"),
        symbol: symbol.into(),
    };
    let out = run(
        &specs,
        &Options {
            driver: driver("run"),
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(
        out.stderr.ends_with(
            "lifecycle\ngenerate: 1 rules in 3 directories, updated: p,tools,\nlifecycle\n"
        ),
        "{}",
        out.stderr
    );
    assert!(root.join("p/BUILD.bazel").exists());
    let broken = run(
        &specs,
        &Options {
            driver: driver("broken"),
            ..options(&root)
        },
    );
    assert_eq!(broken.exit_code, 1);
    assert!(
        broken.stderr.contains("generate: the driver failed: "),
        "{}",
        broken.stderr
    );
    assert!(broken.stderr.contains("nope"), "{}", broken.stderr);
}

/// A language that generates, at the root, an `info` rule holding
/// `ctx.bzlmod` and the names and import paths of `ctx.repos`.
const REPOS_LANGUAGE: &str = r#"load("@aspect//generate/api.axl", "generate")

def _configure(ctx):
    if ctx.rel == "":
        ctx.data["bzlmod"] = ctx.bzlmod
        ctx.data["repos"] = ["%s %s" % (r.name, r.attr("importpath")) for r in ctx.repos]

def _generate_rules(ctx):
    if ctx.rel == "":
        ctx.targets.add("info", "info", attrs = {"bzlmod": ctx.data["bzlmod"], "repos": ctx.data["repos"]})

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "info", mergeable = ["bzlmod", "repos"])],
    configure = _configure,
    generate_rules = _generate_rules,
)
"#;

#[test]
fn bzlmod_and_the_repositories_come_from_the_module_or_workspace_files() {
    let (_dir, specs) = inline_language(REPOS_LANGUAGE);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            (
                "MODULE.bazel",
                "go_deps = use_extension(\"@gazelle//:extensions.bzl\", \"go_deps\")\ngo_deps.from_file(go_mod = \"//:go.mod\")\n",
            ),
            (
                "go.mod",
                "module example.com/m\n\nrequire github.com/a/b v1.0.0\n",
            ),
            (
                "WORKSPACE",
                "go_repository(name = \"w\", importpath = \"example.com/w\")\n",
            ),
        ],
    );
    let info = |opts: &Options| {
        let out = run(&specs, opts);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        let build = std::fs::read_to_string(root.join("BUILD.bazel")).unwrap();
        std::fs::remove_file(root.join("BUILD.bazel")).unwrap();
        build
    };
    let build = info(&options(&root));
    assert!(build.contains("bzlmod = True"), "{build}");
    assert!(
        build.contains("repos = [\"com_github_a_b github.com/a/b\"]"),
        "{build}"
    );
    let build = info(&Options {
        bzlmod: Some(false),
        ..options(&root)
    });
    assert!(build.contains("bzlmod = False"), "{build}");
    assert!(build.contains("repos = [\"w example.com/w\"]"), "{build}");
    std::fs::remove_file(root.join("MODULE.bazel")).unwrap();
    let build = info(&options(&root));
    assert!(build.contains("bzlmod = False"), "{build}");
    assert!(build.contains("repos = [\"w example.com/w\"]"), "{build}");
}

#[test]
fn format_profile_is_read_from_the_root_build_file_only() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("MODULE.bazel", ""),
            ("BUILD.bazel", ""),
            (
                "a/BUILD.bazel",
                "# aspect:format_profile buildtools_2eb4fccefb52\n",
            ),
        ],
    );
    let out = run(&[], &options(&root));
    assert!(
        out.stderr.contains(
            "a: the format_profile directive formats the whole repository; set it in the root BUILD file"
        ),
        "{}",
        out.stderr
    );
    write_tree(
        &root,
        &[(
            "BUILD.bazel",
            "# gazelle:format_profile buildtools_2eb4fccefb52\n",
        )],
    );
    let out = run(&[], &options(&root));
    assert!(
        out.stderr.contains("format_profile") && out.stderr.contains("# aspect:"),
        "{}",
        out.stderr
    );
}

/// Languages `a` and `b` of one file: both declare `grp`, `a` merging its
/// `srcs` and `b` resolving its `deps`, and `use`; each indexes a `grp` rule
/// by its name in import language `x` and emits a `use` rule that imports
/// `hand`, and `b` emits `grp(name = "g", srcs = ["new.x"])` at the root.
const SHARED_KIND: &str = r#"load("@aspect//generate/api.axl", "generate")

def _imports(ctx, rule):
    if rule.kind != "grp":
        return None
    return generate.Indexed(imports = [generate.ImportSpec("x", rule.name)])

def _generate(lang):
    def generate_rules(ctx):
        if ctx.rel == "use":
            ctx.targets.add("use", "use_" + lang, attrs = {"deps": [generate.Import("x", "hand")]})
        elif ctx.rel == "" and lang == "b":
            ctx.targets.add("grp", "g", attrs = {"srcs": ["new.x"]})
    return generate_rules

_USE = generate.kind(name = "use", resolve = ["deps"])

a = generate.language(
    name = "a",
    api = 0,
    kinds = [generate.kind(name = "grp", mergeable = ["srcs"]), _USE],
    generate_rules = _generate("a"),
    imports = _imports,
)

b = generate.language(
    name = "b",
    api = 0,
    kinds = [generate.kind(name = "grp", resolve = ["deps"], non_empty = ["srcs"]), _USE],
    generate_rules = _generate("b"),
    imports = _imports,
)
"#;

/// A kind two languages declare merges as one kind of the run: a rule of it
/// merges by the union of the declarations, whichever language emits it. An
/// existing rule of it is indexed once, by the last language to declare it,
/// as Gazelle's resolver maps a kind to one language: through the shared
/// index both extension languages resolve an import of it to that one
/// record, and with `gazelle_resolution = True` only the indexing language
/// does.
#[test]
fn a_kind_several_languages_declare_merges_by_their_union_and_the_last_indexes_it() {
    for (gazelle_resolution, use_a) in [
        (
            false,
            "use(\n    name = \"use_a\",\n    deps = [\"//lib:hand\"],\n)\n",
        ),
        (true, "use(name = \"use_a\")\n"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = if gazelle_resolution {
            SHARED_KIND.replace("api = 0,", "api = 0, gazelle_resolution = True,")
        } else {
            SHARED_KIND.to_owned()
        };
        std::fs::write(dir.path().join("lang.axl"), source).unwrap();
        let specs: Vec<LanguageSpec> = orion_axl::load(&[ExtensionRef {
            module: "inline".into(),
            root: dir.path().to_path_buf(),
            file: PathBuf::from("lang.axl"),
            symbols: vec!["a".into(), "b".into()],
        }])
        .unwrap()
        .languages
        .into_iter()
        .map(|l| l.spec)
        .collect();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(
            &root,
            &[
                ("MODULE.bazel", ""),
                (
                    "BUILD.bazel",
                    "grp(\n    name = \"g\",\n    srcs = [\"old.x\"],\n)\n",
                ),
                ("lib/BUILD.bazel", "grp(name = \"hand\")\n"),
                ("use/BUILD.bazel", ""),
            ],
        );
        let out = run(
            &specs,
            &Options {
                index: Index::All,
                ..options(&root)
            },
        );
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        let tree = read_tree(&root);
        assert_eq!(
            tree["BUILD.bazel"],
            "grp(\n    name = \"g\",\n    srcs = [\"new.x\"],\n)\n"
        );
        assert_eq!(
            tree["use/BUILD.bazel"],
            format!("{use_a}\nuse(\n    name = \"use_b\",\n    deps = [\"//lib:hand\"],\n)\n"),
            "gazelle_resolution = {gazelle_resolution}"
        );
    }
}

/// An existing rule of a kind several extension languages declare is
/// indexed by the last of them that runs in its directory: switching the
/// last declarer off there, or leaving it out of a `lang` directive, leaves
/// the rule to the one before it, as
/// aspect-gazelle's orion host indexed a rule through any extension enabled
/// there. A kind a language declared with `gazelle_resolution` owns is
/// indexed by that language alone, as Gazelle's resolver maps a kind to one
/// language.
#[test]
fn a_shared_kind_is_indexed_by_its_last_declarer_running_in_the_directory() {
    let hand = "[\"//lib:hand\"]";
    for (gazelle_resolution, switch, deps_a, deps_b) in [
        (false, "", hand, hand),
        (false, "# aspect:b disabled\n\n", hand, hand),
        (false, "# aspect:lang a\n\n", hand, hand),
        (
            false,
            "# aspect:a disabled\n# aspect:b disabled\n\n",
            "",
            "",
        ),
        (true, "", "", hand),
        (true, "# aspect:b disabled\n\n", "", ""),
    ] {
        let source = if gazelle_resolution {
            SHARED_KIND.replace("api = 0,", "api = 0, gazelle_resolution = True,")
        } else {
            SHARED_KIND.to_owned()
        };
        let (_dir, specs) = inline_languages(&source, &["a", "b"]);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(
            &root,
            &[
                ("MODULE.bazel", ""),
                (
                    "lib/BUILD.bazel",
                    &format!("{switch}grp(name = \"hand\")\n"),
                ),
                ("use/BUILD.bazel", ""),
            ],
        );
        let out = run(
            &specs,
            &Options {
                index: Index::All,
                ..options(&root)
            },
        );
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        let rule = |name: &str, deps: &str| {
            if deps.is_empty() {
                format!("use(name = \"{name}\")\n")
            } else {
                format!("use(\n    name = \"{name}\",\n    deps = {deps},\n)\n")
            }
        };
        assert_eq!(
            read_in(&root, "use/BUILD.bazel"),
            format!("{}\n{}", rule("use_a", deps_a), rule("use_b", deps_b)),
            "gazelle_resolution = {gazelle_resolution}, {switch:?}"
        );
    }
}

/// Languages loaded apart that declare one kind in ways that conflict fail
/// the run, naming both; the loader names their files and modules when it
/// loads them together.
#[test]
fn a_kind_declared_in_conflicting_ways_fails_the_run() {
    let lang = |name: &str, select_merge: &str| {
        inline_language(&format!(
            "load(\"@aspect//generate/api.axl\", \"generate\")\nlang = generate.language(name = \"{name}\", api = 0, kinds = [generate.kind(name = \"grp\", select_merge = \"{select_merge}\")])\n"
        ))
    };
    let (_a_dir, mut specs) = lang("a", "platforms");
    let (_b_dir, b) = lang("b", "any");
    specs.extend(b);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(&root, &[("MODULE.bazel", "")]);
    let out = run(&specs, &options(&root));
    assert_ne!(out.exit_code, 0);
    assert!(
        out.stderr.contains(
            "kind `grp` is declared by languages `a` and `b` with select_merge \"platforms\" and \"any\"; declare it alike in both, or in one of them only"
        ),
        "{}",
        out.stderr
    );
}

/// A kind two languages declare with their own `loaded_from` loads, for
/// each, from its own file with its own `workspace_repo`: another
/// language's `workspace_repo` names the repository of another file.
#[test]
fn a_shared_kind_loads_with_the_workspace_repo_of_its_own_load() {
    let src = "load(\"@aspect//generate/api.axl\", \"generate\")\n\ndef _generate(ctx):\n    if ctx.rel == \"\":\n        ctx.targets.add(\"grp\", \"g\")\n\na = generate.language(name = \"a\", api = 0, kinds = [generate.kind(name = \"grp\", loaded_from = \"@mod_a//:a.bzl\")], generate_rules = _generate)\nb = generate.language(name = \"b\", api = 0, kinds = [generate.kind(name = \"grp\", loaded_from = \"@mod_b//:b.bzl\", workspace_repo = \"repo_b\")])\n";
    let (_dir, specs) = inline_languages(src, &["a", "b"]);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(&root, &[("WORKSPACE", "")]);
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        read_in(&root, "BUILD.bazel"),
        "load(\"@mod_a//:a.bzl\", \"grp\")\n\ngrp(name = \"g\")\n"
    );
}

const SWITCHED: &str = r#"
load("@aspect//generate/api.axl", "generate")

def _generate(ctx):
    if ctx.sources.src:
        ctx.targets.add("bundle", "bundle", attrs = {"srcs": [s.path for s in ctx.sources.src]})

lang = generate.language(
    name = "bundles",
    api = 0,
    kinds = [generate.kind(name = "bundle", loaded_from = "@r//:b.bzl", non_empty = ["srcs"], mergeable = ["srcs"])],
    sources = {"src": generate.match.extensions(".src")},
    generate_rules = _generate,
)
"#;

/// `# aspect:<language> disabled` turns a language off in a directory and
/// those below, leaving its rules there as they are, until `enabled`; any
/// other value, and a key that continues the name with `.`, is an error that
/// leaves the language on.
#[test]
fn a_language_switch_turns_a_language_off_below_a_directory() {
    let (_dir, specs) = inline_language(SWITCHED);
    let stale = "load(\"@r//:b.bzl\", \"bundle\")\n\nbundle(\n    name = \"bundle\",\n    srcs = [\"gone.src\"],\n)\n";
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            (
                "off/BUILD.bazel",
                &format!("# aspect:bundles disabled\n\n{stale}"),
            ),
            ("off/a.src", ""),
            ("off/below/BUILD.bazel", stale),
            ("off/below/b.src", ""),
            (
                "off/on/BUILD.bazel",
                &format!("# gazelle:bundles enabled\n\n{stale}"),
            ),
            ("off/on/c.src", ""),
            (
                "false/BUILD.bazel",
                &format!("# aspect:bundles False\n\n{stale}"),
            ),
            ("false/d.src", ""),
            (
                "false/true/BUILD.bazel",
                &format!("# aspect:bundles TRUE\n\n{stale}"),
            ),
            ("false/true/e.src", ""),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let read = |p: &str| std::fs::read_to_string(root.join(p)).unwrap();
    assert_eq!(
        read("off/BUILD.bazel"),
        format!("# aspect:bundles disabled\n\n{stale}")
    );
    assert_eq!(read("off/below/BUILD.bazel"), stale);
    assert!(
        read("off/on/BUILD.bazel").contains("srcs = [\"c.src\"]"),
        "{}",
        read("off/on/BUILD.bazel")
    );
    assert_eq!(
        read("false/BUILD.bazel"),
        format!("# aspect:bundles False\n\n{stale}")
    );
    assert!(
        read("false/true/BUILD.bazel").contains("srcs = [\"e.src\"]"),
        "{}",
        read("false/true/BUILD.bazel")
    );

    for (line, want) in [
        (
            "# aspect:bundles off\n",
            "aspect:bundles: \"off\" is none of enabled, disabled, true and false",
        ),
        (
            "# aspect:bundles.opt x\n",
            "aspect:bundles.opt x: a directive key ends before",
        ),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(
            &root,
            &[("WORKSPACE", ""), ("BUILD.bazel", line), ("a.src", "")],
        );
        let out = run(&specs, &options(&root));
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        assert!(out.stderr.contains(want), "{}", out.stderr);
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.code == "core/invalid-directive"),
            "{:?}",
            out.diagnostics
        );
        assert!(read_in(&root, "BUILD.bazel").contains("srcs = [\"a.src\"]"));
        let strict = Options {
            strict: true,
            ..options(&root)
        };
        assert_eq!(run(&specs, &strict).exit_code, 1);
    }
}

/// The switch of a language declared with `gazelle_resolution`, which
/// mirrors a Gazelle language that defines no directive of its name, is an
/// `aspect generate` directive: `# aspect:` spells it, and `# gazelle:` is
/// reported as for any directive Gazelle does not define, and ignored as
/// Gazelle ignores one: the language keeps running.
#[test]
fn a_gazelle_languages_switch_is_spelled_with_aspect_only() {
    let (_dir, specs) = inline_language(&SWITCHED.replace(
        "    generate_rules = _generate,\n",
        "    generate_rules = _generate,\n    gazelle_resolution = True,\n",
    ));
    for (prefix, error) in [("aspect", false), ("gazelle", true)] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let build = format!("# {prefix}:bundles disabled\n");
        write_tree(
            &root,
            &[("WORKSPACE", ""), ("BUILD.bazel", &build), ("a.src", "")],
        );
        let out = run(
            &specs,
            &Options {
                strict: true,
                ..options(&root)
            },
        );
        if error {
            assert_eq!(out.exit_code, 1, "{}", out.stderr);
            assert!(
                out.stderr
                    .contains("gazelle:bundles is a directive of `aspect generate`"),
                "{}",
                out.stderr
            );
            let out = run(&specs, &options(&root));
            assert_eq!(out.exit_code, 0, "{}", out.stderr);
            assert!(
                out.stderr
                    .contains("gazelle:bundles is a directive of `aspect generate`"),
                "{}",
                out.stderr
            );
            let written = read_in(&root, "BUILD.bazel");
            assert!(written.contains("srcs = [\"a.src\"]"), "{written}");
        } else {
            assert_eq!(out.exit_code, 0, "{}", out.stderr);
            assert_eq!(read_in(&root, "BUILD.bazel"), build);
        }
    }
}

/// A directive another language declares with a language's name is that
/// language's directive, not the language's switch: its value is no switch
/// value, and the language keeps running.
#[test]
fn a_directive_another_language_declares_with_a_languages_name_is_no_switch() {
    let src = format!(
        "{SWITCHED}\ndef _read(ctx):\n    if ctx.config.bundles:\n        ctx.targets.add(\"seen\", \"seen\", attrs = {{\"value\": ctx.config.bundles}})\n\nreader = generate.language(\n    name = \"reader\",\n    api = 0,\n    kinds = [generate.kind(name = \"seen\", mergeable = [\"value\"])],\n    directives = {{\"bundles\": generate.directive.string()}},\n    generate_rules = _read,\n)\n"
    );
    let (_dir, specs) = inline_languages(&src, &["lang", "reader"]);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("BUILD.bazel", "# aspect:bundles disabled\n"),
            ("a.src", ""),
        ],
    );
    let out = run(
        &specs,
        &Options {
            strict: true,
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let build = read_in(&root, "BUILD.bazel");
    assert!(build.contains("srcs = [\"a.src\"]"), "{build}");
    assert!(build.contains("value = \"disabled\""), "{build}");
}

/// Language `lang` generates a `tool` named `lib` in each directory with a
/// `.src` file; `GAZELLE_RESOLUTION`, replaced, declares how it resolves.
const NAMED_LIB: &str = r#"
load("@aspect//generate/api.axl", "generate")

def _generate(ctx):
    if ctx.sources.src:
        ctx.targets.add("tool", "lib", attrs = {"srcs": [s.path for s in ctx.sources.src]})

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "tool", loaded_from = "@t//:r.bzl", non_empty = ["srcs"], mergeable = ["srcs"])],
    sources = {"src": generate.match.extensions(".src")},
    generate_rules = _generate,
    gazelle_resolution = GAZELLE_RESOLUTION,
)
"#;

#[test]
fn a_rule_named_as_a_rule_of_a_kind_no_extension_declares_fails_the_run() {
    let clash = "filegroup(\n    name = \"lib\",\n    srcs = [\"a.src\"],\n)\n";
    let mapped = "# gazelle:map_kind tool my_tool //:my.bzl\n\nmy_tool(\n    name = \"lib\",\n    srcs = [\"gone.src\"],\n)\n";
    for (gazelle_resolution, build, fails) in [
        (false, clash, true),
        (true, clash, false),
        (false, mapped, false),
    ] {
        let (_dir, specs) = inline_language(&NAMED_LIB.replace(
            "GAZELLE_RESOLUTION",
            if gazelle_resolution { "True" } else { "False" },
        ));
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(
            &root,
            &[("WORKSPACE", ""), ("p/BUILD.bazel", build), ("p/a.src", "")],
        );
        let out = run(&specs, &options(&root));
        let case = format!("{gazelle_resolution} {build}: {}", out.stderr);
        if fails {
            assert_eq!(out.exit_code, 1, "{case}");
            assert_eq!(out.failure_codes, codes(&["lang/name-clash"]), "{case}");
            assert!(
                out.stderr.contains(
                    "generate: : critical: lang: failed to generate target \"//p:lib\" of kind \"tool\": a target of kind \"filegroup\" with the same name already exists; rename one of them\n"
                ),
                "{case}"
            );
        } else {
            assert_eq!(out.exit_code, 0, "{case}");
            assert!(out.failure_codes.is_empty(), "{case}");
        }
        let written = read_in(&root, "p/BUILD.bazel");
        if build == mapped {
            assert!(written.contains("srcs = [\"a.src\"]"), "{written}");
        } else {
            assert_eq!(written, build, "{case}");
        }
    }
}

/// Removing an existing rule of a kind no extension declares and adding a
/// rule of another kind under its name is still a name clash, as
/// aspect-gazelle's host checked the name before any removal applied.
#[test]
fn removing_a_rule_then_adding_another_kind_under_its_name_is_a_name_clash() {
    let src = NAMED_LIB.replace("GAZELLE_RESOLUTION", "False").replace(
        "    if ctx.sources.src:\n",
        "    ctx.targets.remove(\"lib\")\n    if ctx.sources.src:\n",
    );
    let (_dir, specs) = inline_language(&src);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let build = "filegroup(\n    name = \"lib\",\n    srcs = [\"a.src\"],\n)\n";
    write_tree(
        &root,
        &[("WORKSPACE", ""), ("p/BUILD.bazel", build), ("p/a.src", "")],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 1, "{}", out.stderr);
    assert_eq!(
        out.failure_codes,
        codes(&["lang/name-clash"]),
        "{}",
        out.stderr
    );
    assert_eq!(read_in(&root, "p/BUILD.bazel"), build);
}

/// The languages `symbols` that AXL source `src` exports.
fn inline_languages(src: &str, symbols: &[&str]) -> (tempfile::TempDir, Vec<LanguageSpec>) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("lang.axl"), src).unwrap();
    let specs = orion_axl::load(&[ExtensionRef {
        module: "inline".into(),
        root: dir.path().to_path_buf(),
        file: PathBuf::from("lang.axl"),
        symbols: symbols.iter().map(|s| s.to_string()).collect(),
    }])
    .unwrap()
    .languages
    .into_iter()
    .map(|l| l.spec)
    .collect();
    (dir, specs)
}

/// Language `p` generates a `plib` named `lib` in each directory with a
/// `.p` file, providing the directory's name as an `x` import, and in `off`
/// names `//elsewhere:t` the provider of `x` import `alias`; its `imports`
/// callback indexes an existing `plib` as the `x` import of its name, or of
/// its directory's for one named `lib`, and it indexes the packages a run
/// does not update with `generate_rules` when `INDEX_BY_GENERATING`,
/// replaced, is True. Language `u` generates a `use` in `use` importing
/// `on`, `off`, `old`, `kept` and `alias` of type `x`.
const SWITCHED_PROVIDER: &str = r#"
load("@aspect//generate/api.axl", "generate")

def _p(ctx):
    if ctx.sources.src:
        ctx.targets.add("plib", "lib", attrs = {"srcs": [s.path for s in ctx.sources.src]}, provides = [generate.Symbol("x", ctx.rel)])
    if ctx.rel == "off":
        ctx.targets.provide("//elsewhere:t", [generate.Symbol("x", "alias")])

def _imports(ctx, rule):
    return generate.Indexed(imports = [generate.ImportSpec("x", ctx.rel if rule.name == "lib" else rule.name)])

def _u(ctx):
    if ctx.rel == "use":
        ctx.targets.add("use", "use", attrs = {"deps": [generate.Import("x", i, optional = True) for i in ["on", "off", "old", "kept", "alias"]]})

p = generate.language(
    name = "p",
    api = 0,
    kinds = [generate.kind(name = "plib", non_empty = ["srcs"], mergeable = ["srcs"])],
    sources = {"src": generate.match.extensions(".p")},
    generate_rules = _p,
    imports = _imports,
    index_with_generate_rules = INDEX_BY_GENERATING,
)

u = generate.language(
    name = "u",
    api = 0,
    kinds = [generate.kind(name = "use", resolve = ["deps"])],
    generate_rules = _u,
)
"#;

/// A language switched off in a directory neither provides to the shared
/// index there nor is found through it: what it would generate and provide
/// there is not indexed, nor are its existing rules, as aspect-gazelle's
/// orion host indexed only the extensions enabled in a package. That holds
/// when the run updates the directory, and when it only indexes it, by the
/// `imports` callback or by generating (`index_with_generate_rules`). A
/// `lang` directive that leaves the language out does the same, as Gazelle
/// indexed a rule only through a language its filter passes.
#[test]
fn a_language_switched_off_neither_provides_to_nor_is_found_through_the_index() {
    let deps = |found: &[&str]| -> String {
        let mut found = found.to_vec();
        found.sort();
        if let [one] = found[..] {
            return format!("use(\n    name = \"use\",\n    deps = [\"{one}\"],\n)\n");
        }
        let mut out = String::from("use(\n    name = \"use\",\n    deps = [\n");
        for f in found {
            out.push_str(&format!("        \"{f}\",\n"));
        }
        out + "    ],\n)\n"
    };
    for (index_by_generating, update) in [(false, None), (false, Some("use")), (true, Some("use"))]
    {
        let (_dir, specs) = inline_languages(
            &SWITCHED_PROVIDER.replace(
                "INDEX_BY_GENERATING",
                if index_by_generating { "True" } else { "False" },
            ),
            &["p", "u"],
        );
        for (switch, found) in [
            (
                "",
                vec!["//on:lib", "//off:lib", "//off:old", "//elsewhere:t"],
            ),
            ("# aspect:p disabled\n\n", vec!["//on:lib"]),
            ("# aspect:lang u\n\n", vec!["//on:lib"]),
        ] {
            let found: Vec<&str> = found
                .into_iter()
                .filter(|l| {
                    // Without generating, a package only indexed provides
                    // what its imports callback says of its rules alone.
                    index_by_generating || update.is_none() || *l != "//elsewhere:t"
                })
                .collect();
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap();
            write_tree(
                &root,
                &[
                    ("WORKSPACE", ""),
                    ("on/a.p", ""),
                    (
                        "on/BUILD.bazel",
                        "plib(\n    name = \"lib\",\n    srcs = [\"a.p\"],\n)\n",
                    ),
                    ("off/b.p", ""),
                    (
                        "off/BUILD.bazel",
                        &format!(
                            "{switch}plib(\n    name = \"lib\",\n    srcs = [\"b.p\"],\n)\n\nplib(\n    name = \"old\",\n    srcs = [\"b.p\"],\n)\n"
                        ),
                    ),
                    ("use/BUILD.bazel", ""),
                ],
            );
            let out = run(
                &specs,
                &Options {
                    dirs: update.into_iter().map(Into::into).collect(),
                    index: Index::All,
                    ..options(&root)
                },
            );
            assert_eq!(out.exit_code, 0, "{}", out.stderr);
            assert_eq!(
                read_in(&root, "use/BUILD.bazel"),
                deps(&found),
                "index_by_generating = {index_by_generating}, update = {update:?}, switch = {switch:?}"
            );
        }
    }
}

/// In a package indexed by generating, a rule a language removes or empties
/// there, and that the merge of an update would delete, is not indexed,
/// unless a generated rule of its name matches it; a rule `# keep` keeps
/// still is.
#[test]
fn indexing_by_generating_leaves_out_the_rules_a_language_removes() {
    let source = SWITCHED_PROVIDER.replace("INDEX_BY_GENERATING", "True").replace(
        "    if ctx.rel == \"off\":\n",
        "    if ctx.rel == \"off\":\n        ctx.targets.remove(\"old\")\n        ctx.targets.remove(\"kept\")\n        ctx.targets.remove(\"lib\")\n",
    );
    let (_dir, specs) = inline_languages(&source, &["p", "u"]);
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("off/b.p", ""),
            (
                "off/BUILD.bazel",
                "plib(\n    name = \"lib\",\n    srcs = [\"b.p\"],\n)\n\nplib(\n    name = \"old\",\n    srcs = [\"b.p\"],\n)\n\nplib(\n    name = \"kept\",\n    srcs = [\"b.p\"],\n)  # keep\n",
            ),
            ("use/BUILD.bazel", ""),
        ],
    );
    let out = run(
        &specs,
        &Options {
            dirs: vec!["use".into()],
            index: Index::All,
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        read_in(&root, "use/BUILD.bazel"),
        "use(\n    name = \"use\",\n    deps = [\n        \"//elsewhere:t\",\n        \"//off:kept\",\n        \"//off:lib\",\n    ],\n)\n"
    );
}

/// In a package indexed by generating, whether a rule a language removes is
/// left out of the index is decided as an update's merge decides whether
/// it goes, `map_kind` applied: a rule of a `map_kind` target is left out
/// where the directory maps a rule of the declared kind to the target, and
/// indexed through `imports` elsewhere, whether the run updates the package
/// or only indexes it.
#[test]
fn indexing_by_generating_predicts_the_removal_of_a_mapped_kind_rule_as_an_update() {
    let (_dir, specs) = inline_languages(
        r#"
load("@aspect//generate/api.axl", "generate")

def _p(ctx):
    ctx.targets.remove("stale")

def _imports(ctx, rule):
    return generate.Indexed(imports = [generate.ImportSpec("x", ctx.rel + ":" + rule.name)])

def _u(ctx):
    if ctx.rel == "use":
        ctx.targets.add("use", "use", attrs = {"deps": [generate.Import("x", i, optional = True) for i in ["mapped:stale", "mapped:other", "alone:stale"]]})

p = generate.language(
    name = "p",
    api = 0,
    kinds = [generate.kind(name = "plib", non_empty = ["srcs"], mergeable = ["srcs"])],
    generate_rules = _p,
    imports = _imports,
    index_with_generate_rules = True,
)

u = generate.language(
    name = "u",
    api = 0,
    kinds = [generate.kind(name = "use", resolve = ["deps"])],
    generate_rules = _u,
)
"#,
        &["p", "u"],
    );
    let header = "load(\"//tools:p.bzl\", \"my_plib\")\n\n\
                  # gazelle:map_kind plib my_plib //tools:p.bzl\n\n";
    let stale = "my_plib(\n    name = \"stale\",\n    srcs = [\"a.p\"],\n)\n";
    let other = "plib(\n    name = \"other\",\n    srcs = [\"b.p\"],\n)\n";
    for update in [vec![], vec!["use".to_owned()]] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(
            &root,
            &[
                ("WORKSPACE", ""),
                ("mapped/BUILD.bazel", &format!("{header}{stale}\n{other}")),
                ("alone/BUILD.bazel", &format!("{header}{stale}")),
                ("use/BUILD.bazel", ""),
            ],
        );
        let out = run(
            &specs,
            &Options {
                dirs: update.clone(),
                index: Index::All,
                ..options(&root)
            },
        );
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        assert_eq!(
            read_in(&root, "use/BUILD.bazel"),
            "use(\n    name = \"use\",\n    deps = [\n        \"//alone:stale\",\n        \"//mapped:other\",\n    ],\n)\n",
            "updating {update:?}"
        );
    }
}

/// `ctx.targets.remove` leaves a `filegroup` with `srcs` or an `alias` with
/// `actual` alone unless a language of the run declares its kind, as
/// aspect-gazelle did, whose kind table held only the kinds its languages
/// registered, and deletes one without, as Gazelle's `IsEmpty` does by its
/// generic kinds; with the kind declared, by the removing language or
/// another, every such rule goes.
#[test]
fn remove_leaves_rules_of_kinds_no_language_declares() {
    const REMOVER: &str = r#"
load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    ctx.targets.remove("assets")
    ctx.targets.remove("app")
    ctx.targets.remove("assets_by_kind", "filegroup")
    ctx.targets.remove("app_by_kind", "alias")
    ctx.targets.remove("bare_assets")
    ctx.targets.remove("bare_app")

rm = generate.language(name = "rm", api = 0, generate_rules = _generate_rules)

decl = generate.language(
    name = "decl",
    api = 0,
    kinds = [
        generate.kind(name = "filegroup", non_empty = ["srcs"], mergeable = ["srcs"]),
        generate.kind(name = "alias", non_empty = ["actual"], mergeable = ["actual"]),
    ],
    generate_rules = lambda ctx: None,
)
"#;
    let build = "alias(\n    name = \"app\",\n    actual = \":lib\",\n)\n\n\
                 alias(\n    name = \"app_by_kind\",\n    actual = \":lib\",\n)\n\n\
                 filegroup(\n    name = \"assets\",\n    srcs = [\"x.txt\"],\n)\n\n\
                 filegroup(\n    name = \"assets_by_kind\",\n    srcs = [\"x.txt\"],\n)\n";
    let bare = "alias(\n    name = \"bare_app\",\n    tags = [\"x\"],\n)\n\n\
                filegroup(\n    name = \"bare_assets\",\n    data = [\"x.txt\"],\n)\n";
    for (symbols, want) in [(&["rm"][..], build), (&["rm", "decl"][..], "")] {
        let (_dir, specs) = inline_languages(REMOVER, symbols);
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        write_tree(
            &root,
            &[
                ("WORKSPACE", ""),
                ("lib/BUILD.bazel", &format!("{build}\n{bare}")),
            ],
        );
        let out = run(&specs, &options(&root));
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        assert_eq!(
            read_in(&root, "lib/BUILD.bazel"),
            want,
            "languages {symbols:?}"
        );
    }
}

/// `ctx.targets.remove(name)` of a rule whose kind is the `map_kind` target
/// of a declared kind, directly or at the end of a chain, deletes it where
/// the directory's merge maps a rule of the declared kind, which gives the
/// target the declared kind's info, and leaves it elsewhere, as Gazelle's
/// merge did.
#[test]
fn remove_deletes_a_rule_of_a_mapped_kind_where_the_merge_maps_one() {
    let (_dir, specs) = inline_language(
        r#"
load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    ctx.targets.remove("stale")
    if ctx.rel in ["generated", "chained"]:
        ctx.targets.add("lint_test", "fresh", attrs = {"srcs": ["b.txt"]})

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lint_test", loaded_from = "@lint//:defs.bzl", non_empty = ["srcs"], mergeable = ["srcs"])],
    generate_rules = _generate_rules,
)
"#,
    );
    let header = "load(\"//tools:lint.bzl\", \"my_lint_test\")\n\n\
                  # gazelle:map_kind lint_test my_lint_test //tools:lint.bzl\n\n";
    let stale = "my_lint_test(\n    name = \"stale\",\n    srcs = [\"a.txt\"],\n)\n";
    let build = format!("{header}{stale}");
    let chained = "load(\"//tools:lint.bzl\", \"my_lint_test\")\n\n\
                   # gazelle:map_kind lint_test mid_lint_test //tools:mid.bzl\n\
                   # gazelle:map_kind mid_lint_test my_lint_test //tools:lint.bzl\n\n";
    let fresh = "my_lint_test(\n    name = \"fresh\",\n    srcs = [\"b.txt\"],\n)\n";
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("generated/BUILD.bazel", &build),
            ("alone/BUILD.bazel", &build),
            ("chained/BUILD.bazel", &format!("{chained}{stale}")),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        read_in(&root, "generated/BUILD.bazel"),
        format!("{header}{fresh}")
    );
    assert_eq!(read_in(&root, "alone/BUILD.bazel"), build);
    assert_eq!(
        read_in(&root, "chained/BUILD.bazel"),
        format!("{chained}{fresh}")
    );
}

/// `ctx.targets.remove(name)` of a `filegroup` with `srcs` or an `alias`
/// with `actual`, which no language declares and `map_kind` maps a declared
/// kind to, deletes it only where the directory's merge maps a rule of the
/// declared kind, as for any other `map_kind` target: aspect-gazelle's merge
/// knew the generic kind only from that mapping, so elsewhere it kept the
/// rule.
#[test]
fn remove_keeps_a_generic_kind_a_declared_kind_maps_to_where_the_merge_maps_none() {
    let (_dir, specs) = inline_language(
        r#"
load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    ctx.targets.remove("stale")

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lint_test", loaded_from = "@lint//:defs.bzl", non_empty = ["srcs"], mergeable = ["srcs"])],
    generate_rules = _generate_rules,
)
"#,
    );
    let to_filegroup = "# gazelle:map_kind lint_test filegroup //tools:lint.bzl\n\n\
                        filegroup(\n    name = \"stale\",\n    srcs = [\"a.txt\"],\n)\n";
    let to_alias = "# gazelle:map_kind lint_test alias //tools:lint.bzl\n\n\
                    alias(\n    name = \"stale\",\n    actual = \":a\",\n)\n";
    let other = "lint_test(\n    name = \"other\",\n    srcs = [\"b.txt\"],\n)\n";
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("to_filegroup/BUILD.bazel", to_filegroup),
            ("to_alias/BUILD.bazel", to_alias),
            (
                "mapped/BUILD.bazel",
                &format!("load(\"@lint//:defs.bzl\", \"lint_test\")\n\n{to_filegroup}\n{other}"),
            ),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(read_in(&root, "to_filegroup/BUILD.bazel"), to_filegroup);
    assert_eq!(read_in(&root, "to_alias/BUILD.bazel"), to_alias);
    assert_eq!(
        read_in(&root, "mapped/BUILD.bazel"),
        "load(\"//tools:lint.bzl\", \"filegroup\")\n\n\
         # gazelle:map_kind lint_test filegroup //tools:lint.bzl\n\n\
         filegroup(\n    name = \"other\",\n    srcs = [\"b.txt\"],\n)\n"
    );
}

/// `ctx.targets.remove(name)` of a rule whose kind is a `map_kind` target
/// keeps it where the directory's merge maps only rules of a `filegroup` or
/// `alias` no language declares to that kind, the last mapping included:
/// aspect-gazelle's merge took the mapped kind's info from its kind table,
/// which held no generic kind, so it cleared no attribute of the rule.
#[test]
fn remove_keeps_a_rule_of_a_kind_mapped_from_an_undeclared_generic_kind() {
    let (_dir, specs) = inline_language(
        r#"
load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    ctx.targets.remove("stale")

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lint_test", loaded_from = "@lint//:defs.bzl", non_empty = ["srcs"], mergeable = ["srcs"])],
    generate_rules = _generate_rules,
)
"#,
    );
    let chained = "# gazelle:map_kind lint_test filegroup //tools:lint.bzl\n\
                   # gazelle:map_kind filegroup my_fg //tools:fg.bzl\n\n\
                   filegroup(\n    name = \"stale\",\n    srcs = [\"a.txt\"],\n)\n";
    let filegroup = "load(\"//tools:fg.bzl\", \"my_fg\")\n\n\
                     # gazelle:map_kind lint_test my_fg //tools:fg.bzl\n\
                     # gazelle:map_kind filegroup my_fg //tools:fg.bzl\n\n\
                     my_fg(\n    name = \"stale\",\n    srcs = [\"a.txt\"],\n)\n\n\
                     filegroup(\n    name = \"other\",\n    srcs = [\"b.txt\"],\n)\n";
    let alias = "load(\"//tools:al.bzl\", \"my_alias\")\n\n\
                 # gazelle:map_kind lint_test my_alias //tools:al.bzl\n\
                 # gazelle:map_kind alias my_alias //tools:al.bzl\n\n\
                 my_alias(\n    name = \"stale\",\n    actual = \":a\",\n)\n\n\
                 alias(\n    name = \"other\",\n    actual = \":b\",\n)\n";
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("chained/BUILD.bazel", chained),
            ("filegroup/BUILD.bazel", filegroup),
            ("alias/BUILD.bazel", alias),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        read_in(&root, "chained/BUILD.bazel"),
        format!(
            "load(\"//tools:fg.bzl\", \"my_fg\")\n\n{}",
            chained.replace("filegroup(", "my_fg(")
        )
    );
    assert_eq!(
        read_in(&root, "filegroup/BUILD.bazel"),
        filegroup.replace("filegroup(", "my_fg(")
    );
    assert_eq!(
        read_in(&root, "alias/BUILD.bazel"),
        alias.replace("\nalias(", "\nmy_alias(")
    );
}

/// `map_kind` renames a rule's first argument when it names a known kind,
/// as in `maybe(lint_test, ...)`, a generic `filegroup` included, as
/// Gazelle's update looks the argument up in a kind table holding its
/// generic kinds. A mark's kind info follows the mappings aspect-gazelle's
/// update made, whose table lacked the generic kinds, so the `filegroup`
/// argument is not the last kind mapped to `my_lint_test` for it, and
/// `ctx.targets.remove` of a `my_lint_test` rule merges with `lint_test`'s
/// info and deletes it.
#[test]
fn a_generic_first_argument_is_renamed_but_maps_no_kind_for_a_mark() {
    let (_dir, specs) = inline_language(
        r#"
load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    ctx.targets.remove("stale")

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lint_test", loaded_from = "@lint//:defs.bzl", non_empty = ["srcs"], mergeable = ["srcs"])],
    generate_rules = _generate_rules,
)
"#,
    );
    let head = "load(\"//tools:lint.bzl\", \"my_lint_test\")\n\n\
                # gazelle:map_kind lint_test my_lint_test //tools:lint.bzl\n\
                # gazelle:map_kind filegroup my_lint_test //tools:lint.bzl\n\n";
    let stale = "my_lint_test(\n    name = \"stale\",\n    srcs = [\"a.txt\"],\n)\n\n";
    let rest = "maybe(\n    lint_test,\n    name = \"other\",\n    srcs = [\"b.txt\"],\n)\n\n\
                maybe(\n    filegroup,\n    name = \"assets\",\n    srcs = [\"c.txt\"],\n)\n";
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("lib/BUILD.bazel", &format!("{head}{stale}{rest}")),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        read_in(&root, "lib/BUILD.bazel"),
        format!(
            "{head}{}",
            rest.replace("    lint_test,", "    my_lint_test,")
                .replace("    filegroup,", "    my_lint_test,")
        )
    );
}

/// A generic first argument `map_kind` renames is the last kind mapped to
/// its target for `ctx.targets.empty`, which merges with Gazelle's kind
/// table, as Gazelle's update records it (a `ctx.targets.remove` mark does
/// not count it: see the test above): a `my_lint_test` that keeps only
/// `data`, which `lint_test` counts as non-empty and `filegroup` does not,
/// is emptied by `filegroup`'s info, mapped last, and goes.
#[test]
fn a_generic_first_argument_maps_a_kind_for_an_empty_rule() {
    let (_dir, specs) = inline_language(
        r#"
load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    ctx.targets.empty("my_lint_test", "emptied")

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lint_test", loaded_from = "@lint//:defs.bzl", non_empty = ["srcs", "data"], mergeable = ["srcs"])],
    generate_rules = _generate_rules,
)
"#,
    );
    let head = "load(\"//tools:lint.bzl\", \"my_lint_test\")\n\n\
                # gazelle:map_kind lint_test my_lint_test //tools:lint.bzl\n\
                # gazelle:map_kind filegroup my_lint_test //tools:lint.bzl\n\n";
    let rest = "maybe(\n    lint_test,\n    name = \"other\",\n    srcs = [\"c.txt\"],\n)\n\n\
                maybe(\n    filegroup,\n    name = \"assets\",\n    srcs = [\"d.txt\"],\n)\n";
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            (
                "lib/BUILD.bazel",
                &format!(
                    "{head}my_lint_test(\n    name = \"emptied\",\n    data = [\"a.txt\"],\n)\n\n{rest}"
                ),
            ),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        read_in(&root, "lib/BUILD.bazel"),
        format!(
            "{head}{}",
            rest.replace("    lint_test,", "    my_lint_test,")
                .replace("    filegroup,", "    my_lint_test,")
        )
    );
}

/// `ctx.targets.remove` of a rule of a kind declared without `non_empty`
/// clears the kind's `mergeable` attributes and keeps the rule, which no
/// attribute makes non-empty: the core falls back to the generic kinds only.
#[test]
fn remove_clears_a_kind_without_non_empty_and_keeps_the_rule() {
    let (_dir, specs) = inline_language(
        r#"
load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    ctx.targets.remove("stale")

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lint_test", mergeable = ["srcs"])],
    generate_rules = _generate_rules,
)
"#,
    );
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            (
                "lib/BUILD.bazel",
                "lint_test(\n    name = \"stale\",\n    srcs = [\"a.txt\"],\n    tags = [\"t\"],\n)\n",
            ),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        read_in(&root, "lib/BUILD.bazel"),
        "lint_test(\n    name = \"stale\",\n    tags = [\"t\"],\n)\n"
    );
}

/// A rule of an `alias_kind` wrapper that an empty rule of the wrapper's
/// own kind matches is deleted by the info of the kind it wraps, as
/// Gazelle's merge decides emptiness by the wrapped kind: removed by its own
/// kind, which no language declares, a wrapper of a declared kind goes
/// without that kind's `non_empty` attributes, and so does one
/// `ctx.targets.empty` names by the wrapper's kind.
#[test]
fn an_empty_rule_of_a_wrapper_kind_deletes_by_the_wrapped_kind() {
    let (_dir, specs) = inline_language(
        r#"
load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    ctx.targets.remove("bare")
    ctx.targets.remove("full")
    ctx.targets.empty("my_wrap", "emptied")

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lint_test", loaded_from = "@lint//:defs.bzl", non_empty = ["srcs"], mergeable = ["srcs"])],
    generate_rules = _generate_rules,
)
"#,
    );
    let head = "load(\"//tools:wrap.bzl\", \"my_wrap\")\n\n\
                # gazelle:alias_kind my_wrap lint_test\n\n";
    let full = "my_wrap(\n    name = \"full\",\n    srcs = [\"a.txt\"],\n)\n";
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            (
                "lib/BUILD.bazel",
                &format!(
                    "{head}my_wrap(\n    name = \"bare\",\n    tags = [\"t\"],\n)\n\n{full}\n\
                     my_wrap(\n    name = \"emptied\",\n    tags = [\"t\"],\n)\n"
                ),
            ),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(read_in(&root, "lib/BUILD.bazel"), format!("{head}{full}"));
}

/// The kind a wrapper wraps decides its rule's emptiness by the kind table
/// the mark merges with: `ctx.targets.empty` of an `alias_kind` wrapper of
/// `filegroup` deletes a rule of the wrapper without `srcs` by the generic
/// kind's info, as Gazelle's merge does, while `ctx.targets.remove` keeps
/// one, as aspect-gazelle's table lacked the generic kinds.
#[test]
fn a_wrapper_of_filegroup_is_left_empty_by_the_mark_s_kind_table() {
    let (_dir, specs) = inline_language(
        r#"
load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    ctx.targets.empty("my_fg", "emptied")
    ctx.targets.remove("removed")

lang = generate.language(
    name = "lang",
    api = 0,
    generate_rules = _generate_rules,
)
"#,
    );
    let head = "load(\"//tools:fg.bzl\", \"my_fg\")\n\n\
                # gazelle:alias_kind my_fg filegroup\n\n";
    let removed = "my_fg(\n    name = \"removed\",\n    data = [\"b.txt\"],\n)\n";
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            (
                "lib/BUILD.bazel",
                &format!(
                    "{head}my_fg(\n    name = \"emptied\",\n    data = [\"a.txt\"],\n)\n\n{removed}"
                ),
            ),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        read_in(&root, "lib/BUILD.bazel"),
        format!("{head}{removed}")
    );
}

/// A rule `ctx.targets.remove` names and the merge keeps is indexed as an
/// existing rule nothing touched: a rule of a kind no language declares is
/// not, though the removing language indexes every rule `imports` asks it
/// about. Gazelle's merge gives the rule the empty rule's private
/// attributes, which are none, so the removal leaves no trace of the
/// language on it.
#[test]
fn a_rule_remove_keeps_is_indexed_as_an_untouched_one() {
    let (_dir, specs) = inline_languages(
        r#"
load("@aspect//generate/api.axl", "generate")

def _rm(ctx):
    ctx.targets.remove("stale")

def _imports(ctx, rule):
    return generate.Indexed(imports = [generate.ImportSpec("x", ctx.rel + ":" + rule.name)])

def _u(ctx):
    if ctx.rel == "use":
        ctx.targets.add("use", "use", attrs = {"deps": [generate.Import("x", i, optional = True) for i in ["p:stale", "p:other"]]})

rm = generate.language(
    name = "rm",
    api = 0,
    kinds = [generate.kind(name = "lint_test", non_empty = ["srcs"], mergeable = ["srcs"])],
    generate_rules = _rm,
    imports = _imports,
)

u = generate.language(
    name = "u",
    api = 0,
    kinds = [generate.kind(name = "use", resolve = ["deps"])],
    generate_rules = _u,
)
"#,
        &["rm", "u"],
    );
    let p = "my_rule(\n    name = \"stale\",\n    srcs = [\"a.txt\"],\n)\n\n\
             my_rule(\n    name = \"other\",\n    srcs = [\"b.txt\"],\n)\n";
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(
        &root,
        &[
            ("WORKSPACE", ""),
            ("p/BUILD.bazel", p),
            ("use/BUILD.bazel", ""),
        ],
    );
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(read_in(&root, "p/BUILD.bazel"), p);
    assert_eq!(read_in(&root, "use/BUILD.bazel"), "use(name = \"use\")\n");
}

/// A `None` value in a dict attribute value leaves its entry out of the
/// written dict, where aspect-gazelle panicked (`type not supported: <nil>`).
#[test]
fn none_in_a_dict_attribute_value_drops_the_entry() {
    let (_dir, specs) = inline_language(
        r#"
load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    if ctx.rel == "lib":
        ctx.targets.add("x_app", "app", attrs = {"env": {"A": "1", "B": None}})

lang = generate.language(name = "lang", api = 0, generate_rules = _generate_rules)
"#,
    );
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    write_tree(&root, &[("WORKSPACE", ""), ("lib/BUILD.bazel", "")]);
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        read_in(&root, "lib/BUILD.bazel"),
        "x_app(\n    name = \"app\",\n    env = {\n        \"A\": \"1\",\n    },\n)\n"
    );
}

fn read_in(root: &Path, p: &str) -> String {
    std::fs::read_to_string(root.join(p)).unwrap()
}
