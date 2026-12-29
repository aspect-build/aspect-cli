//! `glob()` attribute values end to end: who owns an existing glob, the
//! one-hop migration of a run over the whole repository and the root
//! directive it writes, and the language declaration a generated glob
//! needs. The languages are `test_glob` (`orion/parity/languages`), which
//! the `orion-only` parity cases run too, and languages written in the
//! test.
//!
//! Each test builds its own repository in a temporary directory and passes
//! the repository root explicitly, so nothing on the machine answers.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use orion_axl::{ExtensionRef, LanguageSpec};
use orion_core::{Loaded, Mode, Options, Output, Watch, run};

/// `orion/`; see the e2e tests.
fn orion_dir() -> PathBuf {
    match std::env::var_os("CARGO_MANIFEST_DIR") {
        Some(dir) => Path::new(&dir).join("../../orion"),
        None => std::env::current_dir().unwrap().join("orion"),
    }
}

fn test_glob() -> Vec<LanguageSpec> {
    load(ExtensionRef {
        module: "test".into(),
        root: orion_dir().join("parity/languages"),
        file: PathBuf::from("test_glob.axl"),
        symbols: vec!["test_glob".into()],
    })
}

fn load(r: ExtensionRef) -> Vec<LanguageSpec> {
    orion_axl::load(&[r])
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
    let specs = load(ExtensionRef {
        module: "inline".into(),
        root: dir.path().to_path_buf(),
        file: PathBuf::from("lang.axl"),
        symbols: vec!["lang".into()],
    });
    (dir, specs)
}

fn repo(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(root.join("MODULE.bazel"), "").unwrap();
    for (p, c) in files {
        let p = root.join(p);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, c).unwrap();
    }
    (tmp, root)
}

