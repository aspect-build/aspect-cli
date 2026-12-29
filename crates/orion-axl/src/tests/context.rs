//! The ctx surfaces that come from the core: extraction results on sources,
//! private data and `ctx.other_gen`, BUILD file loads, rule `# keep` markers
//! and `generate.Expr` views, what `ctx.targets` collects besides rules, and the
//! host-backed methods (`ctx.apparent_name`, `ctx.match`, `ctx.map_kind`,
//! `ctx.override`, `ctx.find`, `ctx.relative`, `ctx.extract`,
//! `ctx.has_file`, `ctx.glob`), and other languages' configuration in `configure`
//! (`ctx.other_config`, `ctx.set_other_config`).

use std::sync::Arc;

use super::{Fixture, language_file};
use crate::generate::{AttrValue, Empty, GenerateRequest, Provider, generate, with_worker};
use crate::hooks::{ConfigWrite, ConfigureRequest, OtherConfigs, RuleRequest};
use crate::host::{FindAnswer, FindQuery, Found, Host, HostRef, LackingAttr};
use crate::ownership::{KeptBy, Ownership, State};
use crate::view::{BuildFileView, LoadView, RuleView};

fn s(v: &str) -> AttrValue {
    AttrValue::String(v.into())
}

/// The expression `src`, read as an attribute value.
fn expr(src: &str) -> crate::view::ExprValue {
    let file = starlark_cst::parse("BUILD", &format!("x = {src}\n")).unwrap();
    let starlark_cst::Expr::Assign(a) = &file.stmts[0] else {
        panic!("{src}")
    };
    crate::view::ExprValue::new(a.rhs.clone())
}

struct TestHost;

impl Host for TestHost {
    fn apparent_name(&self, module: &str) -> String {
        if module == "rules_go" {
            "io_bazel_rules_go".into()
        } else {
            String::new()
        }
    }

    fn match_rule(
        &self,
        kind: &str,
        name: &str,
        attrs: &[(String, AttrValue)],
    ) -> Result<Option<usize>, String> {
        let srcs = attrs
            .iter()
            .find(|(k, _)| k == "srcs")
            .map(|(_, v)| v.clone());
        Ok(
            (kind == "lib" && (name == "old" || srcs == Some(AttrValue::List(vec![s("a.x")]))))
                .then_some(0),
        )
    }

    fn override_label(&self, lang: &str, imp: &str, _: &str) -> Result<Option<String>, String> {
        Ok((lang == "x" && imp == "o").then(|| "//over:ride".to_owned()))
    }

