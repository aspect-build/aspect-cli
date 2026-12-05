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
//! writes made before the first cycle, a
//! rescan (one finding a new `.gitignore` that a `.gitignore` above leaves
//! out), a driver of the repository's own that skips resolution, and an
//! extension's data file (`orion.data_file`) changing. Some
//! steps also pin which directories were generated again, so the cycles stay
//! incremental.
//!
//! Nothing races a clock: cycles are driven directly, without a watcher.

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

fn copy_tree(from: &Path, to: &Path) {
    for (rel, content) in read_tree(from) {
        let p = to.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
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
const CONTRIBUTING: &str = r#"load("@orion//orion.axl", "orion")

def _generate(ctx):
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

lang = orion.language(
    name = "lang",
    api = 0,
    kinds = [
        orion.kind(name = "lib", non_empty = ["srcs"], mergeable = ["srcs"]),
        orion.kind(name = "index", mergeable = ["names", "flag", "globbed"]),
    ],
    sources = {"src": orion.match.extensions(".src")},
    generate = _generate,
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
const CREATING: &str = r#"load("@orion//orion.axl", "orion")

def _generate(ctx):
    if ctx.rel == "":
        ctx.targets.add("index", "all", attrs = {
            "generated": [d for d in ["a", "a/b", "c"] if ctx.generates_rules(d)],
        })
        return
    srcs = [s.path for s in ctx.sources.src]
    if srcs:
        ctx.targets.add("lib", ctx.rel.split("/")[-1], attrs = {"srcs": srcs})

lang = orion.language(
    name = "lang",
    api = 0,
    kinds = [
        orion.kind(name = "lib", non_empty = ["srcs"], mergeable = ["srcs"]),
        orion.kind(name = "index", mergeable = ["generated"]),
    ],
    sources = {"src": orion.match.extensions(".src")},
    generate = _generate,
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
const FAILING: &str = r#"load("@orion//orion.axl", "orion")

def _generate(ctx):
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

lang = orion.language(
    name = "lang",
    api = 0,
    kinds = [orion.kind(name = "lib", mergeable = ["srcs"], resolve = ["deps"])],
    sources = {"src": orion.match.extensions(".src", ".bad")},
    generate = _generate,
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
const TABLE: &str = r#"load("@orion//orion.axl", "orion")

_TABLE = orion.data_file("./names.json")

def _generate(ctx):
    names = _TABLE.json().get(ctx.rel)
    if names:
        ctx.targets.add("index", "names", attrs = {"names": names})

lang = orion.language(
    name = "lang",
    api = 0,
    kinds = [orion.kind(name = "index", mergeable = ["names"])],
    generate = _generate,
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

/// A watcher can report a write made before it started watching, which the
/// first cycle read: a batch of only such paths, a removal included, runs
/// nothing, while a write made after the first cycle runs.
#[test]
fn a_change_made_before_the_first_cycle_runs_nothing() {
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
    past_rescan_margin();
    s.cycle("the first cycle", &[]);
    let late: Vec<PathBuf> = ["WORKSPACE", "a/a.src", "b", "b/b.src"]
        .into_iter()
        .map(PathBuf::from)
        .collect();
    let c = s.watch.cycle(&late, false);
    assert!(!c.ran && c.own, "{c:?}");
    s.write("a/a.src", "");
    s.cycle("a write after the first cycle", &["a/a.src"]);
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

/// A language where `<name>.lib` is a `lib` providing `x:<name>`,
/// `<sym>--<lang>--<imp>.reexport` a deferred provider of `y:<sym>`, whatever
/// `<lang>:<imp>` resolves to in its directory, and `<sym>.use` a `use`
/// importing `y:<sym>` once and as an import of several.
const DEFERRED: &str = r#"load("@orion//orion.axl", "orion")
load("@orion//resolve.axl", "resolution")

def _generate(ctx):
    for f in ctx.sources.src:
        name, ext = f.path.rsplit(".", 1)
        if ext == "lib":
            ctx.targets.add("lib", name, provides = [orion.Symbol("x", name)])
        elif ext == "reexport":
            sym, lang, imp = name.split("--")
            ctx.targets.provide(orion.Import(lang, imp), [orion.Symbol("y", sym)])
        else:
            ctx.targets.add("use", "use_" + name, attrs = {
                "dep": orion.Import("y", name),
                "deps": [orion.Import("y", name, multiple = True)],
            })

def _resolve(ctx, rule):
    resolution.resolve_rule(ctx, rule, unresolved = "error")

lang = orion.language(
    name = "lang",
    api = 0,
    kinds = [orion.kind(name = "lib"), orion.kind(name = "use", resolve = ["dep", "deps"])],
    sources = {"src": orion.match.extensions(".lib", ".reexport", ".use")},
    generate = _generate,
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
const FILES: &str = r#"load("@orion//orion.axl", "orion")
load("@orion//resolve.axl", "resolution")

def _generate(ctx):
    libs = []
    for f in ctx.sources.src:
        name, ext = f.path.rsplit(".", 1)
        if ext == "x":
            libs.append(f.path)
        else:
            d, imp = name.split("--")
            ctx.targets.add("use", "use_" + name, attrs = {"dep": orion.Import("x", d + "/" + imp)})
    if libs:
        provides = [orion.Symbol("x", ctx.rel + "/" + f.removesuffix(".x"), file = f) for f in libs]
        ctx.targets.add("lib", "lib", attrs = {"srcs": sorted(libs)}, provides = provides)

def _resolve(ctx, rule):
    resolution.resolve_rule(ctx, rule)

lang = orion.language(
    name = "lang",
    api = 0,
    kinds = [
        orion.kind(name = "lib", non_empty = ["srcs"], mergeable = ["srcs"]),
        orion.kind(name = "use", resolve = ["dep"]),
    ],
    sources = {"src": orion.match.extensions(".x", ".use")},
    generate = _generate,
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