/// Every file below `root` by path from it, links to directories left out.
fn read_tree(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if e.file_type().unwrap().is_dir() {
                stack.push(p);
            } else if !p.is_dir() {
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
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

fn fix(specs: &[LanguageSpec], root: &Path, dirs: &[&str]) -> Output {
    let out = run(
        specs,
        &Options {
            dirs: dirs.iter().map(|d| d.to_string()).collect(),
            ..options(root)
        },
    );
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    out
}

const DIRECTIVE: &str = "# aspect:glob_ownership generator\n";

/// Packages the migration treats each its own way: a glob the generator
/// replaces, one it generates the same, one a list replaces, one a removed
/// rule would lose and one already kept.
const PACKAGES: &[(&str, &str)] = &[
    (
        "differs/BUILD.bazel",
        "# aspect:test_glob_srcs glob *.md\n\nglob_lib(\n    name = \"lib\",\n    srcs = glob([\"*.txt\"]),\n)\n",
    ),
    (
        "same/BUILD.bazel",
        "# aspect:test_glob_srcs glob a.txt,b.txt\n\nglob_lib(\n    name = \"lib\",\n    srcs = glob([\n        \"b.txt\",\n        \"a.txt\",\n    ]),\n)\n",
    ),
    (
        "list/BUILD.bazel",
        "# aspect:test_glob_srcs list a.txt\n\nglob_lib(\n    name = \"lib\",\n    srcs = glob([\"**/*.txt\"]),\n)\n",
    ),
    (
        "removed/BUILD.bazel",
        "# aspect:test_glob_srcs remove\n\nglob_lib(\n    name = \"lib\",\n    srcs = glob([\"*.txt\"]),\n)\n",
    ),
    (
        "kept/BUILD.bazel",
        "# aspect:test_glob_srcs glob *.md\n\nglob_lib(\n    name = \"lib\",\n    srcs = glob([\"*.txt\"]),  # keep\n)\n",
    ),
    ("differs/a.txt", ""),
    ("same/a.txt", ""),
    ("same/b.txt", ""),
    ("list/a.txt", ""),
    ("list/x/b.txt", ""),
    ("removed/a.txt", ""),
];

/// The packages after the migration: every glob the generator would change
/// marked `# keep`, the one it generates the same left to it.
fn migrated() -> BTreeMap<String, String> {
    let mut want: BTreeMap<String, String> = PACKAGES
        .iter()
        .map(|(p, c)| (p.to_string(), c.to_string()))
        .collect();
    for p in ["differs", "list", "removed"] {
        let f = want.get_mut(&format!("{p}/BUILD.bazel")).unwrap();
        *f = f.replace("]),\n)", "]),  # keep\n)");
    }
    want.insert("MODULE.bazel".into(), String::new());
    want
}

#[test]
fn a_whole_repository_run_migrates_once() {
    let specs = test_glob();
    let (_tmp, root) = repo(PACKAGES);
    std::fs::write(
        root.join("BUILD.bazel"),
        "# Header.\n\nexports_files([\"x\"])\n",
    )
    .unwrap();
    let out = fix(&specs, &root, &[]);
    assert_eq!(out.stderr, "");
    let mut want = migrated();
    want.insert(
        "BUILD.bazel".into(),
        format!("# Header.\n\n{DIRECTIVE}\nexports_files([\"x\"])\n"),
    );
    assert_eq!(read_tree(&root), want);

    let out = fix(&specs, &root, &[]);
    assert_eq!(read_tree(&root), want, "a second run changes nothing");
    assert_eq!(out.stderr, "");
}

#[test]
fn a_run_over_some_directories_never_migrates() {
    let specs = test_glob();
    let (_tmp, root) = repo(PACKAGES);
    let before = read_tree(&root);
    for dirs in [&["differs", "list"][..], &["."][..]] {
        let out = run(
            &specs,
            &Options {
                dirs: dirs.iter().map(|d| d.to_string()).collect(),
                recursive: if dirs == ["."] {
                    orion_core::Recursive::False
                } else {
                    orion_core::Recursive::True
                },
                ..options(&root)
            },
        );
        assert_eq!(read_tree(&root), before, "{dirs:?}: {}", out.stderr);
    }
    let out = fix(&specs, &root, &["differs", "list"]);
    assert_eq!(
        out.stderr.lines().count(),
        2,
        "each glob left as it is is logged: {}",
        out.stderr
    );
    let out = run(
        &specs,
        &Options {
            langs: vec!["test_glob".into()],
            ..options(&root)
        },
    );
    assert_eq!(
        read_tree(&root),
        before,
        "a run of named languages: {}",
        out.stderr
    );
    let out = run(
        &specs,
        &Options {
            excludes: vec!["kept".into()],
            ..options(&root)
        },
    );
    assert_eq!(
        read_tree(&root),
        before,
        "a run with exclusions: {}",
        out.stderr
    );
}

#[test]
fn a_migration_without_a_root_build_file_creates_one() {
    let specs = test_glob();
    let (_tmp, root) = repo(PACKAGES);
    fix(&specs, &root, &[]);
    let mut want = migrated();
    want.insert("BUILD.bazel".into(), DIRECTIVE.into());
    assert_eq!(read_tree(&root), want);
}

#[test]
fn a_migration_diff_shows_it_and_writes_nothing() {
    let specs = test_glob();
    let (_tmp, root) = repo(PACKAGES);
    let before = read_tree(&root);
    let out = run(
        &specs,
        &Options {
            mode: Mode::Diff,
            ..options(&root)
        },
    );
    assert_eq!(out.exit_code, 1, "{}", out.stderr);
    let diff = String::from_utf8(out.stdout).unwrap();
    assert!(
        diff.contains("+# aspect:glob_ownership generator"),
        "{diff}"
    );
    assert_eq!(diff.matches("# keep\n").count(), 3, "{diff}");
    assert_eq!(read_tree(&root), before);
}

#[test]
fn a_run_that_could_not_read_every_build_file_writes_no_directive() {
    let specs = test_glob();
    let mut files = PACKAGES.to_vec();
    files.push(("broken/BUILD.bazel", "glob_lib(\n"));
    let (_tmp, root) = repo(&files);
    let out = run(&specs, &options(&root));
    assert!(out.stderr.contains("broken/BUILD.bazel"), "{}", out.stderr);
    let tree = read_tree(&root);
    assert!(!tree.contains_key("BUILD.bazel"), "no directive: {tree:?}");
    assert!(
        tree["differs/BUILD.bazel"].contains("# keep"),
        "the marks are harmless"
    );
}

#[test]
fn a_migration_that_could_not_write_every_file_writes_no_directive() {
    let (_dir, specs) = inline_language(
        r#"
load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    ctx.targets.add("glob_lib", "lib", attrs = {"srcs": generate.Glob(["*.txt"])})

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "glob_lib", mergeable = ["srcs"])],
    generate_rules = _generate_rules,
    generates_globs = True,
)
"#,
    );
    let root_file = "glob_lib(\n    name = \"lib\",\n    srcs = glob([\"*.md\"]),\n)\n";
    // A directory where `sub`'s new BUILD file would go fails its write.
    let (_tmp, root) = repo(&[
        ("BUILD.bazel", root_file),
        ("sub/a.txt", ""),
        ("sub/BUILD.bazel/x", ""),
    ]);
    let out = run(&specs, &options(&root));
    assert!(
        out.stderr.contains("sub/BUILD.bazel: is a directory"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains(
            "generate:   the run could not write every file: fix the errors logged above"
        ),
        "{}",
        out.stderr
    );
    assert_eq!(
        std::fs::read_to_string(root.join("BUILD.bazel")).unwrap(),
        root_file.replace("]),\n)", "]),  # keep\n)"),
        "the root's glob is marked, and the directive withheld"
    );
}

