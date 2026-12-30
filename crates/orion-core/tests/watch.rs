//! Watch mode's invariant: after every cycle the tree is what a fresh run on
//! the same tree leaves, and the cycle prints what that run prints.
//!
//! Each test builds a repository in a temporary directory, runs a scripted
//! sequence of edits through a [`Watch`], passing each cycle the paths the
//! edit changed as a watcher reports them, and before each cycle copies the
//! tree for a fresh run to compare with. The edits cover adding and removing
//! source files and directories, changing imports, adding directives,
//! editing generated BUILD files by hand, renaming packages, paths only
//! `ctx.list_dir`, `ctx.has_file` and `ctx.glob` read, contributions to directories
//! above, the directories below in which a rule is generated
//! (`ctx.generates_rules`), an edit of a kept `srcs` that changes what a rule provides, a
//! failing cycle, a batch of only the session's own writes, a batch of
//! writes made before the first cycle, a rename back to what it read, files
//! made between a callback's listing of their directory and the walk's, writes in the first cycle's second
//! on a file system with whole-second times (an HFS+ image, on macOS), a
//! rescan (one finding a new `.gitignore` that a `.gitignore` above leaves
//! out), `.gitignore` files added, edited and removed, `git add -f` and `git
//! rm --cached` of an ignored file, seen at the next cycle and by a rescan,
//! and a `.gitignore` edit that matches a tracked file, a driver of the repository's own that skips resolution, and an
//! extension's data file (`generate.data_file`) changing. Some
//! steps also pin which directories were generated again, so the cycles stay
//! incremental.
//!
//! Cycles are driven directly, without a watcher. Only the whole-second test
//! reads the clock: it retries until its writes land in the second it
//! needs. The test of files made between two listings writes them from
//! another thread, and retries until they land between the two.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use orion_axl::{ExtensionRef, LanguageSpec};
use orion_core::{Cycle, Index, Loaded, Options, Watch, run};

/// `orion/`; see the e2e tests.
fn orion_dir() -> PathBuf {
    match std::env::var_os("CARGO_MANIFEST_DIR") {
        Some(dir) => Path::new(&dir).join("../../orion"),
        None => std::env::current_dir().unwrap().join("orion"),
    }
}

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

fn write(root: &Path, path: &str, content: &str) {
    let p = root.join(path);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, content).unwrap();
}

fn read_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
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
                out.insert(rel, std::fs::read(&p).unwrap());
            }
        }
    }
    out
}

/// Copies the tree at `from` to `to`, empty directories too, which a git
/// repository needs.
fn copy_tree(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap().flatten() {
        let (p, q) = (e.path(), to.join(e.file_name()));
        if p.is_dir() {
            copy_tree(&p, &q);
        } else {
            std::fs::copy(&p, &q).unwrap();
        }
    }
}

/// A repository under watch, and the fresh runs it is held to.
struct Session {
    tmp: tempfile::TempDir,
    root: PathBuf,
    specs: Vec<LanguageSpec>,
    options: fn(&Path) -> Options,
    watch: Watch,
    step: usize,
}

impl Session {
    /// A repository of `files` named `repo`, watched with `options`.
    fn new(
        specs: Vec<LanguageSpec>,
        files: &[(&str, &str)],
        options: fn(&Path) -> Options,
    ) -> Session {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp
            .path()
            .canonicalize()
            .unwrap()
            .join("watched")
            .join("repo");
        Session::at(tmp, root, specs, files, options)
    }

    /// [`Session::new`] with the repository at `root`, and the fresh runs
    /// under `tmp`.
    fn at(
        tmp: tempfile::TempDir,
        root: PathBuf,
        specs: Vec<LanguageSpec>,
        files: &[(&str, &str)],
        options: fn(&Path) -> Options,
    ) -> Session {
        for (p, c) in files {
            write(&root, p, c);
        }
        let loaded = specs.clone();
        let watch = Watch::new(
            Box::new(move || {
                Ok(Loaded {
                    specs: loaded.clone(),
                    files: Vec::new(),
                })
            }),
            Options {
                jobs: 3,
                ..options(&root)
            },
        );
        Session {
            tmp,
            root,
            specs,
            options,
            watch,
            step: 0,
        }
    }

    fn write(&self, path: &str, content: &str) {
        write(&self.root, path, content);
    }

    fn remove(&self, path: &str) {
        let p = self.root.join(path);
        if p.is_dir() {
            std::fs::remove_dir_all(p).unwrap();
        } else {
            std::fs::remove_file(p).unwrap();
        }
    }

    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.root.join(path)).unwrap()
    }

    /// Runs a cycle after `changed` changed, and checks it left the tree as
    /// a fresh run on the tree before the cycle does, printing the same.
    /// When it wrote files, the watcher reports them next: that cycle, the
    /// session's own, must change nothing.
    fn cycle(&mut self, what: &str, changed: &[&str]) -> Cycle {
        let cycle = self.check(what, changed);
        if !cycle.written.is_empty() {
            let written: Vec<&str> = cycle.written.iter().map(String::as_str).collect();
            let own = self.check(&format!("{what}: its own writes"), &written);
            assert!(own.own && own.written.is_empty(), "{what}: {own:?}");
            assert_eq!(own.regenerated.len(), written.len(), "{what}: {own:?}");
            let again = self.watch.cycle(
                &written.iter().map(PathBuf::from).collect::<Vec<_>>(),
                false,
            );
            assert!(
                !again.ran && again.own,
                "{what}: writes read again run nothing"
            );
        }
        cycle
    }

    fn check(&mut self, what: &str, changed: &[&str]) -> Cycle {
        self.step += 1;
        let fresh = self
            .tmp
            .path()
            .canonicalize()
            .unwrap()
            .join(format!("fresh{}", self.step))
            .join("repo");
        copy_tree(&self.root, &fresh);
        let paths: Vec<PathBuf> = changed.iter().map(PathBuf::from).collect();
        let cycle = self.watch.cycle(&paths, false);
        assert!(cycle.ran, "step {} ({what}) ran nothing", self.step);
        let want = run(&self.specs, &(self.options)(&fresh));
        let got_tree = read_tree(&self.root);
        let want_tree = read_tree(&fresh);
        for path in got_tree.keys().chain(want_tree.keys()) {
            assert_eq!(
                got_tree
                    .get(path)
                    .map(|b| String::from_utf8_lossy(b).into_owned()),
                want_tree
                    .get(path)
                    .map(|b| String::from_utf8_lossy(b).into_owned()),
                "step {} ({what}): {path} differs from a fresh run",
                self.step
            );
        }
        let fresh_root = fresh.to_string_lossy().into_owned();
        let root = self.root.to_string_lossy().into_owned();
        assert_eq!(
            (
                cycle.output.exit_code,
                &cycle.output.stdout,
                cycle.output.stderr.clone()
            ),
            (
                want.exit_code,
                &want.stdout,
                want.stderr.replace(&fresh_root, &root)
            ),
            "step {} ({what}): the output differs from a fresh run's",
            self.step
        );
        cycle
    }
}

