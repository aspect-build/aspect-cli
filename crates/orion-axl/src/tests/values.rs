//! The expression values (`generate.Select`, `generate.Glob`), generic kinds,
//! contributions between directories, the directories below in which a
//! language generated a rule, the repository rules `configure` sees, and the
//! file system reads of `configure` and `generate_rules`.

use std::sync::Arc;

use super::{Fixture, language_file};
use crate::generate::{
    AttrValue, Contribution, GenerateRequest, GeneratedDirs, GlobAttr, generate, with_worker,
};
use crate::hooks::ConfigureRequest;
use crate::host::{DirListing, Host, HostRef};
use crate::view::{BuildFileView, RuleView};

fn s(v: &str) -> AttrValue {
    AttrValue::String(v.into())
}

fn strs(v: &[&str]) -> AttrValue {
    AttrValue::List(v.iter().map(|x| s(x)).collect())
}

struct FsHost;

impl Host for FsHost {
    fn list_dir(&self, rel: &str) -> Result<Option<DirListing>, String> {
        Ok((rel == "d").then(|| DirListing {
            files: vec!["a".into()],
            dirs: vec!["sub".into()],
        }))
    }

    fn read_build_file(&self, path: &str) -> Result<Option<Arc<BuildFileView>>, String> {
        Ok((path == "d/BUILD").then(|| {
            Arc::new(BuildFileView {
                path: path.into(),
                ..Default::default()
            })
        }))
    }
}

fn load(kwargs: &str, preamble: &str) -> crate::LanguageSpec {
    let fx = Fixture::new(&[("lang.axl", &language_file(preamble, kwargs))]);
    fx.load("lang.axl", &["lang"])
        .unwrap()
        .languages
        .remove(0)
        .spec
}

#[test]
fn selects_concatenate_and_globs_build() {
    let spec = load(
        r#"api = 0, kinds = [generate.kind(name = "lib")], generate_rules = _generate_rules"#,
        r#"
def _generate_rules(ctx):
    sel = generate.Select({"//c:a": ["x"], "//conditions:default": []})
    ctx.targets.add("lib", "n", attrs = {
        "one": sel,
        "both": ["g"] + sel + sel,
        "data": generate.Glob(["t/**"], exclude = ["t/x"]),
    }, private = {"sel": sel})
    ctx.targets.add("alias", "a", attrs = {"actual": ":n"})
    ctx.targets.add("filegroup", "f", attrs = {"srcs": ["x"]})
"#,
    );
    let out = generate(&spec, &GenerateRequest::default()).unwrap();
    let select = AttrValue::Select(vec![
        ("//c:a".into(), strs(&["x"])),
        ("//conditions:default".into(), strs(&[])),
    ]);
    let t = &out.targets[0];
    assert_eq!(t.attrs[0], ("one".into(), select.clone()));
    assert_eq!(
        t.attrs[1],
        (
            "both".into(),
            AttrValue::Concat(vec![strs(&["g"]), select.clone(), select.clone()])
        )
    );
    assert_eq!(
        t.attrs[2],
        (
            "data".into(),
            AttrValue::Glob(Box::new(GlobAttr {
                patterns: vec!["t/**".into()],
                exclude: vec!["t/x".into()],
                allow_empty: false,
            }))
        )
    );
    assert_eq!(t.private, vec![("sel".into(), select)]);
    assert_eq!(
        (out.targets[1].kind.as_str(), out.targets[2].kind.as_str()),
        ("alias", "filegroup")
    );
}

#[test]
fn globs_are_whole_values_of_bazel_patterns() {
    let spec = load(
        r#"api = 0, kinds = [generate.kind(name = "lib")], generate_rules = _generate_rules, generates_globs = True"#,
        r#"
def _generate_rules(ctx):
    case = ctx.rel
    if case == "ok":
        ctx.targets.add("lib", "n", attrs = {"srcs": generate.Glob(["b", "a"], allow_empty = True)})
    elif case == "no_include":
        generate.Glob([])
    elif case == "bad_pattern":
        generate.Glob(["a/**b"])
    elif case == "bad_exclude":
        generate.Glob(["*"], exclude = ["/abs*"])
    elif case == "question_mark":
        generate.Glob(["?.txt"])
    elif case == "exclude_question_mark":
        ctx.targets.add("lib", "n", attrs = {"srcs": generate.Glob(["*"], exclude = ["?.txt", "/abs"])})
    elif case == "in_list":
        ctx.targets.add("lib", "n", attrs = {"srcs": [generate.Glob(["*"])]})
    elif case == "in_select":
        ctx.targets.add("lib", "n", attrs = {"srcs": generate.Select({"//c": generate.Glob(["*"])})})
"#,
    );
    assert!(spec.generates_globs);
    let run = |rel: &str| {
        generate(
            &spec,
            &GenerateRequest {
                rel: rel.into(),
                ..Default::default()
            },
        )
    };
    assert_eq!(
        run("ok").unwrap().targets[0].attrs[0],
        (
            "srcs".into(),
            AttrValue::Glob(Box::new(GlobAttr {
                patterns: vec!["b".into(), "a".into()],
                exclude: Vec::new(),
                allow_empty: true,
            }))
        )
    );
    assert_eq!(
        run("exclude_question_mark").unwrap().targets[0].attrs[0].1,
        AttrValue::Glob(Box::new(GlobAttr {
            patterns: vec!["*".into()],
            exclude: vec!["?.txt".into(), "/abs".into()],
            allow_empty: false,
        })),
        "Bazel checks no exclude pattern without a wildcard and lets ? match one byte"
    );
    for (rel, want) in [
        ("no_include", "generate.Glob: include has no pattern"),
        (
            "bad_pattern",
            "generate.Glob: pattern \"a/**b\": recursive wildcard must be its own segment",
        ),
        (
            "bad_exclude",
            "generate.Glob: pattern \"/abs*\": pattern cannot be absolute",
        ),
        (
            "question_mark",
            "generate.Glob: pattern \"?.txt\": wildcard ? forbidden",
        ),
        (
            "in_list",
            "rule `n`, attribute `srcs`: a generate.Glob must be the whole value",
        ),
        (
            "in_select",
            "rule `n`, attribute `srcs`: a generate.Glob must be the whole value",
        ),
    ] {
        let err = run(rel).unwrap_err();
        assert!(err.message.contains(want), "{rel}: {}", err.message);
    }
}