#[test]
fn a_migration_keeps_the_globs_of_build_files_it_does_not_regenerate() {
    let specs = test_glob();
    let lib = "glob_lib(\n    name = \"lib\",\n    srcs = glob([\"*.txt\"]),\n)\n";
    let (_tmp, root) = repo(&[
        ("BUILD.bazel", "# gazelle:exclude excluded\n"),
        (".bazelignore", "ignored\n"),
        ("excluded/BUILD.bazel", lib),
        ("excluded/deep/BUILD", lib),
        ("ignored/BUILD.bazel", lib),
    ]);
    let out = fix(&specs, &root, &[]);
    assert_eq!(out.stderr, "");
    let kept = lib.replace("]),\n)", "]),  # keep\n)");
    let tree = read_tree(&root);
    assert_eq!(tree["excluded/BUILD.bazel"], kept);
    assert_eq!(tree["excluded/deep/BUILD"], kept);
    assert_eq!(tree["ignored/BUILD.bazel"], lib, "Bazel never reads it");
    assert_eq!(
        tree["BUILD.bazel"],
        format!("# gazelle:exclude excluded\n\n{DIRECTIVE}")
    );
}

#[test]
fn a_migration_marks_a_file_it_does_not_regenerate_without_reformatting_it() {
    let specs = test_glob();
    let messy = concat!(
        "glob_lib(name=\"a\",srcs=glob([\"*.txt\"]),deps=[\":z\",\":a\"])\n",
        "glob_lib(\n",
        "  name=\"b\",\n",
        "  srcs=glob([\"*.txt\"]) + [\"x.txt\"],  # why\n",
        "  data=glob([\n",
        "     \"*.md\"]),\n",
        ")\n",
        "glob_lib(name = \"c\", srcs = glob([\"*.txt\"]))\n",
        "load(\"//x:y.bzl\", \"m\")\n",
    );
    let marked = concat!(
        "glob_lib(name=\"a\",\n",
        "    # keep\n",
        "    srcs=glob([\"*.txt\"]),deps=[\":z\",\":a\"])\n",
        "glob_lib(\n",
        "  name=\"b\",\n",
        "  # keep\n",
        "  srcs=glob([\"*.txt\"]) + [\"x.txt\"],  # why\n",
        "  data=glob([\n",
        "     \"*.md\"]),\n",
        ")\n",
        "glob_lib(name = \"c\",\n",
        "    # keep\n",
        "    srcs = glob([\"*.txt\"]))\n",
        "load(\"//x:y.bzl\", \"m\")\n",
    );
    let (_tmp, root) = repo(&[
        ("BUILD.bazel", "# gazelle:exclude excluded\n"),
        ("excluded/BUILD.bazel", messy),
        ("excluded/a.txt", ""),
    ]);
    fix(&specs, &root, &[]);
    assert_eq!(read_tree(&root)["excluded/BUILD.bazel"], marked);

    let (_dir, specs) = inline_language(
        r#"
load("@aspect//generate/api.axl", "generate")

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "glob_lib", mergeable = ["srcs", "data"])],
    generate_rules = lambda ctx: None,
    generates_globs = True,
)
"#,
    );
    let (_tmp, root) = repo(&[
        ("BUILD.bazel", "# gazelle:exclude excluded\n"),
        ("excluded/BUILD.bazel", messy),
    ]);
    fix(&specs, &root, &[]);
    assert_eq!(
        read_tree(&root)["excluded/BUILD.bazel"],
        marked.replace("     \"*.md\"]),\n", "     \"*.md\"]),  # keep\n"),
        "a value ending its line is marked at its end"
    );
}