fn go_options(root: &Path) -> Options {
    Options {
        work_dir: root.to_path_buf(),
        repo_root: Some(root.to_path_buf()),
        jobs: 1,
        ..Options::default()
    }
}

#[test]
fn go_edits_match_a_fresh_run_after_every_cycle() {
    let specs = repo_languages(&[
        ("extensions/visibility", "visibility.axl", "visibility"),
        ("extensions/proto", "proto.axl", "proto"),
        ("extensions/go", "go.axl", "go"),
    ]);
    let mut s = Session::new(
        specs,
        &[
            ("WORKSPACE", ""),
            ("go.mod", "module example.com/m\n\ngo 1.22\n"),
            ("BUILD.bazel", ""),
            ("util/util.go", "package util\n\nconst X = 1\n"),
            (
                "lib/lib.go",
                "package lib\n\nimport (\n\t_ \"embed\"\n\n\t\"example.com/m/util\"\n)\n\n//go:embed data/*.txt\nvar data string\n\nvar Y = util.X\n",
            ),
            ("lib/data/x.txt", "x\n"),
            (
                "cmd/main.go",
                "package main\n\nimport \"example.com/m/lib\"\n\nfunc main() { _ = lib.Y }\n",
            ),
            ("api/api.proto", "syntax = \"proto3\";\n\npackage api;\n"),
        ],
        go_options,
    );
    s.cycle("the first cycle", &[]);
    assert!(s.read("cmd/BUILD.bazel").contains("\"//lib\""));

    s.write("util/extra.go", "package util\n\nconst Z = 2\n");
    let c = s.cycle("add a source file", &["util/extra.go"]);
    assert_eq!(c.regenerated, vec!["util"]);
    assert_eq!(c.written, vec!["util/BUILD.bazel"]);

    s.write(
        "cmd/main.go",
        "package main\n\nimport (\n\t\"example.com/m/lib\"\n\t\"example.com/m/util\"\n)\n\nfunc main() { _ = lib.Y + util.Z }\n",
    );
    let c = s.cycle("change an import", &["cmd/main.go"]);
    assert_eq!(c.regenerated, vec!["cmd"]);
    assert!(s.read("cmd/BUILD.bazel").contains("\"//util\""));

    s.write("lib/data/y.txt", "y\n");
    s.cycle(
        "add a file only an embed pattern reads",
        &["lib/data/y.txt"],
    );
    assert!(s.read("lib/BUILD.bazel").contains("data/y.txt"));

    s.remove("util/extra.go");
    s.cycle("remove a source file", &["util/extra.go"]);

    s.write(
        "lib/BUILD.bazel",
        &format!(
            "{}\n# gazelle:go_naming_convention go_default_library\n",
            s.read("lib/BUILD.bazel")
        ),
    );
    s.cycle("add a directive by hand", &["lib/BUILD.bazel"]);
    assert!(
        s.read("cmd/BUILD.bazel")
            .contains("//lib:go_default_library")
    );

    s.write(
        "tool/tool.go",
        "package tool\n\nimport \"example.com/m/lib\"\n\nvar T = lib.Y\n",
    );
    s.cycle("add a directory", &["tool", "tool/tool.go"]);
    assert!(s.root.join("tool/BUILD.bazel").exists());

    let cmd = s.read("cmd/BUILD.bazel");
    let without_deps: String = cmd
        .lines()
        .filter(|l| !l.contains("deps") && !l.contains("\"//"))
        .map(|l| format!("{l}\n"))
        .collect();
    s.write("cmd/BUILD.bazel", &without_deps);
    s.cycle("edit a generated BUILD file by hand", &["cmd/BUILD.bazel"]);

    std::fs::rename(s.root.join("util"), s.root.join("common")).unwrap();
    s.cycle("rename a package directory", &["util", "common"]);

    let lib = s
        .read("lib/lib.go")
        .replace("example.com/m/util", "example.com/m/common")
        .replace("util.X", "common.X");
    s.write("lib/lib.go", &lib);
    s.cycle("follow the rename in an import", &["lib/lib.go"]);
    assert!(s.read("lib/BUILD.bazel").contains("\"//common\""));

    s.remove("tool");
    s.cycle("remove a directory", &["tool"]);

    s.write(
        "BUILD.bazel",
        "# gazelle:resolve go example.com/m/common //third_party:common\n",
    );
    s.cycle("add a resolve directive at the root", &["BUILD.bazel"]);
    assert!(s.read("lib/BUILD.bazel").contains("//third_party:common"));

    s.write(
        "BUILD.bazel",
        "# gazelle:resolve go example.com/m/common //third_party:common\n# gazelle:exclude cmd\n",
    );
    s.cycle("exclude a directory", &["BUILD.bazel"]);

    let root = s.read("BUILD.bazel");
    s.write("BUILD.bazel", &format!("# A comment.\n{root}"));
    let c = s.cycle(
        "edit the root BUILD file without changing its directives",
        &["BUILD.bazel"],
    );
    assert_eq!(
        c.regenerated,
        vec![""],
        "the configuration below is unchanged"
    );

    s.write(
        "api/api.proto",
        "syntax = \"proto3\";\n\npackage api;\n\nmessage M {}\n",
    );
    s.cycle("change a proto file", &["api/api.proto"]);

    let full = s.watch.cycle(&[], true);
    assert!(
        full.ran && full.written.is_empty(),
        "a rescan changes nothing on a generated tree"
    );
}