#[test]
fn contributions_reach_the_directories_above() {
    let spec = load(
        r#"api = 0, kinds = [generate.kind(name = "lib")], generate_rules = _generate_rules"#,
        r#"
def _generate_rules(ctx):
    ctx.contribute("", "pkg", ctx.rel)
    ctx.contribute("a", "pkg", True)
    got = [c.rel + "=" + str(c.value) for c in ctx.contributions("pkg")]
    ctx.targets.add("lib", "n", attrs = {"got": got})
"#,
    );
    let out = generate(
        &spec,
        &GenerateRequest {
            rel: "a/b".into(),
            contributions: Arc::new(vec![Contribution {
                rel: "a/b/c".into(),
                key: "pkg".into(),
                value: AttrValue::Bool(false),
            }]),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        out.targets[0].attrs[0],
        ("got".into(), strs(&["a/b/c=False"]))
    );
    assert_eq!(
        out.contributed,
        vec![
            ("".into(), "pkg".into(), s("a/b")),
            ("a".into(), "pkg".into(), AttrValue::Bool(true)),
        ]
    );
    let err = generate(
        &spec,
        &GenerateRequest {
            rel: "".into(),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        err.message.contains("is not a directory above"),
        "{}",
        err.message
    );
}

#[test]
fn generates_rules_answers_for_the_directories_below() {
    let spec = load(
        r#"api = 0, kinds = [generate.kind(name = "lib")], generate_rules = _generate_rules"#,
        r#"
def _generate_rules(ctx):
    if ctx.rel != "a":
        ctx.generates_rules("a/b")
    got = [d for d in ["a/b", "a/b/c", "a/bc", "a/d"] if ctx.generates_rules(d)]
    ctx.targets.add("lib", "n", attrs = {"got": got})
"#,
    );
    let dir = |rel: &str| GeneratedDirs::below(rel, []).with_own(true);
    let children = [dir("a/bc"), dir("a/b/c")];
    let request = |rel: &str| GenerateRequest {
        rel: rel.into(),
        generated_dirs: GeneratedDirs::below(rel, &children),
        ..Default::default()
    };
    for rel in ["a", ""] {
        let out = generate(&spec, &request(rel)).unwrap();
        assert_eq!(
            out.targets[0].attrs[0],
            ("got".into(), strs(&["a/b/c", "a/bc"])),
            "{rel}"
        );
    }
    for rel in ["a/b", "a/b/c", "a/bc", "b"] {
        let err = generate(&spec, &request(rel)).unwrap_err();
        assert!(
            err.message.contains("is not a directory below"),
            "{rel}: {}",
            err.message
        );
    }
}

/// A directory is found through the nodes of the generated directories above
/// it, whatever their depth, and only a directory with a rule counts: `a/b`,
/// between `a` and `a/b/c`, has none, and `a-b` sorts between `a` and `a/c`
/// without hiding `a`'s subtree.
#[test]
fn generated_dirs_answer_through_the_nearest_generated_directories() {
    let dir = |rel: &str, children: &[Arc<GeneratedDirs>], generated: bool| {
        GeneratedDirs::below(rel, children).with_own(generated)
    };
    let c = dir("a/b/c", &[dir("a/b/c/d/e", &[], true)], true);
    let a = dir("a", &[c, dir("a/x", &[], false)], true);
    let root = dir("", &[dir("a-b", &[], true), a], false);
    let found: Vec<_> = [
        "a",
        "a-b",
        "a/b",
        "a/b/c",
        "a/b/c/d",
        "a/b/c/d/e",
        "a/x",
        "a/c",
        "b",
    ]
    .into_iter()
    .filter(|d| root.contains(d))
    .collect();
    assert_eq!(found, ["a", "a-b", "a/b/c", "a/b/c/d/e"]);
}

#[test]
fn configure_sees_repositories_and_reads_the_file_system() {
    let spec = load(
        r#"api = 0, configure = _configure"#,
        r#"
def _configure(ctx):
    ctx.data["repos"] = [r.kind + ":" + r.name + ":" + r.attr("importpath", "") for r in ctx.repos]
    ctx.data["names"] = ctx.build_file_names
    ctx.data["index"] = ctx.index
    ctx.data["root"] = ctx.repo_root
    ctx.data["dirs"] = ctx.list_dir("d").dirs
    ctx.data["none"] = ctx.list_dir("e")
    ctx.data["build"] = ctx.read_build_file("d/BUILD").path
"#,
    );
    let out = with_worker(|w| {
        w.configure(
            &spec,
            &ConfigureRequest {
                repos: Arc::new(vec![Arc::new(RuleView {
                    kind: "go_repository".into(),
                    name: "r".into(),
                    attrs: vec![("importpath".into(), s("example.com/r"))],
                    ..Default::default()
                })]),
                build_file_names: vec!["BUILD".into()],
                index: "lazy".into(),
                repo_root: "/ws".into(),
                host: HostRef::new(FsHost),
                ..Default::default()
            },
        )
    })
    .unwrap();
    let entries = out.data.entries().unwrap();
    let get = |k: &str| entries.iter().find(|(key, _)| key == k).unwrap().1.clone();
    assert_eq!(get("repos"), strs(&["go_repository:r:example.com/r"]));
    assert_eq!(get("names"), strs(&["BUILD"]));
    assert_eq!(get("index"), s("lazy"));
    assert_eq!(get("root"), s("/ws"));
    assert_eq!(get("dirs"), strs(&["sub"]));
    assert_eq!(get("none"), AttrValue::None);
    assert_eq!(get("build"), s("d/BUILD"));
}

/// A float attribute value is a literal written as Gazelle writes a float; an
/// infinite one has no literal and is refused.
#[test]
fn floats_are_literals_as_gazelle_writes_them() {
    starlark::environment::Module::with_temp_heap(|module| {
        let heap = module.heap();
        let source = |f: f64| match crate::generate::attr_value(heap.alloc(f)).unwrap() {
            AttrValue::Expr(e) => e.source(),
            other => panic!("{other:?}"),
        };
        assert_eq!(source(1.5), "1.5");
        assert_eq!(source(1e6), "1e+06");
        assert_eq!(source(2.0), "2");
        let err = crate::generate::attr_value(heap.alloc(f64::INFINITY)).unwrap_err();
        assert!(
            err.to_string().contains("cannot be an attribute value"),
            "{err}"
        );
        Ok::<_, anyhow::Error>(())
    })
    .unwrap();
}

#[test]
fn a_language_declares_how_it_resolves_and_indexes() {
    let plain = load(
        r#"api = 0, generate_rules = _generate_rules"#,
        "def _generate_rules(ctx):\n    pass\n",
    );
    assert!(!plain.gazelle_resolution && !plain.index_with_generate_rules);
    let declared = load(
        r#"api = 0, generate_rules = _generate_rules, gazelle_resolution = True, index_with_generate_rules = True"#,
        "def _generate_rules(ctx):\n    pass\n",
    );
    assert!(declared.gazelle_resolution && declared.index_with_generate_rules);
    let fx = Fixture::new(&[(
        "lang.axl",
        &language_file("", "api = 0, index_with_generate_rules = True"),
    )]);
    let err = fx.load_err("lang.axl", &["lang"]);
    assert!(
        err.contains(
            "language \"lang\": index_with_generate_rules = True needs a generate_rules callback"
        ),
        "{err}"
    );
}

/// Two declarations of a kind combine with the load of the later one that
/// has a `loaded_from`, its `workspace_repo` with it: a `workspace_repo`
/// names the repository of its own declaration's file only.
#[test]
fn a_combined_kind_keeps_each_load_with_its_workspace_repo() {
    use crate::values::KindSpec;
    let kind = |loaded_from: Option<&str>, workspace_repo: Option<&str>| KindSpec {
        name: "k".into(),
        loaded_from: loaded_from.map(str::to_owned),
        workspace_repo: workspace_repo.map(str::to_owned),
        match_any: false,
        match_attrs: Vec::new(),
        non_empty: None,
        mergeable: Vec::new(),
        resolve: Vec::new(),
        substitute: Vec::new(),
        select_merge: Default::default(),
        qualified_map_kind: false,
    };
    let load = |k: KindSpec| (k.loaded_from, k.workspace_repo);
    let a = kind(Some("@mod_a//:a.bzl"), Some("repo_a"));
    let b = kind(Some("@mod_b//:b.bzl"), None);
    let none = kind(None, None);
    assert_eq!(
        load(a.combine(&b).unwrap()),
        (Some("@mod_b//:b.bzl".into()), None)
    );
    assert_eq!(
        load(b.combine(&a).unwrap()),
        (Some("@mod_a//:a.bzl".into()), Some("repo_a".into()))
    );
    assert_eq!(
        load(a.combine(&none).unwrap()),
        (Some("@mod_a//:a.bzl".into()), Some("repo_a".into()))
    );
}