#[test]
fn a_migration_reads_packages_through_links_to_directories() {
    let specs = test_glob();
    let lib = "glob_lib(\n    name = \"lib\",\n    srcs = glob([\"*.txt\"]),\n)\n";
    let kept = lib.replace("]),\n)", "]),  # keep\n)");
    let output_base = tempfile::tempdir().unwrap();
    let output_base = output_base.path().canonicalize().unwrap();
    std::fs::write(output_base.join("DO_NOT_BUILD_HERE"), "").unwrap();
    std::fs::create_dir_all(output_base.join("execroot/_main/p")).unwrap();
    std::fs::write(output_base.join("execroot/_main/p/BUILD.bazel"), lib).unwrap();
    std::fs::create_dir_all(output_base.join("external/r")).unwrap();
    std::fs::write(output_base.join("external/r/BUILD.bazel"), lib).unwrap();
    let (_tmp, root) = repo(&[
        ("BUILD.bazel", "# gazelle:exclude excluded\n"),
        ("excluded/BUILD.bazel", lib),
        ("excluded/a.txt", ""),
        ("excluded/loop/.keep", ""),
        ("regenerated/BUILD.bazel", lib),
    ]);
    let link =
        |target: &Path, name: &str| std::os::unix::fs::symlink(target, root.join(name)).unwrap();
    link(&root.join("excluded"), "alias");
    link(&root, "excluded/loop/up");
    link(&root.join("regenerated"), "regenerated_alias");
    link(&output_base.join("execroot/_main"), "bazel-root");
    link(&output_base.join("execroot/_main/p"), "out");
    link(&output_base.join("external"), "ext");
    let out = fix(&specs, &root, &[]);
    assert_eq!(out.stderr, "");
    let tree = read_tree(&root);
    assert_eq!(tree["excluded/BUILD.bazel"], kept, "marked once");
    assert_eq!(tree["regenerated/BUILD.bazel"], kept);
    for p in ["execroot/_main/p/BUILD.bazel", "external/r/BUILD.bazel"] {
        assert_eq!(
            std::fs::read_to_string(output_base.join(p)).unwrap(),
            lib,
            "{p}: a package in an output base is not the repository's"
        );
    }
    assert!(tree["BUILD.bazel"].ends_with(DIRECTIVE));
}

/// A repository whose links `sdk` and `sdk2` lead to one directory outside
/// it, holding the package `pkg`, whose glob a migration would mark: the
/// outside directory, the repository's, its root and `pkg`'s BUILD file.
fn repo_linking_out() -> (tempfile::TempDir, tempfile::TempDir, PathBuf, String) {
    let lib = "glob_lib(\n    name = \"lib\",\n    srcs = glob([\"*.txt\"]),\n)\n";
    let outside = tempfile::tempdir().unwrap();
    let real = outside.path().canonicalize().unwrap();
    std::fs::create_dir_all(real.join("pkg")).unwrap();
    std::fs::write(real.join("pkg/BUILD.bazel"), lib).unwrap();
    std::fs::write(real.join("pkg/a.txt"), "").unwrap();
    let (tmp, root) = repo(&[("BUILD.bazel", ""), ("differs/BUILD.bazel", lib)]);
    std::os::unix::fs::symlink(&real, root.join("sdk")).unwrap();
    std::os::unix::fs::symlink(&real, root.join("sdk2")).unwrap();
    (outside, tmp, root, lib.to_owned())
}

/// The log of a migration that withholds the directive for `reasons`.
fn withheld(reasons: &[String]) -> String {
    let mut out =
        "generate: not writing # aspect:glob_ownership generator, so every glob stays the user's:\n"
            .to_owned();
    for r in reasons {
        out.push_str(&format!("generate:   {r}\n"));
    }
    out + "generate: then run again over the whole repository\n"
}