/// A language whose root rule lists what each directory contributes,
/// whether a file elsewhere exists and what a `glob()` of the root package
/// holds, and that fails on a file named `bad.src`.
const CONTRIBUTING: &str = r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    srcs = [s.path for s in ctx.sources.src]
    if "bad.src" in srcs:
        fail("bad source in " + ctx.rel)
    if ctx.rel == "":
        names = sorted([c.value for c in ctx.contributions("name")])
        attrs = {"names": names, "flag": ctx.has_file("conf/flag.txt")}
        globbed = ctx.glob(["conf/**/*.txt"])
        if globbed:
            attrs["globbed"] = globbed
        ctx.targets.add("index", "all", attrs = attrs)
        return
    if srcs:
        name = ctx.rel.split("/")[-1]
        ctx.contribute("", "name", name)
        ctx.targets.add("lib", name, attrs = {"srcs": srcs})

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [
        generate.kind(name = "lib", non_empty = ["srcs"], mergeable = ["srcs"]),
        generate.kind(name = "index", mergeable = ["names", "flag", "globbed"]),
    ],
    sources = {"src": generate.match.extensions(".src")},
    generate_rules = _generate_rules,
)
"#;

fn index_all(root: &Path) -> Options {
    Options {
        index: Index::All,
        ..go_options(root)
    }
}

#[test]
fn contributions_reads_and_failures_match_a_fresh_run() {
    let (_dir, specs) = inline_language(CONTRIBUTING);
    let mut s = Session::new(
        specs,
        &[
            ("WORKSPACE", ""),
            ("BUILD.bazel", ""),
            ("a/a.src", ""),
            ("b/b.src", ""),
            ("conf/README", ""),
        ],
        index_all,
    );
    s.cycle("the first cycle", &[]);
    assert!(s.read("BUILD.bazel").contains("\"a\""));

    s.write("c/d/c.src", "");
    s.cycle("a new directory contributes", &["c", "c/d", "c/d/c.src"]);
    assert!(s.read("BUILD.bazel").contains("\"d\""));

    s.write("conf/flag.txt", "");
    let c = s.cycle("a file only has_file reads appears", &["conf/flag.txt"]);
    assert!(
        c.regenerated.contains(&String::new()),
        "{:?}",
        c.regenerated
    );
    assert!(s.read("BUILD.bazel").contains("flag = True"));

    s.write("conf/deep/g.txt", "");
    s.cycle(
        "a directory only a glob enters appears",
        &["conf/deep", "conf/deep/g.txt"],
    );
    assert!(s.read("BUILD.bazel").contains("\"conf/deep/g.txt\""));
    s.write("conf/deep/h.txt", "");
    s.cycle("a file appears in it", &["conf/deep/h.txt"]);
    assert!(s.read("BUILD.bazel").contains("\"conf/deep/h.txt\""));
    s.write("conf/deep/BUILD.bazel", "");
    s.cycle("it becomes a subpackage", &["conf/deep/BUILD.bazel"]);
    assert!(!s.read("BUILD.bazel").contains("conf/deep/"));

    s.write("a/bad.src", "");
    let c = s.cycle("a callback fails", &["a/bad.src"]);
    assert_ne!(c.output.exit_code, 0);
    assert!(c.written.is_empty());

    s.remove("a/bad.src");
    s.remove("b");
    s.cycle(
        "the failure goes and a directory with it",
        &["a/bad.src", "b"],
    );
    assert!(!s.read("BUILD.bazel").contains("\"b\""));
}

/// A language whose root rule lists the directories below in which a rule
/// is generated (`ctx.generates_rules`), out of a fixed few.
const CREATING: &str = r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    if ctx.rel == "":
        ctx.targets.add("index", "all", attrs = {
            "generated": [d for d in ["a", "a/b", "c"] if ctx.generates_rules(d)],
        })
        return
    srcs = [s.path for s in ctx.sources.src]
    if srcs:
        ctx.targets.add("lib", ctx.rel.split("/")[-1], attrs = {"srcs": srcs})

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [
        generate.kind(name = "lib", non_empty = ["srcs"], mergeable = ["srcs"]),
        generate.kind(name = "index", mergeable = ["generated"]),
    ],
    sources = {"src": generate.match.extensions(".src")},
    generate_rules = _generate_rules,
)
"#;