    fn find(&self, q: &FindQuery<'_>) -> Result<FindAnswer, crate::report::CodedFailure> {
        let (lacks, lacks_in) = match q.lacking {
            true => (
                Some(format!("{}.json", q.imp)),
                vec![LackingAttr {
                    attr: "srcs".to_owned(),
                    kept_by: Some(KeptBy::Value),
                    value: expr(r#"glob(["*.x"])"#),
                }],
            ),
            false => (None, vec![]),
        };
        Ok(FindAnswer {
            found: vec![Found {
                label: format!("//found:{}", q.imp),
                embeds: vec![],
                self_import: q.imp == "me",
                lacks,
                lacks_in,
            }],
            unresolved: vec![],
        })
    }

    fn relative(&self, label: &str) -> Result<String, String> {
        Ok(label.replace("//found", ""))
    }

    fn extract_source(&self, path: &str) -> crate::generate::Extracted {
        if path == "a.x" {
            vec![("info".to_owned(), Some(info("p.q")))]
        } else {
            Vec::new()
        }
    }
}

const LANG: &str = r#"
def _configure(ctx):
    ctx.data["fix"] = ctx.should_fix
    ctx.data["go"] = ctx.apparent_name("rules_go")
    ctx.data["loads"] = [l.name + ":" + ",".join(l.symbols) for l in ctx.build_file.loads]

def _generate_rules(ctx):
    infos = [s.extracted.info for s in ctx.sources.x]
    matched = ctx.match("lib", "new", attrs = {"srcs": ["a.x"]})
    ctx.targets.add(
        "lib",
        "new",
        attrs = {
            "pkgs": [i.package if i else "-" for i in infos],
            "matched": matched.name if matched else "",
            "others": [r.kind + ":" + r.name + ":" + r.private("tag", "none") for r in ctx.other_gen],
        },
        private = {"tag": "mine", "nested": {"a": [1, True]}},
    )

def _resolve(ctx, rule):
    found = ctx.find("x", "dep")
    rule.set_attr("deps", [
        ctx.override("x", "o"),
        ctx.relative(found[0].label),
        str(ctx.find("x", "me")[0].self_import),
        str(found[0].lacks),
        " ".join([f.label + " " + f.lacks + " " + ",".join([a.attr + ":" + a.kept_by + ":" + a.value.source for a in f.lacks_in]) for f in ctx.find_lacking("x", "data")]),
        rule.private("tag"),
        ctx.label,
    ])
"#;

const KWARGS: &str = r#"api = 0,
    kinds = [generate.kind(name = "lib", resolve = ["deps"])],
    sources = {"x": generate.match.extensions(".x")},
    extract = {"info": generate.extract.proto_file()},
    configure = _configure, generate_rules = _generate_rules, resolve = _resolve"#;

fn spec() -> crate::LanguageSpec {
    let fx = Fixture::new(&[("lang.axl", &language_file(LANG, KWARGS))]);
    fx.load("lang.axl", &["lang"]).unwrap().languages[0]
        .spec
        .clone()
}

fn info(package: &str) -> Arc<orion_extract::Value> {
    Arc::new(orion_extract::Value::record([(
        "package",
        orion_extract::Value::String(package.into()),
    )]))
}

#[test]
fn generate_reads_extraction_other_rules_and_the_host() {
    let spec = spec();
    let other = Arc::new(RuleView {
        kind: "proto_library".into(),
        name: "p_proto".into(),
        private: vec![("tag".into(), s("theirs"))].into(),
        ..Default::default()
    });
    let old = Arc::new(RuleView {
        kind: "lib".into(),
        name: "old".into(),
        ..Default::default()
    });
    let out = generate(
        &spec,
        &GenerateRequest {
            sources: vec![("x".into(), vec!["a.x".into(), "b.x".into()])],
            other_gen: vec![other],
            build_file: Some(Arc::new(BuildFileView {
                rules: vec![old],
                ..Default::default()
            })),
            host: HostRef::new(TestHost),
            ..Default::default()
        },
    )
    .unwrap();
    let t = &out.targets[0];
    assert_eq!(
        t.attrs,
        vec![
            ("pkgs".into(), AttrValue::List(vec![s("p.q"), s("-")])),
            ("matched".into(), s("old")),
            (
                "others".into(),
                AttrValue::List(vec![s("proto_library:p_proto:theirs")])
            ),
        ]
    );
    assert_eq!(
        t.private,
        vec![
            ("tag".into(), s("mine")),
            (
                "nested".into(),
                AttrValue::Dict(vec![(
                    "a".into(),
                    AttrValue::List(vec![AttrValue::Int(1), AttrValue::Bool(true)])
                )])
            ),
        ]
    );
}

#[test]
fn configure_and_resolve_read_the_host() {
    let spec = spec();
    with_worker(|w| {
        let out = w
            .configure(
                &spec,
                &ConfigureRequest {
                    should_fix: true,
                    build_file: Some(Arc::new(BuildFileView {
                        loads: vec![LoadView {
                            name: "@x//:a.bzl".into(),
                            symbols: vec!["a".into(), "b".into()],
                            index: 0,
                        }],
                        ..Default::default()
                    })),
                    host: HostRef::new(TestHost),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            out.data.entries().unwrap(),
            vec![
                ("fix".into(), AttrValue::Bool(true)),
                ("go".into(), s("io_bazel_rules_go")),
                ("loads".into(), AttrValue::List(vec![s("@x//:a.bzl:a,b")])),
            ]
        );
        let out = w
            .resolve(
                &spec,
                &RuleRequest {
                    rule: Arc::new(RuleView {
                        kind: "lib".into(),
                        name: "new".into(),
                        private: vec![("tag".into(), s("mine"))].into(),
                        ..Default::default()
                    }),
                    label: "//pkg:new".into(),
                    host: HostRef::new(TestHost),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            out.attrs,
            vec![(
                "deps".into(),
                AttrValue::List(vec![
                    s("//over:ride"),
                    s(":dep"),
                    s("True"),
                    s("None"),
                    s(r#"//found:data data.json srcs:value:glob(["*.x"])"#),
                    s("mine"),
                    s("//pkg:new")
                ])
            )]
        );
    });
}

#[test]
fn host_methods_outside_their_callbacks_fail() {
    let spec = spec();
    let err = with_worker(|w| {
        w.resolve(
            &spec,
            &RuleRequest {
                rule: Arc::new(RuleView::default()),
                ..Default::default()
            },
        )
        .unwrap_err()
    });
    assert!(
        err.message
            .contains("ctx.find is available only in resolve"),
        "{}",
        err.message
    );
}

/// A host for the file, kind-map and provider surfaces.
struct FilesHost;

impl Host for FilesHost {
    fn extract(&self, key: &str, path: &str) -> Result<Option<Arc<orion_extract::Value>>, String> {
        Ok((path == "a/tsconfig.json").then(|| {
            Arc::new(orion_extract::Value::record([(
                "key",
                orion_extract::Value::String(key.into()),
            )]))
        }))
    }

    fn has_file(&self, path: &str) -> Result<bool, String> {
        Ok(path == "a/package.json")
    }

    fn map_kind(&self, kind: &str) -> Result<Option<String>, String> {
        Ok((kind == "lib").then(|| "my_lib".into()))
    }

    fn find(&self, q: &FindQuery<'_>) -> Result<FindAnswer, crate::report::CodedFailure> {
        let provider = q
            .provider
            .ok_or("the test asks for a provider".to_owned())?;
        Ok(FindAnswer {
            found: vec![Found {
                label: format!("//{provider}:{}", q.imp),
                embeds: vec![],
                self_import: false,
                lacks: None,
                lacks_in: vec![],
            }],
            unresolved: vec![],
        })
    }
}

const FILES_LANG: &str = r#"
def _ownership(r):
    deps = r.ownership("deps")
    srcs = r.ownership("srcs")
    entries = r.expr("deps").list
    return [deps.state, deps.kept_by] + [e if type(e) == "string" else e.source for e in deps.kept_entries] + [
        srcs.state,
        str(srcs.kept_by),
        str(len(srcs.kept_entries)),
        r.ownership("srcs", phase = "resolve").state,
        r.ownership("deps", phase = "resolve").kept_by,
        r.ownership("srcs", phase = "kind_change").state,
        str(r.ownership("none")),
        str(len(entries)),
        str(entries[2].keep),
        str(r.expr("deps").keep),
        str(r.expr("srcs").list),
        str(r.expr("srcs").concat[0].list),
    ]

def _generate_rules(ctx):
    r = ctx.build_file.rules[0]
    srcs = r.attr("srcs")
    g = srcs.concat[1].glob
    ctx.targets.provide("a.x", [generate.Symbol("lang_files", "a")])
    ctx.targets.provide("//other:t", [generate.Symbol("lang_files", "b")])
    ctx.targets.provide(generate.Import("lang_files", "c", multiple = True), [generate.Symbol("lang_files", "d")])
    ctx.targets.add("lib", "new", attrs = {
        "found": str(ctx.extract("cfg", "a/tsconfig.json").key),
        "missing": str(ctx.extract("cfg", "a/none.json")),
        "has": [str(ctx.has_file("a/package.json")), str(ctx.has_file("a/x.json"))],
        "kind": [ctx.map_kind("lib"), str(ctx.map_kind("bin"))],
        "repo": ctx.repo_name,
        "main": ctx.main_repo_names,
        "list": srcs.concat[0].literal,
        "glob": g.patterns + g.excludes,
        "kept": _ownership(r),
        "match": [str(generate.glob.matches("**/*.{ts,tsx}", "a/b.tsx")), str(generate.glob.valid("["))],
    })
    ctx.targets.add("lib", "old", change_kind = True, lacks = ["tsconfig"], map_kind_key = "lib:unit")
    ctx.targets.empty("lib", "gone")
    ctx.targets.empty("lib", "gone_unit", map_kind_key = "lib:unit", change_kind = True)

def _resolve(ctx, rule):
    rule.set_attr("deps", [f.label for f in ctx.find("proto", "p.proto", provider = "proto")] + ctx.files)
"#;

#[test]
fn files_kinds_and_rule_markers_reach_callbacks() {
    let kwargs = r#"api = 0,
    kinds = [generate.kind(name = "lib", resolve = ["deps"], qualified_map_kind = True)],
    extract = {"cfg": generate.extract.jsonc(filter = "*.json")},
    generate_rules = _generate_rules, resolve = _resolve"#;
    let fx = Fixture::new(&[("lang.axl", &language_file(FILES_LANG, kwargs))]);
    let spec = fx.load("lang.axl", &["lang"]).unwrap().languages[0]
        .spec
        .clone();
    let file = starlark_cst::parse(
        "BUILD",
        "lib(\n    name = \"old\",\n    srcs = [\"a.x\"] + glob([\"**/*.x\"], exclude = [\"b.x\"]),\n    # keep\n    deps = [\n        \"k\",  # keep\n        \"d\",\n        X,  # keep\n    ],\n)\n",
    )
    .unwrap();
    let starlark_cst::Expr::Call(call) = &file.stmts[0] else {
        panic!()
    };
    let attr = |i: usize| {
        let starlark_cst::Expr::Assign(a) = &call.list[i] else {
            panic!()
        };
        AttrValue::Expr(crate::view::ExprValue::new(a.rhs.clone()))
    };
    let AttrValue::Expr(deps) = attr(2) else {
        unreachable!()
    };
    let starlark_cst::Expr::List(entries) = deps.expr() else {
        panic!()
    };
    let kept = [0, 2]
        .map(|i| crate::view::ExprValue::new(entries.list[i].clone()))
        .to_vec();
    let old = Arc::new(RuleView {
        kind: "lib".into(),
        name: "old".into(),
        attrs: vec![("srcs".into(), attr(1)), ("deps".into(), attr(2))],
        ownership: vec![
            (
                "srcs".into(),
                Ownership {
                    generate: State::Owned,
                    resolve: State::Unmanaged,
                    kind_change: State::Partial,
                    kept_entries: Vec::new(),
                },
            ),
            (
                "deps".into(),
                Ownership {
                    generate: State::Kept(KeptBy::Attr),
                    resolve: State::Kept(KeptBy::Rule),
                    kind_change: State::Kept(KeptBy::Attr),
                    kept_entries: kept,
                },
            ),
        ],
        ..Default::default()
    });
    let out = generate(
        &spec,
        &GenerateRequest {
            repo_name: "repo".into(),
            main_repo_names: Arc::new(vec!["r".into()]),
            build_file: Some(Arc::new(BuildFileView {
                rules: vec![old],
                ..Default::default()
            })),
            host: HostRef::new(FilesHost),
            ..Default::default()
        },
    )
    .unwrap();
    let l = |items: &[&str]| AttrValue::List(items.iter().map(|i| s(i)).collect());
    assert_eq!(
        out.targets[0].attrs,
        vec![
            ("found".into(), s("cfg")),
            ("missing".into(), s("None")),
            ("has".into(), l(&["True", "False"])),
            ("kind".into(), l(&["my_lib", "None"])),
            ("repo".into(), s("repo")),
            ("main".into(), l(&["r"])),
            ("list".into(), l(&["a.x"])),
            ("glob".into(), l(&["**/*.x", "b.x"])),
            (
                "kept".into(),
                l(&[
                    "kept",
                    "attr",
                    "k",
                    "X",
                    "owned",
                    "None",
                    "0",
                    "unmanaged",
                    "rule",
                    "partial",
                    "None",
                    "3",
                    "True",
                    "False",
                    "None",
                    "[\"a.x\"]"
                ])
            ),
            ("match".into(), l(&["True", "False"])),
        ]
    );
    let sym = |imp: &str| {
        vec![crate::values::Symbol {
            lang: "lang_files".into(),
            imp: imp.into(),
            file: None,
        }]
    };
    assert_eq!(
        out.provided,
        vec![
            (Provider::Label("a.x".into()), sym("a")),
            (Provider::Label("//other:t".into()), sym("b")),
            (
                Provider::Import(crate::values::Import {
                    lang: "lang_files".into(),
                    imp: "c".into(),
                    optional: false,
                    multiple: true,
                    ancestor: false,
                    src: None,
                }),
                sym("d")
            ),
        ]
    );
    assert_eq!(
        (
            out.targets[1].name.as_str(),
            out.targets[1].change_kind,
            out.targets[1].lacks.clone(),
            out.targets[1].map_kind_key.as_deref(),
            out.targets[0].change_kind,
            out.targets[0].lacks.clone(),
            out.targets[0].map_kind_key.as_deref(),
        ),
        (
            "old",
            true,
            vec!["tsconfig".to_string()],
            Some("lib:unit"),
            false,
            vec![],
            None
        )
    );
    let empty = |name: &str, key: Option<&str>, change_kind| Empty {
        kind: "lib".into(),
        name: name.into(),
        map_kind_key: key.map(str::to_owned),
        change_kind,
        declared_only: false,
    };
    assert_eq!(
        out.empty,
        vec![
            empty("gone", None, false),
            empty("gone_unit", Some("lib:unit"), true)
        ]
    );
    let out = with_worker(|w| {
        w.resolve(
            &spec,
            &RuleRequest {
                rule: Arc::new(RuleView {
                    kind: "lib".into(),
                    name: "new".into(),
                    ..Default::default()
                }),
                files: Arc::new(vec!["a.x".into()]),
                host: HostRef::new(FilesHost),
                ..Default::default()
            },
        )
        .unwrap()
    });
    assert_eq!(
        out.attrs,
        vec![("deps".into(), l(&["//proto:p.proto", "a.x"]))]
    );
}

/// A host whose `ctx.glob` names the glob it was asked to expand.
struct GlobHost;

impl Host for GlobHost {
    fn glob(&self, g: &orion_extract::bazel_glob::Glob) -> Result<Vec<String>, String> {
        Ok(vec![
            g.include.join(","),
            g.exclude.join(","),
            g.exclude_directories.to_string(),
        ])
    }
}

#[test]
fn ctx_glob_expands_through_the_host_and_refuses_patterns_bazel_rejects() {
    let src = language_file(
        r#"
def _globs(ctx):
    return ctx.glob(["**/*.svg", "a/*"], exclude = ["a/b.svg"]) + [str(ctx.glob(["a**"])), str(ctx.glob(["*"], exclude = ["a//b*"]))]

def _generate_rules(ctx):
    ctx.targets.add("lib", "new", attrs = {"globs": _globs(ctx)})

def _resolve(ctx, rule):
    rule.set_attr("deps", _globs(ctx))
"#,
        r#"api = 0, kinds = [generate.kind(name = "lib", resolve = ["deps"])], generate_rules = _generate_rules, resolve = _resolve"#,
    );
    let fx = Fixture::new(&[("lang.axl", &src)]);
    let spec = fx.load("lang.axl", &["lang"]).unwrap().languages[0]
        .spec
        .clone();
    let want = AttrValue::List(
        ["**/*.svg,a/*", "a/b.svg", "true", "None", "None"]
            .map(s)
            .to_vec(),
    );
    let out = generate(
        &spec,
        &GenerateRequest {
            host: HostRef::new(GlobHost),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(out.targets[0].attrs, vec![("globs".into(), want.clone())]);
    let out = with_worker(|w| {
        w.resolve(
            &spec,
            &RuleRequest {
                rule: Arc::new(RuleView {
                    kind: "lib".into(),
                    name: "new".into(),
                    ..Default::default()
                }),
                host: HostRef::new(GlobHost),
                ..Default::default()
            },
        )
        .unwrap()
    });
    assert_eq!(out.attrs, vec![("deps".into(), want)]);
}

#[test]
fn only_configure_may_write_ctx_data() {
    for (callback, kwargs) in [
        (
            "_generate_rules",
            "api = 0, generate_rules = _generate_rules",
        ),
        ("_resolve", "api = 0, resolve = _resolve"),
    ] {
        let src = language_file(
            &format!(
                "def {callback}(ctx, *rule):\n    if ctx.data.get(\"k\") != \"v\":\n        fail(\"inherited data is readable\")\n    ctx.data[\"k\"] = \"w\"\n"
            ),
            kwargs,
        );
        let fx = Fixture::new(&[("lang.axl", &src)]);
        let spec = fx
            .load("lang.axl", &["lang"])
            .unwrap()
            .languages
            .remove(0)
            .spec;
        let data = crate::Data::from_entries(&[("k".to_owned(), s("v"))]);
        let err = if callback == "_generate_rules" {
            generate(
                &spec,
                &GenerateRequest {
                    data,
                    ..Default::default()
                },
            )
            .unwrap_err()
        } else {
            with_worker(|w| {
                w.resolve(
                    &spec,
                    &RuleRequest {
                        label: "//:x".into(),
                        data,
                        ..Default::default()
                    },
                )
            })
            .unwrap_err()
        };
        assert!(
            !err.message.contains("inherited data is readable"),
            "{callback}: {}",
            err.message
        );
        assert!(
            err.message.contains("ctx.data[\"k\"] = \"w\""),
            "{callback}: {}",
            err.message
        );
    }
}

#[test]
fn configure_reads_and_sets_other_languages_config() {
    let src = language_file(
        r#"
def _configure(ctx):
    proto = ctx.other_config("proto")
    ctx.data["before"] = proto.strip
    ctx.set_other_config("proto", "strip", "/" + ctx.rel)
    ctx.data["after"] = ctx.other_config("proto").strip
    ctx.data["missing"] = ctx.other_config("nope")
"#,
        "api = 0, configure = _configure",
    );
    let fx = Fixture::new(&[("lang.axl", &src)]);
    let spec = fx
        .load("lang.axl", &["lang"])
        .unwrap()
        .languages
        .remove(0)
        .spec;
    let others = OtherConfigs {
        names: Arc::new(vec!["proto".into(), "lang".into()]),
        values: vec![
            Arc::new(vec![
                ("strip".into(), AttrValue::None),
                ("on".into(), AttrValue::Bool(true)),
            ]),
            Arc::new(Vec::new()),
        ],
    };
    let request = ConfigureRequest {
        rel: "m".into(),
        others: others.clone(),
        ..Default::default()
    };
    let out = with_worker(|w| w.configure(&spec, &request)).unwrap();
    assert_eq!(
        out.data.entries().unwrap(),
        vec![
            ("before".into(), AttrValue::None),
            ("after".into(), s("/m")),
            ("missing".into(), AttrValue::None),
        ]
    );
    assert_eq!(
        out.writes,
        vec![ConfigWrite {
            lang: "proto".into(),
            key: "strip".into(),
            value: s("/m"),
        }]
    );
    for (call, want) in [
        ("ctx.other_config(\"lang\")", "names the calling language"),
        (
            "ctx.set_other_config(\"nope\", \"strip\", \"x\")",
            "has no language",
        ),
        (
            "ctx.set_other_config(\"proto\", \"nope\", \"x\")",
            "declares no directive",
        ),
        (
            "ctx.set_other_config(\"proto\", \"on\", \"x\")",
            "does not take this value",
        ),
    ] {
        let src = language_file(
            &format!("def _configure(ctx):\n    {call}\n"),
            "api = 0, configure = _configure",
        );
        let fx = Fixture::new(&[("lang.axl", &src)]);
        let spec = fx
            .load("lang.axl", &["lang"])
            .unwrap()
            .languages
            .remove(0)
            .spec;
        let err = with_worker(|w| w.configure(&spec, &request)).unwrap_err();
        assert!(err.message.contains(want), "{call}: {}", err.message);
    }
}

/// Counts the extractions it is asked for.
#[derive(Default)]
struct CountingHost(std::sync::atomic::AtomicUsize);

impl Host for CountingHost {
    fn extract_source(&self, _path: &str) -> crate::generate::Extracted {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        vec![("info".to_owned(), Some(info("p")))]
    }
}

#[test]
fn a_source_is_extracted_when_first_read_and_only_then() {
    for (body, want) in [
        ("    [s.path for s in ctx.sources.x]\n", 0),
        (
            "    s = ctx.sources.x[0]\n    [s.extracted.info, s.extracted.info, s.extracted]\n",
            1,
        ),
        ("    [s.extracted.info for s in ctx.sources.x]\n", 2),
    ] {
        let src = language_file(
            &format!("def _generate_rules(ctx):\n{body}"),
            "api = 0, sources = {\"x\": generate.match.extensions(\".x\")}, extract = {\"info\": generate.extract.proto_file()}, generate_rules = _generate_rules",
        );
        let fx = Fixture::new(&[("lang.axl", &src)]);
        let spec = fx
            .load("lang.axl", &["lang"])
            .unwrap()
            .languages
            .remove(0)
            .spec;
        let host = Arc::new(CountingHost::default());
        generate(
            &spec,
            &GenerateRequest {
                sources: vec![("x".into(), vec!["a.x".into(), "b.x".into()])],
                host: HostRef(host.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            host.0.load(std::sync::atomic::Ordering::SeqCst),
            want,
            "{body}"
        );
    }
}

#[test]
fn a_symbol_names_its_file_for_a_rule_only() {
    let add = r#"
def _generate_rules(ctx):
    s = generate.Symbol("x", "p/a", file = "a.x")
    t = generate.Symbol("x", "p/b")
    ctx.targets.add("lib", "lib", provides = [s, t])
    print(s, s.file, t, t.file)
"#;
    let provide = r#"
def _generate_rules(ctx):
    ctx.targets.provide("a.x", [generate.Symbol("x", "p/a", file = "a.x")])
"#;
    let kwargs =
        r#"api = 0, kinds = [generate.kind(name = "lib")], generate_rules = _generate_rules"#;
    let fx = Fixture::new(&[
        ("add.axl", &language_file(add, kwargs)),
        ("provide.axl", &language_file(provide, kwargs)),
    ]);
    let spec = |file: &str| fx.load(file, &["lang"]).unwrap().languages[0].spec.clone();
    let out = generate(&spec("add.axl"), &GenerateRequest::default()).unwrap();
    let symbol = |imp: &str, file: Option<&str>| crate::values::Symbol {
        lang: "x".into(),
        imp: imp.into(),
        file: file.map(str::to_owned),
    };
    assert_eq!(
        out.targets[0].provides,
        [symbol("p/a", Some("a.x")), symbol("p/b", None)]
    );
    assert_eq!(
        out.messages,
        [crate::report::Message::Print(
            r#"generate.Symbol("x", "p/a", file = "a.x") a.x generate.Symbol("x", "p/b") None"#
                .into()
        )]
    );
    let err = generate(&spec("provide.axl"), &GenerateRequest::default()).unwrap_err();
    assert!(
        err.message
            .contains("names a file, which only `ctx.targets.add` takes"),
        "{}",
        err.message
    );
}

/// A `map_kind_key` must qualify a kind the language declares with
/// `qualified_map_kind`, on `ctx.targets.add` and `ctx.targets.empty` alike.
#[test]
fn map_kind_key_needs_a_qualified_kind() {
    let calls = [
        r#"ctx.targets.add("lib", "a", map_kind_key = "lib:unit")"#,
        r#"ctx.targets.empty("lib", "a", map_kind_key = "lib:unit")"#,
        r#"ctx.targets.add("q", "a", map_kind_key = "q")"#,
        r#"ctx.targets.add("q", "a", map_kind_key = "q:")"#,
        r#"ctx.targets.add("q", "a", map_kind_key = "other:unit")"#,
    ];
    for call in calls {
        let src = format!("def _generate_rules(ctx):\n    {call}\n");
        let kwargs = r#"api = 0,
    kinds = [generate.kind(name = "lib"), generate.kind(name = "q", qualified_map_kind = True)],
    generate_rules = _generate_rules"#;
        let fx = Fixture::new(&[("lang.axl", &language_file(&src, kwargs))]);
        let spec = fx.load("lang.axl", &["lang"]).unwrap().languages[0]
            .spec
            .clone();
        let err = generate(&spec, &GenerateRequest::default()).unwrap_err();
        assert!(
            err.message.contains(
                "for a kind the language declares with qualified_map_kind = True (declared so: q)"
            ),
            "{call}: {}",
            err.message
        );
    }
}

const REMOVE_LANG: &str = r#"
def _generate_rules(ctx):
    if ctx.rel == "empty_name":
        ctx.targets.remove("")
    ctx.targets.remove("a")
    ctx.targets.remove("a")
    ctx.targets.remove(name = "a", kind = "lib")
    ctx.targets.remove("twice", "lib")
    ctx.targets.remove("missing")
"#;

/// `ctx.targets.remove(name, kind = None)` marks the BUILD file's first rule
/// of the name empty, as a rule of `kind` or of its own kind, declared or
/// not, with `declared_only` for the core to drop the mark when the run's
/// merge cannot know the kind (see `Empty::declared_only`); a name the file
/// lacks, or a directory without a BUILD file, marks nothing, and an empty
/// name fails.
#[test]
fn remove_marks_the_build_files_rule_of_the_name_empty() {
    let kwargs = r#"api = 0, generate_rules = _generate_rules"#;
    let fx = Fixture::new(&[("lang.axl", &language_file(REMOVE_LANG, kwargs))]);
    let spec = fx.load("lang.axl", &["lang"]).unwrap().languages[0]
        .spec
        .clone();
    let rule = |kind: &str, name: &str| {
        Arc::new(RuleView {
            kind: kind.into(),
            name: name.into(),
            ..Default::default()
        })
    };
    let build_file = Some(Arc::new(BuildFileView {
        rules: vec![
            rule("some_macro", "a"),
            rule("lib", "a"),
            rule("other", "twice"),
        ],
        ..Default::default()
    }));
    let request = GenerateRequest {
        build_file: build_file.clone(),
        ..Default::default()
    };
    let empty = |kind: &str, name: &str| Empty {
        kind: kind.into(),
        name: name.into(),
        map_kind_key: None,
        change_kind: false,
        declared_only: true,
    };
    assert_eq!(
        generate(&spec, &request).unwrap().empty,
        vec![
            empty("some_macro", "a"),
            empty("lib", "a"),
            empty("lib", "twice")
        ]
    );
    assert!(
        generate(&spec, &GenerateRequest::default())
            .unwrap()
            .empty
            .is_empty()
    );
    let err = generate(
        &spec,
        &GenerateRequest {
            rel: "empty_name".into(),
            build_file,
            ..Default::default()
        },
    )
    .unwrap_err();
    assert!(
        err.message
            .contains("ctx.targets.remove: the name is empty"),
        "{err}"
    );
}

/// A `generate.Source` in a rule's attribute or private value, alone or in
/// a list or dict, is its path, as aspect-gazelle wrote a source; it is no
/// value of `ctx.contribute`.
#[test]
fn sources_in_rule_values_are_their_paths() {
    let src = r#"
def _generate_rules(ctx):
    srcs = ctx.sources.src
    if ctx.rel == "contribute":
        ctx.contribute("", "k", srcs[0])
        return
    ctx.targets.add("lib", "a", attrs = {"srcs": srcs, "main": srcs[1], "env": {"f": [srcs[0]]}}, private = {"p": srcs[0]})
"#;
    let kwargs = r#"api = 0, sources = {"src": generate.match.extensions(".x")}, generate_rules = _generate_rules"#;
    let fx = Fixture::new(&[("lang.axl", &language_file(src, kwargs))]);
    let spec = fx.load("lang.axl", &["lang"]).unwrap().languages[0]
        .spec
        .clone();
    let request = |rel: &str| GenerateRequest {
        rel: rel.into(),
        sources: vec![("src".into(), vec!["a.x".into(), "b/c.x".into()])],
        ..Default::default()
    };
    let out = generate(&spec, &request("")).unwrap();
    assert_eq!(
        out.targets[0].attrs,
        vec![
            ("srcs".into(), AttrValue::List(vec![s("a.x"), s("b/c.x")])),
            ("main".into(), s("b/c.x")),
            (
                "env".into(),
                AttrValue::Dict(vec![("f".into(), AttrValue::List(vec![s("a.x")]))])
            ),
        ]
    );
    assert_eq!(out.targets[0].private, vec![("p".into(), s("a.x"))]);
    let err = generate(&spec, &request("contribute")).unwrap_err();
    assert!(
        err.message
            .contains("a `generate.Source` cannot be an attribute value"),
        "{err}"
    );
}