#[test]
fn a_migration_writes_no_file_outside_the_repository() {
    for read_only in [false, true] {
        let specs = test_glob();
        let (outside, _tmp, root, lib) = repo_linking_out();
        let real = outside.path().canonicalize().unwrap();
        let sdk_file = real.join("pkg/BUILD.bazel");
        if read_only {
            std::fs::set_permissions(&sdk_file, std::fs::Permissions::from_mode(0o444)).unwrap();
        }
        let want = withheld(&[format!(
            "sdk/pkg/BUILD.bazel and sdk2/pkg/BUILD.bazel are {}, and the run writes no file outside the repository: add # keep to srcs (line 3) there yourself, or add sdk and sdk2 to .bazelignore",
            sdk_file.display()
        )]);
        for pass in ["first", "second"] {
            let out = fix(&specs, &root, &[]);
            assert_eq!(out.stderr, want, "read-only {read_only}, {pass} run");
            assert_eq!(std::fs::read_to_string(&sdk_file).unwrap(), lib);
            let tree = read_tree(&root);
            assert_eq!(tree["BUILD.bazel"], "", "no directive");
            assert!(tree["differs/BUILD.bazel"].contains("# keep"));
        }
        std::fs::write(root.join(".bazelignore"), "sdk\n").unwrap();
        let out = fix(&specs, &root, &[]);
        assert_eq!(
            out.stderr,
            withheld(&[format!(
                "sdk2/pkg/BUILD.bazel is {}, and the run writes no file outside the repository: add # keep to srcs (line 3) there yourself, or add sdk2 to .bazelignore",
                sdk_file.display()
            )]),
            "read-only {read_only}, sdk ignored"
        );
        std::fs::write(root.join(".bazelignore"), "sdk\nsdk2\n").unwrap();
        let out = fix(&specs, &root, &[]);
        assert_eq!(out.stderr, "", "read-only {read_only}");
        assert_eq!(read_tree(&root)["BUILD.bazel"], DIRECTIVE);
        assert_eq!(std::fs::read_to_string(&sdk_file).unwrap(), lib);
    }
}

#[test]
fn a_migration_marks_no_file_it_cannot_write() {
    let specs = test_glob();
    let lib = "glob_lib(\n    name = \"lib\",\n    srcs = glob([\"*.txt\"]),\n)\n";
    let (_tmp, root) = repo(&[
        ("BUILD.bazel", "# gazelle:exclude ro\n"),
        ("ro/BUILD.bazel", lib),
        ("differs/BUILD.bazel", lib),
    ]);
    let ro = root.join("ro/BUILD.bazel");
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o444)).unwrap();
    if std::fs::OpenOptions::new().write(true).open(&ro).is_ok() {
        eprintln!("skipped: a user who can write a read-only file runs this test");
        return;
    }
    let want = withheld(&["ro/BUILD.bazel cannot be written (Permission denied (os error 13)): make it writable, add # keep to srcs (line 3) there yourself, or add ro to .bazelignore".to_owned()]);
    let out = run(
        &specs,
        &Options {
            mode: Mode::Diff,
            ..options(&root)
        },
    );
    assert_eq!(out.stderr, want, "a diff says what a fix would do");
    let diff = String::from_utf8(out.stdout).unwrap();
    assert!(!diff.contains("aspect:glob_ownership"), "{diff}");
    assert!(!diff.contains("ro/BUILD.bazel"), "{diff}");

    let out = fix(&specs, &root, &[]);
    assert_eq!(out.stderr, want);
    let tree = read_tree(&root);
    assert_eq!(tree["ro/BUILD.bazel"], lib);
    assert!(!tree["BUILD.bazel"].contains(DIRECTIVE));

    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o644)).unwrap();
    let out = fix(&specs, &root, &[]);
    assert_eq!(out.stderr, "");
    let tree = read_tree(&root);
    assert_eq!(
        tree["ro/BUILD.bazel"],
        lib.replace("]),\n)", "]),  # keep\n)")
    );
    assert!(tree["BUILD.bazel"].ends_with(DIRECTIVE));
}