#[test]
fn generated_rules_below_match_a_fresh_run() {
    let (_dir, specs) = inline_language(CREATING);
    let mut s = Session::new(
        specs,
        &[("WORKSPACE", ""), ("BUILD.bazel", ""), ("a/b/b.src", "")],
        index_all,
    );
    s.cycle("the first cycle", &[]);
    assert!(s.read("BUILD.bazel").contains(r#"generated = ["a/b"]"#));

    s.write("a/a.src", "");
    let c = s.cycle("a directory gets its first rule", &["a/a.src"]);
    assert!(
        c.regenerated.contains(&String::new()),
        "{:?}",
        c.regenerated
    );
    assert!(s.read("BUILD.bazel").contains(r#""a/b","#));
    assert!(s.read("BUILD.bazel").contains(r#""a","#));

    s.write("c/c.txt", "");
    s.cycle("a directory with no rule stays out", &["c", "c/c.txt"]);
    assert!(!s.read("BUILD.bazel").contains(r#""c""#));

    s.remove("a/a.src");
    s.remove("a/BUILD.bazel");
    s.cycle(
        "a directory that loses its rule drops out",
        &["a/a.src", "a/BUILD.bazel"],
    );
    assert!(s.read("BUILD.bazel").contains(r#"generated = ["a/b"]"#));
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

#[test]
fn a_cycle_with_a_failing_error_writes_its_files_and_the_session_goes_on() {
    let (_dir, specs) = inline_language(FAILING);
    let mut s = Session::new(
        specs,
        &[("WORKSPACE", ""), ("a/ok.src", ""), ("b/fine.src", "")],
        index_all,
    );
    s.cycle("the first cycle", &[]);

    s.write("a/x.bad", "");
    s.write("b/more.src", "");
    let c = s.cycle("a source fails to resolve", &["a/x.bad", "b/more.src"]);
    assert_eq!(c.output.exit_code, 1, "{}", c.output.stderr);
    assert_eq!(
        c.output.failure_codes,
        ["lang/bad-source".to_owned()].into()
    );
    assert!(s.read("a/BUILD.bazel").contains("\"x.bad\""));
    assert!(s.read("b/BUILD.bazel").contains("//dep:more"));

    s.remove("a/x.bad");
    let c = s.cycle("the failing source goes", &["a/x.bad"]);
    assert_eq!(c.output.exit_code, 0, "{}", c.output.stderr);
    assert!(!s.read("a/BUILD.bazel").contains("x.bad"));
}

/// A driver that merges and emits without resolving.
const UNRESOLVED_DRIVER: &str = r#"def run(run):
    dirs = run.walk()
    run.configure(dirs)
    run.extract(dirs)
    run.generate(dirs)
    run.merge(dirs)
    run.emit(dirs)
"#;

fn own_driver(root: &Path) -> Options {
    Options {
        driver: orion_axl::Driver::File {
            root: root.to_path_buf(),
            file: PathBuf::from("tools/driver.axl"),
            symbol: "run".into(),
        },
        ..index_all(root)
    }
}

#[test]
fn a_driver_of_its_own_matches_a_fresh_run() {
    let (_dir, specs) = inline_language(CONTRIBUTING);
    let mut s = Session::new(
        specs,
        &[
            ("WORKSPACE", ""),
            ("BUILD.bazel", ""),
            ("tools/driver.axl", UNRESOLVED_DRIVER),
            ("a/a.src", ""),
            ("b/b.src", ""),
        ],
        own_driver,
    );
    s.cycle("the first cycle", &[]);
    s.write("a/c.src", "");
    let c = s.cycle("add a source file", &["a/c.src"]);
    assert_eq!(c.regenerated, vec!["a"], "what a contributes is unchanged");
    s.write("b/BUILD.bazel", "# by hand\n");
    s.cycle("edit a BUILD file by hand", &["b/BUILD.bazel"]);
}

/// A language whose rule in each directory lists the names its data file
/// gives that directory.
const TABLE: &str = r#"load("@aspect//generate/api.axl", "generate")

_TABLE = generate.data_file("./names.json")

def _generate_rules(ctx):
    names = _TABLE.json().get(ctx.rel)
    if names:
        ctx.targets.add("index", "names", attrs = {"names": names})

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "index", mergeable = ["names"])],
    generate_rules = _generate_rules,
)
"#;

#[test]
fn a_changed_data_file_loads_the_languages_again() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("repo");
    for (p, c) in [
        ("WORKSPACE", ""),
        ("a/BUILD.bazel", ""),
        ("tools/lang.axl", TABLE),
        ("tools/names.json", r#"{"a": ["first"]}"#),
    ] {
        write(&root, p, c);
    }
    let module = root.clone();
    let mut watch = Watch::new(
        Box::new(move || {
            let extensions = orion_axl::load(&[ExtensionRef {
                module: "repo".into(),
                root: module.clone(),
                file: PathBuf::from("tools/lang.axl"),
                symbols: vec!["lang".into()],
            }])
            .unwrap();
            Ok(Loaded {
                specs: extensions.languages.into_iter().map(|l| l.spec).collect(),
                files: extensions.files,
            })
        }),
        go_options(&root),
    );
    let read = || std::fs::read_to_string(root.join("a/BUILD.bazel")).unwrap();
    assert_eq!(watch.cycle(&[], false).output.exit_code, 0);
    assert!(read().contains("\"first\""), "{}", read());

    write(&root, "tools/names.json", r#"{"a": ["second"]}"#);
    let c = watch.cycle(&[PathBuf::from("tools/names.json")], false);
    assert_eq!(c.output.exit_code, 0, "{:?}", c.output);
    assert!(read().contains("\"second\""), "{}", read());
}

const CONSTANTS: &str = r#"load("@aspect//generate/api.axl", "generate")
load("./names.bzl", "NAMES")

def _generate_rules(ctx):
    names = NAMES.get(ctx.rel)
    if names:
        ctx.targets.add("index", "names", attrs = {"names": names})

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "index", mergeable = ["names"])],
    generate_rules = _generate_rules,
)
"#;

#[test]
fn a_changed_bzl_file_loads_the_languages_again() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("repo");
    for (p, c) in [
        ("WORKSPACE", ""),
        ("a/BUILD.bazel", ""),
        ("tools/lang.axl", CONSTANTS),
        ("tools/names.bzl", r#"NAMES = {"a": ["first"]}"#),
    ] {
        write(&root, p, c);
    }
    let module = root.clone();
    let mut watch = Watch::new(
        Box::new(move || {
            let extensions = orion_axl::load(&[ExtensionRef {
                module: "repo".into(),
                root: module.clone(),
                file: PathBuf::from("tools/lang.axl"),
                symbols: vec!["lang".into()],
            }])
            .unwrap();
            Ok(Loaded {
                specs: extensions.languages.into_iter().map(|l| l.spec).collect(),
                files: extensions.files,
            })
        }),
        go_options(&root),
    );
    let read = || std::fs::read_to_string(root.join("a/BUILD.bazel")).unwrap();
    assert_eq!(watch.cycle(&[], false).output.exit_code, 0);
    assert!(read().contains("\"first\""), "{}", read());

    write(&root, "tools/names.bzl", r#"NAMES = {"a": ["second"]}"#);
    let c = watch.cycle(&[PathBuf::from("tools/names.bzl")], false);
    assert_eq!(c.output.exit_code, 0, "{:?}", c.output);
    assert!(read().contains("\"second\""), "{}", read());
}

/// Waits out the margin [`Watch::rescan`] looks back by, so that what was
/// written before is behind the next rescan's horizon.
fn past_rescan_margin() {
    std::thread::sleep(orion_core::watch::RESCAN_MARGIN * 2);
}

/// Rescans until one runs nothing, at most three, and returns what the ones
/// that ran wrote: changes come back once as the session's own.
fn rescan_until_quiet(s: &mut Session) -> Vec<String> {
    let mut written = Vec::new();
    for _ in 0..3 {
        past_rescan_margin();
        match s.watch.rescan() {
            None => return written,
            Some(c) => written.extend(c.written),
        }
    }
    panic!("the tree never went quiet; wrote {written:?}");
}

#[test]
fn a_rescan_catches_up_with_changes_no_event_reported() {
    let (_dir, specs) = inline_language(CONTRIBUTING);
    let mut s = Session::new(
        specs,
        &[
            ("WORKSPACE", ""),
            ("BUILD.bazel", ""),
            ("a/a.src", ""),
            ("b/b.src", ""),
        ],
        index_all,
    );
    s.cycle("the first cycle", &[]);
    let before = read_tree(&s.root);
    assert_eq!(rescan_until_quiet(&mut s), Vec::<String>::new());
    assert_eq!(read_tree(&s.root), before, "a quiet rescan writes nothing");

    // Changes the watcher never reports: a new source, a new directory and
    // a removed one.
    s.write("a/more.src", "");
    s.write("c/c.src", "");
    s.remove("b");
    let fresh = s
        .tmp
        .path()
        .canonicalize()
        .unwrap()
        .join("rescan")
        .join("repo");
    copy_tree(&s.root, &fresh);
    let c = s.watch.rescan().expect("the rescan finds the changes");
    assert!(c.ran, "{c:?}");
    let want = run(&s.specs, &(s.options)(&fresh));
    assert_eq!(want.exit_code, 0, "{}", want.stderr);
    assert_eq!(
        read_tree(&s.root),
        read_tree(&fresh),
        "the rescan leaves what a fresh run does"
    );
    assert!(s.read("a/BUILD.bazel").contains("more.src"));
    assert!(s.read("BUILD.bazel").contains("\"c\""));
    assert!(!s.read("BUILD.bazel").contains("\"b\""));
    let after = read_tree(&s.root);
    assert_eq!(rescan_until_quiet(&mut s), Vec::<String>::new());
    assert_eq!(read_tree(&s.root), after, "a quiet rescan writes nothing");
}

/// FSEvents can report a write made before it started watching, which the
/// first cycle read: with it, a batch of only paths the first cycle listed
/// and read as they are runs nothing, while a path it did not list (one
/// removed before it) and a write made after it run. inotify reports no such
/// writes, so without FSEvents every batch runs.
#[test]
fn a_change_made_before_the_first_cycle_runs_nothing_with_fsevents() {
    let (_dir, specs) = inline_language(CONTRIBUTING);
    let mut s = Session::new(
        specs,
        &[
            ("WORKSPACE", ""),
            ("BUILD.bazel", ""),
            ("a/a.src", ""),
            ("b/b.src", ""),
        ],
        index_all,
    );
    s.remove("b");
    s.cycle("the first cycle", &[]);
    let late: Vec<PathBuf> = ["a", "a/a.src"].into_iter().map(PathBuf::from).collect();
    if cfg!(target_os = "macos") {
        let c = s.watch.cycle(&late, false);
        assert!(!c.ran && c.own, "{c:?}");
    } else {
        s.cycle("a batch the first cycle read", &["a", "a/a.src"]);
    }
    s.cycle("a path removed before the first cycle", &["b", "b/b.src"]);
    s.write("a/a.src", "x");
    s.cycle("a write after the first cycle", &["a/a.src"]);
}

/// A rename back restores what the first cycle listed, status and all, but
/// the session last read the renamed tree, so a report of the restored
/// path runs: a directory's, whose listing a lookup can have cached as
/// missing while it was gone, and a file's.
#[test]
fn a_rename_back_to_what_the_first_cycle_read_runs() {
    let (_dir, specs) = inline_language(CONTRIBUTING);
    let mut s = Session::new(
        specs,
        &[
            ("WORKSPACE", ""),
            ("BUILD.bazel", ""),
            ("b/b.src", ""),
            ("conf/flag.txt", ""),
        ],
        index_all,
    );
    s.cycle("the first cycle", &[]);
    let rename = |s: &Session, from: &str, to: &str| {
        std::fs::rename(s.root.join(from), s.root.join(to)).unwrap();
    };
    for (path, renamed) in [("conf", "conf2"), ("b/b.src", "b/c.src")] {
        rename(&s, path, renamed);
        s.cycle(&format!("{path} renamed"), &[path, renamed]);
        rename(&s, renamed, path);
        let c = s.watch.cycle(&[PathBuf::from(path)], false);
        assert!(c.ran && !c.own, "{path} renamed back: {c:?}");
        s.cycle(&format!("{path} renamed back"), &[renamed]);
    }
    assert!(s.read("BUILD.bazel").contains("flag = True"));
    assert!(s.read("b/BUILD.bazel").contains("b.src"));
}

/// Lists `sub` with `ctx.list_dir`, then waits for `sub/go.txt` to appear
/// before `ctx.has_file` lists `sub` for the walk: the names that first
/// listing read, with `seen` when `go.txt` appeared.
const LIST_THEN_LOOKUP: &str = r#"load("@aspect//generate/api.axl", "generate")

def _generate_rules(ctx):
    if ctx.rel != "":
        return
    first = ctx.list_dir("sub")
    names = sorted(first.files) if first else []
    for _ in range(100000):
        l = ctx.list_dir("sub")
        if l and "go.txt" in l.files:
            names.append("seen")
            break
    ctx.has_file("sub/zzz")
    ctx.targets.add("index", "all", attrs = {"names": names})

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "index", mergeable = ["names"])],
    generate_rules = _generate_rules,
)
"#;

fn root_only(root: &Path) -> Options {
    Options {
        index: Index::None,
        recursive: orion_core::config::Recursive::False,
        dirs: vec![root.to_string_lossy().into_owned()],
        ..go_options(root)
    }
}

/// A file made in the first cycle, after a callback listed its directory
/// and before the walk listed it, is one the callback did not see: a report
/// of it runs, with FSEvents too. The files are written from another
/// thread while the callback waits; an attempt in which they landed before
/// its first listing, or not before the walk's, writes the BUILD file
/// (which a later report of it would run for) and is tried again.
#[test]
fn a_file_made_after_a_callback_listed_its_directory_runs() {
    let build = "index(\n    name = \"all\",\n    names = [\n        \"a.txt\",\n        \"seen\",\n    ],\n)\n";
    for attempt in 0..5 {
        let (_dir, specs) = inline_language(LIST_THEN_LOOKUP);
        let mut s = Session::new(
            specs,
            &[("WORKSPACE", ""), ("BUILD.bazel", build), ("sub/a.txt", "")],
            root_only,
        );
        let root = s.root.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            std::fs::write(root.join("sub/new.txt"), "x").unwrap();
            std::fs::write(root.join("sub/go.txt"), "").unwrap();
        });
        let first = s.watch.cycle(&[], false);
        writer.join().unwrap();
        assert!(first.ran, "{first:?}");
        if !first.written.is_empty() {
            eprintln!("attempt {attempt}: the writes missed the window");
            continue;
        }
        s.cycle(
            "files made while the callback waited",
            &["sub/new.txt", "sub/go.txt"],
        );
        assert!(s.read("BUILD.bazel").contains("new.txt"));
        return;
    }
    panic!("no attempt wrote the files between the two listings");
}

/// A 16 MB HFS+ disk image, whose times are in whole seconds, mounted until
/// dropped.
#[cfg(target_os = "macos")]
struct CoarseVolume {
    _dir: tempfile::TempDir,
    mount: PathBuf,
}

#[cfg(target_os = "macos")]
impl CoarseVolume {
    /// The volume, or None when `hdiutil` cannot make or mount it.
    fn mount() -> Option<CoarseVolume> {
        let dir = tempfile::tempdir().ok()?;
        let base = dir.path().canonicalize().ok()?;
        let image = base.join("coarse.dmg");
        let mount = base.join("mnt");
        let hdiutil = |args: &[&std::ffi::OsStr]| {
            std::process::Command::new("hdiutil")
                .args(args)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        };
        let made = hdiutil(&[
            "create".as_ref(),
            "-size".as_ref(),
            "16m".as_ref(),
            "-fs".as_ref(),
            "HFS+".as_ref(),
            "-volname".as_ref(),
            "orion-watch".as_ref(),
            "-layout".as_ref(),
            "NONE".as_ref(),
            image.as_os_str(),
        ]);
        let mounted = made
            && hdiutil(&[
                "attach".as_ref(),
                "-nobrowse".as_ref(),
                "-noverify".as_ref(),
                "-noautoopen".as_ref(),
                "-mountpoint".as_ref(),
                mount.as_os_str(),
                image.as_os_str(),
            ]);
        mounted.then_some(CoarseVolume { _dir: dir, mount })
    }
}

#[cfg(target_os = "macos")]
impl Drop for CoarseVolume {
    fn drop(&mut self) {
        for force in [false, true] {
            let mut detach = std::process::Command::new("hdiutil");
            detach.arg("detach").arg(&self.mount);
            if force {
                detach.arg("-force");
            }
            if detach
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
            {
                return;
            }
        }
    }
}

/// A session on the volume of a repository with a `.src` file `a/a.src`
/// written at least 300 ms into a second, and its first cycle run in the
/// same second; None when the cycle ended in the next.
#[cfg(target_os = "macos")]
fn first_cycle_on_coarse_volume(volume: &Path, attempt: usize) -> Option<Session> {
    use std::time::{SystemTime, UNIX_EPOCH};
    let (dir, specs) = inline_language(CONTRIBUTING);
    let root = volume.join(format!("attempt{attempt}")).join("repo");
    let mut s = Session::at(
        dir,
        root,
        specs,
        &[("WORKSPACE", ""), ("BUILD.bazel", ""), ("a/a.src", "one")],
        index_all,
    );
    let now = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    while !(300..400).contains(&now().subsec_millis()) {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    let second = now().as_secs();
    s.write("a/a.src", "one");
    s.cycle("the first cycle", &[]);
    (now().as_secs() == second).then_some(s)
}

/// On a file system with whole-second times, a write made after the first
/// cycle read the tree, in the same second as the write before it, keeps a
/// file's status: a report of it still runs, as does one of a file made
/// then, and a rescan finds a file made then that no event reported.
#[cfg(target_os = "macos")]
#[test]
fn a_write_in_the_first_cycles_second_runs_on_a_coarse_file_system() {
    use std::os::unix::fs::MetadataExt;
    let Some(volume) = CoarseVolume::mount() else {
        eprintln!("skipped: hdiutil cannot mount an HFS+ image here");
        return;
    };
    let ctime = |s: &Session, p: &str| std::fs::metadata(s.root.join(p)).unwrap().ctime();
    let mut checked = [false, false];
    for attempt in 0..10 {
        let Some(mut s) = first_cycle_on_coarse_volume(&volume.mount, attempt) else {
            continue;
        };
        let before = ctime(&s, "a/a.src");
        if attempt % 2 == 0 {
            s.write("a/a.src", "two");
            if ctime(&s, "a/a.src") != before {
                continue;
            }
            s.cycle("a same-size write in the same second", &["a/a.src"]);
            s.write("a/b.src", "");
            s.cycle("a file made in the same second", &["a/b.src"]);
            assert!(s.read("a/BUILD.bazel").contains("b.src"));
            checked[0] = true;
        } else {
            s.write("a/c.src", "");
            if ctime(&s, "a") != before {
                continue;
            }
            let c = s.watch.rescan().expect("the rescan finds a/c.src");
            assert!(c.ran, "{c:?}");
            assert!(s.read("a/BUILD.bazel").contains("c.src"));
            checked[1] = true;
        }
        if checked == [true, true] {
            return;
        }
    }
    panic!("no attempt kept its writes in the first cycle's second: {checked:?}");
}

fn index_all_gitignore(root: &Path) -> Options {
    Options {
        gitignore: true,
        ..index_all(root)
    }
}

#[test]
fn a_rescan_reads_a_new_gitignore_file_a_gitignore_file_leaves_out() {
    let (_dir, specs) = inline_language(CONTRIBUTING);
    let mut s = Session::new(
        specs,
        &[
            ("WORKSPACE", ""),
            ("BUILD.bazel", ""),
            (".gitignore", ".*\n"),
            ("sub/a.src", ""),
            ("sub/gen/g.src", ""),
        ],
        index_all_gitignore,
    );
    s.cycle("the first cycle", &[]);
    assert!(s.read("BUILD.bazel").contains("\"gen\""));
    assert_eq!(rescan_until_quiet(&mut s), Vec::<String>::new());

    // `.*` leaves the new `sub/.gitignore` out of the listing, yet the walk
    // reads it, as aspect-gazelle reads every `.gitignore` it visits.
    s.write("sub/.gitignore", "gen/\n");
    let fresh = s
        .tmp
        .path()
        .canonicalize()
        .unwrap()
        .join("rescan")
        .join("repo");
    copy_tree(&s.root, &fresh);
    let c = s
        .watch
        .rescan()
        .expect("the rescan finds the new .gitignore");
    assert!(c.ran, "{c:?}");
    let want = run(&s.specs, &(s.options)(&fresh));
    assert_eq!(want.exit_code, 0, "{}", want.stderr);
    assert_eq!(
        read_tree(&s.root),
        read_tree(&fresh),
        "the rescan leaves what a fresh run does"
    );
    assert!(!s.read("BUILD.bazel").contains("\"gen\""));
}

#[test]
fn edits_of_gitignore_files_match_a_fresh_run() {
    let (_dir, specs) = inline_language(CONTRIBUTING);
    let mut s = Session::new(
        specs,
        &[
            ("WORKSPACE", ""),
            ("BUILD.bazel", ""),
            (".gitignore", "*.log\n"),
            ("a/a.src", ""),
            ("a/x.src", ""),
            ("b/b.src", ""),
        ],
        index_all_gitignore,
    );
    s.cycle("the first cycle", &[]);
    assert!(s.read("a/BUILD.bazel").contains("\"x.src\""));

    s.write(".gitignore", "*.log\nx.src\nb/\n");
    s.cycle(
        "a root .gitignore that leaves out a file and a directory",
        &[".gitignore"],
    );
    assert!(!s.read("a/BUILD.bazel").contains("\"x.src\""));
    assert!(!s.read("BUILD.bazel").contains("\"b\""));

    s.write("a/.gitignore", "a.src\n");
    s.cycle("a new .gitignore below", &["a/.gitignore"]);

    s.write(".gitignore", "*.log\n");
    s.cycle("the root .gitignore restored", &[".gitignore"]);
    assert!(s.read("a/BUILD.bazel").contains("\"x.src\""));
    assert!(s.read("BUILD.bazel").contains("\"b\""));

    s.remove("a/.gitignore");
    s.cycle("the .gitignore below removed", &["a/.gitignore"]);
    assert!(s.read("a/BUILD.bazel").contains("\"a.src\""));
}

/// Runs git in `dir` with no system or global configuration.
fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_WORK_TREE")
        .output()
        .expect("git runs");
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A session over a git repository whose `.gitignore` leaves out `gen/`,
/// git tracking all else, and the directory of its language.
fn tracked_session() -> (tempfile::TempDir, Session) {
    let (dir, specs) = inline_language(CONTRIBUTING);
    let s = Session::new(
        specs,
        &[
            ("WORKSPACE", ""),
            ("BUILD.bazel", ""),
            (".gitignore", "gen/\n"),
            ("a/a.src", ""),
            ("a/gen/g.src", ""),
        ],
        index_all_gitignore,
    );
    git(&s.root, &["init", "-q"]);
    git(&s.root, &["add", "."]);
    (dir, s)
}

#[test]
fn a_cycle_lists_what_git_add_and_git_rm_cached_change_in_the_index() {
    let (_dir, mut s) = tracked_session();
    s.cycle("the first cycle", &[]);
    assert!(!s.read("BUILD.bazel").contains("\"gen\""));

    git(&s.root, &["add", "-f", "a/gen/g.src"]);
    s.cycle("an ignored file added to the index, no path reported", &[]);
    assert!(s.read("BUILD.bazel").contains("\"gen\""));
    assert!(s.read("a/gen/BUILD.bazel").contains("\"g.src\""));

    git(&s.root, &["rm", "-q", "--cached", "a/gen/g.src"]);
    s.cycle("the file dropped from the index", &[]);
    assert!(!s.read("BUILD.bazel").contains("\"gen\""));
}

#[test]
fn a_rescan_catches_up_with_a_change_of_the_index_alone() {
    let (_dir, mut s) = tracked_session();
    s.cycle("the first cycle", &[]);
    assert_eq!(rescan_until_quiet(&mut s), Vec::<String>::new());
    git(&s.root, &["add", "-f", "a/gen/g.src"]);
    let fresh = s
        .tmp
        .path()
        .canonicalize()
        .unwrap()
        .join("rescan")
        .join("repo");
    copy_tree(&s.root, &fresh);
    let c = s
        .watch
        .rescan()
        .expect("the rescan finds the index changed");
    assert!(c.ran, "{c:?}");
    run(&s.specs, &(s.options)(&fresh));
    assert_eq!(read_tree(&s.root), read_tree(&fresh));
    assert!(s.read("BUILD.bazel").contains("\"gen\""));
}

#[test]
fn a_gitignore_edit_keeps_what_git_tracks_that_it_now_matches() {
    let (_dir, mut s) = tracked_session();
    s.write(".gitignore", "*.log\n");
    git(&s.root, &["add", "."]);
    s.cycle("the first cycle", &[]);
    assert!(s.read("BUILD.bazel").contains("\"gen\""));

    s.write(".gitignore", "gen/\nb/\n");
    s.write("b/b.src", "");
    s.cycle(
        "a .gitignore that matches a tracked and an untracked directory",
        &[".gitignore", "b/b.src"],
    );
    assert!(s.read("BUILD.bazel").contains("\"gen\""));
    assert!(!s.read("BUILD.bazel").contains("\"b\""));
}

/// A language where `<name>.lib` is a `lib` providing `x:<name>`,
/// `<sym>--<lang>--<imp>.reexport` a deferred provider of `y:<sym>`, whatever
/// `<lang>:<imp>` resolves to in its directory, and `<sym>.use` a `use`
/// importing `y:<sym>` once and as an import of several.
const DEFERRED: &str = r#"load("@aspect//generate/api.axl", "generate")
load("@aspect//generate/resolve.axl", "resolution")

def _generate_rules(ctx):
    for f in ctx.sources.src:
        name, ext = f.path.rsplit(".", 1)
        if ext == "lib":
            ctx.targets.add("lib", name, provides = [generate.Symbol("x", name)])
        elif ext == "reexport":
            sym, lang, imp = name.split("--")
            ctx.targets.provide(generate.Import(lang, imp), [generate.Symbol("y", sym)])
        else:
            ctx.targets.add("use", "use_" + name, attrs = {
                "dep": generate.Import("y", name),
                "deps": [generate.Import("y", name, multiple = True)],
            })

def _resolve(ctx, rule):
    resolution.resolve_rule(ctx, rule, unresolved = "error")

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [generate.kind(name = "lib"), generate.kind(name = "use", resolve = ["dep", "deps"])],
    sources = {"src": generate.match.extensions(".lib", ".reexport", ".use")},
    generate_rules = _generate_rules,
    resolve = _resolve,
)
"#;

#[test]
fn what_a_deferred_provider_resolves_through_resolves_its_importers_again() {
    let (_dir, specs) = inline_language(DEFERRED);
    let mut s = Session::new(
        specs,
        &[
            ("WORKSPACE", ""),
            ("a/liba.lib", ""),
            ("r/s--x--liba.reexport", ""),
            ("c/s.use", ""),
        ],
        index_all,
    );
    s.cycle("the first cycle", &[]);
    assert!(s.read("c/BUILD.bazel").contains("dep = \"//a:liba\""));

    s.write("b/libb.lib", "");
    std::fs::rename(
        s.root.join("r/s--x--liba.reexport"),
        s.root.join("r/s--x--libb.reexport"),
    )
    .unwrap();
    let c = s.cycle(
        "the deferred provider's import changes",
        &[
            "b",
            "b/libb.lib",
            "r/s--x--liba.reexport",
            "r/s--x--libb.reexport",
        ],
    );
    assert!(!c.regenerated.contains(&"c".to_owned()), "{c:?}");
    assert!(s.read("c/BUILD.bazel").contains("dep = \"//b:libb\""));

    s.remove("b");
    s.write("a/libb.lib", "");
    let c = s.cycle(
        "the rule it resolved to moves",
        &["b", "b/libb.lib", "a/libb.lib"],
    );
    assert!(!c.regenerated.contains(&"c".to_owned()), "{c:?}");
    assert!(s.read("c/BUILD.bazel").contains("dep = \"//a:libb\""));

    s.write(
        "r/BUILD.bazel",
        "# gazelle:resolve x lang libb //over:ride\n",
    );
    s.cycle("a resolve directive in its directory", &["r/BUILD.bazel"]);
    assert!(s.read("c/BUILD.bazel").contains("dep = \"//over:ride\""));

    s.write("r/ping--y--pong.reexport", "");
    s.write("r/pong--y--ping.reexport", "");
    s.write("c/ping.use", "");
    let c = s.cycle(
        "an import cycle",
        &[
            "r/ping--y--pong.reexport",
            "r/pong--y--ping.reexport",
            "c/ping.use",
        ],
    );
    assert_ne!(c.output.exit_code, 0);
    assert!(
        c.output.stderr.contains("import cycle"),
        "{}",
        c.output.stderr
    );
    assert!(
        c.output.failure_codes.contains("lang/import-cycle"),
        "{:?}",
        c.output.failure_codes
    );

    s.remove("r/pong--y--ping.reexport");
    let c = s.cycle("the cycle is broken", &["r/pong--y--ping.reexport"]);
    assert_eq!(c.output.exit_code, 0);
    assert!(
        c.output.stderr.contains("which nothing provides"),
        "{}",
        c.output.stderr
    );
}

/// A language where the `<name>.x` files of a directory are the `srcs` of
/// its `lib`, which provides `x:<dir>/<name>` for each, naming the file, and
/// `<dir>--<name>.use` is a `use` importing `x:<dir>/<name>`.
const FILES: &str = r#"load("@aspect//generate/api.axl", "generate")
load("@aspect//generate/resolve.axl", "resolution")

def _generate_rules(ctx):
    libs = []
    for f in ctx.sources.src:
        name, ext = f.path.rsplit(".", 1)
        if ext == "x":
            libs.append(f.path)
        else:
            d, imp = name.split("--")
            ctx.targets.add("use", "use_" + name, attrs = {"dep": generate.Import("x", d + "/" + imp)})
    if libs:
        provides = [generate.Symbol("x", ctx.rel + "/" + f.removesuffix(".x"), file = f) for f in libs]
        ctx.targets.add("lib", "lib", attrs = {"srcs": sorted(libs)}, provides = provides)

def _resolve(ctx, rule):
    resolution.resolve_rule(ctx, rule)

lang = generate.language(
    name = "lang",
    api = 0,
    kinds = [
        generate.kind(name = "lib", non_empty = ["srcs"], mergeable = ["srcs"]),
        generate.kind(name = "use", resolve = ["dep"]),
    ],
    sources = {"src": generate.match.extensions(".x", ".use")},
    generate_rules = _generate_rules,
    resolve = _resolve,
)
"#;

#[test]
fn an_edit_of_kept_srcs_indexes_the_rule_again() {
    let (_dir, specs) = inline_language(FILES);
    let mut s = Session::new(
        specs,
        &[
            ("WORKSPACE", ""),
            ("a/one.x", ""),
            ("a/two.x", ""),
            ("c/a--two.use", ""),
        ],
        index_all,
    );
    s.cycle("the first cycle", &[]);
    assert!(s.read("c/BUILD.bazel").contains("dep = \"//a:lib\""));

    let kept =
        |srcs: &str| format!("lib(\n    name = \"lib\",\n    # keep\n    srcs = [{srcs}],\n)\n");
    s.write("a/BUILD.bazel", &kept("\"one.x\""));
    s.cycle("srcs kept without two.x", &["a/BUILD.bazel"]);
    assert!(!s.read("c/BUILD.bazel").contains("dep ="));

    s.write("a/BUILD.bazel", &kept("\"one.x\", \"two.x\""));
    s.cycle("two.x added to the kept srcs", &["a/BUILD.bazel"]);
    assert!(s.read("c/BUILD.bazel").contains("dep = \"//a:lib\""));

    s.write("a/BUILD.bazel", &kept("\"one.x\""));
    s.cycle("two.x removed again", &["a/BUILD.bazel"]);
    assert!(!s.read("c/BUILD.bazel").contains("dep ="));

    s.write(
        "a/BUILD.bazel",
        "lib(\n    name = \"lib\",\n    srcs = [\"one.x\"],\n)\n",
    );
    s.cycle("the keep removed", &["a/BUILD.bazel"]);
    assert!(s.read("c/BUILD.bazel").contains("dep = \"//a:lib\""));
}