/// A file the run cannot write, reached through a link too, is named by
/// both paths, each of which `.bazelignore` would have to leave out.
#[test]
fn a_migration_names_every_path_to_a_file_it_cannot_write() {
    let specs = test_glob();
    let lib = "glob_lib(\n    name = \"lib\",\n    srcs = glob([\"*.txt\"]),\n)\n";
    let (_tmp, root) = repo(&[
        ("BUILD.bazel", "# gazelle:exclude ro\n"),
        ("ro/BUILD.bazel", lib),
    ]);
    std::os::unix::fs::symlink(root.join("ro"), root.join("alias")).unwrap();
    let ro = root.join("ro/BUILD.bazel");
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o444)).unwrap();
    if std::fs::OpenOptions::new().write(true).open(&ro).is_ok() {
        eprintln!("skipped: a user who can write a read-only file runs this test");
        return;
    }
    let out = fix(&specs, &root, &[]);
    assert_eq!(
        out.stderr,
        withheld(&["alias/BUILD.bazel and ro/BUILD.bazel cannot be written (Permission denied (os error 13)): make it writable, add # keep to srcs (line 3) there yourself, or add alias and ro to .bazelignore".to_owned()])
    );
    assert_eq!(std::fs::read_to_string(&ro).unwrap(), lib);
}

#[test]
fn with_the_directive_the_generator_owns_globs() {
    let specs = test_glob();
    let mut files = PACKAGES.to_vec();
    files.push(("BUILD.bazel", DIRECTIVE));
    let (_tmp, root) = repo(&files);
    let out = fix(&specs, &root, &["differs", "list", "removed", "kept"]);
    let tree = read_tree(&root);
    assert_eq!(
        tree["differs/BUILD.bazel"],
        "# aspect:test_glob_srcs glob *.md\n\nglob_lib(\n    name = \"lib\",\n    srcs = glob([\"*.md\"]),\n)\n"
    );
    assert_eq!(
        tree["list/BUILD.bazel"],
        "# aspect:test_glob_srcs list a.txt\n\nglob_lib(\n    name = \"lib\",\n    srcs = [\"a.txt\"],\n)\n"
    );
    assert_eq!(
        tree["removed/BUILD.bazel"],
        "# aspect:test_glob_srcs remove\n"
    );
    assert_eq!(tree["kept/BUILD.bazel"], PACKAGES[4].1);
    let lost: Vec<&str> = out.stderr.lines().collect();
    assert_eq!(lost.len(), 3, "{}", out.stderr);
    assert!(lost[0].ends_with("differs/BUILD.bazel:5.12-5.27: srcs: the merge drops a.txt, which this glob matched; mark srcs # keep to keep the glob"), "{}", lost[0]);
    assert!(
        lost[1].contains("list/BUILD.bazel:5.12-5.30: srcs: the merge drops x/b.txt,"),
        "{}",
        lost[1]
    );
    assert!(lost[2].contains("removed/BUILD.bazel"), "{}", lost[2]);
}

#[test]
fn the_ownership_query_answers_as_the_merge_does() {
    let (_dir, specs) = inline_language(
        r#"
load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    if ctx.build_file == None:
        return
    for r in ctx.build_file.rules:
        o = r.ownership("srcs")
        print("%s %s %s" % (ctx.rel, o.state, o.kept_by))

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "glob_lib", mergeable = ["srcs"])],
    generate_rules = _generate_rules,
    generates_globs = True,
)
"#,
    );
    let files = [
        (
            "a/BUILD.bazel",
            "glob_lib(name = \"lib\", srcs = glob([\"*.txt\"]))\n",
        ),
        (
            "b/BUILD.bazel",
            "glob_lib(name = \"lib\", srcs = glob([\"*.txt\"]) + [\"k\",  # keep\n])\n",
        ),
    ];
    let (_tmp, root) = repo(&files);
    let out = run(&specs, &options(&root));
    assert_eq!(
        out.stderr, "a kept value\nb kept value\n",
        "a migration answers as the user's"
    );
    assert!(
        std::fs::read_to_string(root.join("a/BUILD.bazel"))
            .unwrap()
            .contains("# keep"),
        "a glob no merge decided is the user's"
    );
    for (p, c) in files {
        std::fs::write(root.join(p), c).unwrap();
    }
    std::fs::write(root.join("BUILD.bazel"), DIRECTIVE).unwrap();
    let out = run(&specs, &options(&root));
    assert_eq!(out.stderr, "a owned None\nb partial None\n");
}

#[test]
fn a_glob_of_a_merged_attribute_needs_the_declaration() {
    let src = |declared: &str| {
        format!(
            r#"
load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    ctx.targets.add("glob_lib", "lib", attrs = {{"srcs": generate.Glob(["*.txt"]), "data": generate.Glob(["*.md"])}})

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "glob_lib", mergeable = ["srcs"])],
    generate_rules = _generate_rules,{declared}
)
"#
        )
    };
    let (_tmp, root) = repo(&[]);
    let (_dir, specs) = inline_language(&src(""));
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 1);
    assert_eq!(
        out.stderr,
        "generate: : critical: lang: rule \"lib\" of kind \"glob_lib\": attribute \"srcs\", which the kind merges, is a generate.Glob; declare the language with generates_globs = True\n"
    );
    assert!(!root.join("BUILD.bazel").exists());
    let (_dir, specs) = inline_language(&src("\n    generates_globs = True,"));
    let out = run(&specs, &options(&root));
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(
        std::fs::read_to_string(root.join("BUILD.bazel")).unwrap(),
        format!(
            "{DIRECTIVE}\nglob_lib(\n    name = \"lib\",\n    srcs = glob([\"*.txt\"]),\n    data = glob([\"*.md\"]),\n)\n"
        )
    );
}

#[test]
fn a_watch_session_migrates_in_its_first_cycle_only() {
    let specs = test_glob();
    let (_tmp, root) = repo(PACKAGES);
    let mut watch = Watch::new(
        Box::new(move || {
            Ok(Loaded {
                specs: specs.clone(),
                files: Vec::new(),
            })
        }),
        options(&root),
    );
    let first = watch.cycle(&[], true);
    assert_eq!(first.output.exit_code, 0, "{}", first.output.stderr);
    let mut want = migrated();
    want.insert("BUILD.bazel".into(), DIRECTIVE.into());
    assert_eq!(read_tree(&root), want);
    let written: Vec<PathBuf> = first.written.iter().map(|w| root.join(w)).collect();
    let second = watch.cycle(&written, false);
    assert!(second.written.is_empty(), "{:?}", second.written);
    assert_eq!(read_tree(&root), want);
    std::fs::write(root.join("differs/c.md"), "").unwrap();
    let third = watch.cycle(&[root.join("differs/c.md")], false);
    assert!(
        third.written.is_empty(),
        "the kept glob stays: {:?}",
        third.written
    );
}

/// A migration marks the globs of a rule `ctx.targets.remove` names and the
/// merge keeps, as of any rule no language generated: the merge gives the
/// rule the empty rule's private attributes, which are none, as Gazelle's
/// does, so the removal leaves no trace of the language on it.
#[test]
fn a_migration_marks_the_globs_of_a_rule_remove_keeps() {
    let (_dir, specs) = inline_language(
        r#"
load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    ctx.targets.remove("stale")

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [
        generate.kind(name = "glob_test", non_empty = ["srcs", "data"], mergeable = ["srcs"]),
        generate.kind(name = "glob_data", mergeable = ["data"]),
    ],
    generate_rules = _generate_rules,
    generates_globs = True,
)
"#,
    );
    let rule = |name: &str| {
        format!(
            "glob_test(\n    name = \"{name}\",\n    srcs = [\"a.txt\"],\n    data = glob([\"*.dat\"]),\n)\n"
        )
    };
    let (_tmp, root) = repo(&[(
        "lib/BUILD.bazel",
        &format!("{}\n{}", rule("stale"), rule("other")),
    )]);
    fix(&specs, &root, &[]);
    assert_eq!(
        std::fs::read_to_string(root.join("lib/BUILD.bazel")).unwrap(),
        format!(
            "{}\n{}",
            rule("stale").replace("    srcs = [\"a.txt\"],\n", ""),
            rule("other")
        )
        .replace("]),\n)", "]),  # keep\n)")
    );
}
