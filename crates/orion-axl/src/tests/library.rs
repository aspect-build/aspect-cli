//! The `@orion//` library's helpers, `ctx.report`, and the callbacks the
//! core calls besides `generate`: `fix`, the lifecycle callbacks, and the
//! resolution chain's `skip`, `find` and `fallback` through
//! `resolution.resolve_rule`.

use std::sync::Arc;

use super::{Fixture, language_file};
use crate::generate::{AttrValue, GenerateRequest, generate, with_worker};
use crate::hooks::{Finder, FixRequest, LifecycleRequest, RuleRequest};
use crate::host::{Found, Host, HostRef};
use crate::language::Hook;
use crate::loader::Loader;
use crate::report::{Message, Severity};
use crate::values::Import;
use crate::view::{BuildFileView, FileEdit, LoadView, RuleView};

/// Evaluates `src` as a module of a fixture, so its top-level assertions
/// run.
fn eval(src: &str) -> anyhow::Result<()> {
    let fx = Fixture::new(&[("check.axl", src)]);
    Loader::new().eval(&fx.root(), &fx.root().join("check.axl")).map(|_| ())
}

#[test]
fn paths_labels_and_naming_follow_go_and_gazelle() {
    eval(
        r#"
load("@orion//paths.axl", "paths")
load("@orion//labels.axl", "labels")
load("@orion//naming.axl", "naming")

def check(got, want):
    if got != want:
        fail("got %r, want %r" % (got, want))

check(paths.join("a", "", "../b/./c"), "b/c")
check(paths.join("", ""), "")
check(paths.dir("a/b.proto"), "a")
check(paths.dir("b.proto"), ".")
check(paths.base("a/b/"), "b")
check(paths.has_prefix("a/b", "a"), True)
check(paths.has_prefix("ab", "a"), False)
check(paths.trim_prefix("a/b/c", "a"), "b/c")
check(paths.import_path("x/y", "f.proto", "/x", "p"), "p/y/f.proto")
check(paths.import_path("x/y", "f.proto", "z", ""), None)
check(paths.import_path("x/y", "f.proto"), "x/y/f.proto")

check(labels.new("", "a/b", "b"), "//a/b")
check(labels.new("r", "", "r"), "@r")
check(labels.new("r", "p", "n"), "@r//p:n")
check(labels.parse(":n").relative, True)
check(labels.parse("@@r//p").canonical, True)
check(labels.parse("//p").name, "p")
check(labels.parse("//p:"), None)
check(labels.format(labels.parse("@r//p:n")), "@r//p:n")
check(labels.relative("//a:b", "", "a"), ":b")
check(labels.relative("//a:b", "", "c"), "//a:b")
check(labels.relative("@r//a:b", "", "a"), "@r//a:b")
check(labels.absolute(":b", "", "a"), "//a:b")
check(labels.same("//a:a", "//a"), True)

check(naming.identifier("a-b.c"), "a_b_c")
check(naming.rule_name(["", "example.com/foo;bar_pkg", "x"], "_proto"), "bar_pkg_proto")
check(naming.rule_name(["a/b.c"], "_go_proto"), "c_go_proto")
check(naming.rule_name(["--"], "_proto"), "root_proto")
"#,
    )
    .unwrap();
}

#[test]
fn library_files_load_only_the_library() {
    let err = format!("{:#}", eval(r#"load("@orion//nope.axl", "x")"#).unwrap_err());
    assert!(err.contains("may load only @orion//orion.axl, Orion's library"), "{err}");
}

const REPORTING: &str = r#"
def _generate(ctx):
    print("first")
    ctx.report("warning", "second", path = "a/BUILD.bazel")
    print("third")
    ctx.index_dirs(["x/y", ""])
"#;

#[test]
fn reports_keep_their_place_among_prints_and_index_dirs_come_back() {
    let fx = Fixture::new(&[("lang.axl", &language_file(REPORTING, "api = 0, generate = _generate"))]);
    let spec = fx.load("lang.axl", &["lang"]).unwrap().languages.remove(0).spec;
    let out = generate(&spec, &GenerateRequest::default()).unwrap();
    assert_eq!(
        out.messages,
        vec![
            Message::Print("first".into()),
            Message::Report {
                severity: Severity::Warning,
                message: "second".into(),
                path: Some("a/BUILD.bazel".into()),
            },
            Message::Print("third".into()),
        ]
    );
    assert_eq!(out.index_dirs, vec!["x/y", ""]);
}

#[test]
fn an_unknown_severity_and_an_absolute_index_dir_fail() {
    for body in [r#"ctx.report("fatal", "x")"#, r#"ctx.index_dirs(["/abs"])"#] {
        let src = language_file(&format!("def _generate(ctx):\n    {body}\n"), "api = 0, generate = _generate");
        let fx = Fixture::new(&[("lang.axl", &src)]);
        let spec = fx.load("lang.axl", &["lang"]).unwrap().languages.remove(0).spec;
        assert!(generate(&spec, &GenerateRequest::default()).is_err(), "{body}");
    }
}

const FIXING: &str = r#"
def _fix(ctx):
    f = ctx.build_file
    for l in f.loads:
        if l.name == "@old//:defs.bzl":
            l.delete()
            for s in l.symbols:
                f.add_load("@new//:" + s + ".bzl", [s], index = l.index)
    for r in f.rules:
        if r.kind == "gone":
            r.delete()
        elif ctx.should_fix:
            r.set_kind("renamed")
            r.set_attr("tags", ["fixed"])
            r.del_attr("old")
    ctx.report("info", "fixed " + ctx.rel)

def _on_start(ctx):
    print("start " + str(ctx.config.flag))
"#;

fn fixing_spec(fx: &Fixture) -> crate::LanguageSpec {
    fx.load(
        "lang.axl",
        &["lang"],
    )
    .unwrap()
    .languages
    .remove(0)
    .spec
}

#[test]
fn fix_edits_come_back_in_call_order_and_lifecycle_callbacks_run() {
    let src = language_file(
        FIXING,
        r#"api = 0, directives = {"flag": orion.directive.bool()}, fix = _fix, on_start = _on_start"#,
    );
    let fx = Fixture::new(&[("lang.axl", &src)]);
    let spec = fixing_spec(&fx);
    let view = Arc::new(BuildFileView {
        path: "p/BUILD.bazel".into(),
        rules: vec![
            Arc::new(RuleView {
                kind: "gone".into(),
                ..Default::default()
            }),
            Arc::new(RuleView {
                kind: "kept".into(),
                ..Default::default()
            }),
        ],
        stmt_count: 3,
        loads: vec![LoadView {
            name: "@old//:defs.bzl".into(),
            symbols: vec!["a".into(), "b".into()],
            index: 0,
        }],
    });
    let request = FixRequest {
        rel: "p".into(),
        build_file: view,
        should_fix: true,
        ..Default::default()
    };
    with_worker(|w| {
        let out = w.fix(&spec, &request).unwrap();
        let s = |v: &str| v.to_owned();
        assert_eq!(
            out.edits,
            vec![
                FileEdit::DeleteLoad(0),
                FileEdit::InsertLoad {
                    name: s("@new//:a.bzl"),
                    symbols: vec![s("a")],
                    index: 0
                },
                FileEdit::InsertLoad {
                    name: s("@new//:b.bzl"),
                    symbols: vec![s("b")],
                    index: 0
                },
                FileEdit::DeleteRule(0),
                FileEdit::SetKind(1, s("renamed")),
                FileEdit::SetAttr(1, s("tags"), AttrValue::List(vec![AttrValue::String(s("fixed"))])),
                FileEdit::DelAttr(1, s("old")),
            ]
        );
        assert_eq!(
            out.messages,
            vec![Message::Report {
                severity: Severity::Info,
                message: s("fixed p"),
                path: None
            }]
        );
        let started = w
            .lifecycle(
                &spec,
                Hook::OnStart,
                &LifecycleRequest {
                    config: vec![(s("flag"), AttrValue::Bool(true))],
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(started.messages, vec![Message::Print(s("start True"))]);
        assert!(w.lifecycle(&spec, Hook::OnFinish, &LifecycleRequest::default()).unwrap().messages.is_empty());
    });
}

#[test]
fn only_fix_may_edit_a_build_file() {
    let src = language_file(
        r#"
def _generate(ctx):
    ctx.build_file.loads[0].delete()
"#,
        "api = 0, generate = _generate",
    );
    let fx = Fixture::new(&[("lang.axl", &src)]);
    let spec = fixing_spec(&fx);
    let request = GenerateRequest {
        build_file: Some(Arc::new(BuildFileView {
            loads: vec![LoadView::default()],
            ..Default::default()
        })),
        ..Default::default()
    };
    let err = generate(&spec, &request).unwrap_err();
    assert!(err.message.contains("the load is read-only"), "{}", err.message);
}

/// A host whose index knows `indexed` and `mine` (the rule itself).
struct ChainHost;

impl Host for ChainHost {
    fn override_label(&self, _lang: &str, imp: &str) -> Result<Option<String>, String> {
        Ok((imp == "over").then(|| "//over:ride".to_owned()))
    }

    fn find(&self, _lang: &str, imp: &str) -> Result<Vec<Found>, String> {
        Ok(match imp {
            "indexed" => vec![Found {
                label: "//ix:a".into(),
                embeds: vec![],
                self_import: false,
            }],
            "mine" => vec![Found {
                label: "//me:me".into(),
                embeds: vec![],
                self_import: true,
            }],
            _ => vec![],
        })
    }

    fn relative(&self, label: &str) -> Result<String, String> {
        Ok(label.replace("//me:", ":"))
    }

    fn is_self(&self, label: &str) -> Result<bool, String> {
        Ok(label == "//me:me")
    }
}

const CHAIN: &str = r#"
def _skip(ctx, imp):
    return imp.imp.startswith("std/")

def _fallback(ctx, imp):
    if imp.imp == "late":
        return ["//fall:back", "//fall:twice"]
    return None

def _find(ctx, lang, imp):
    if imp.imp == "found":
        return [orion.FindResult("//found:" + lang + "_" + ctx.config.flavor), orion.FindResult("//me:me")]
    return []

finder = orion.language(name = "finder", api = 0, directives = {"flavor": orion.directive.string()}, find = _find)
"#;

#[test]
fn the_default_chain_runs_skip_override_index_finders_and_fallback() {
    let src = language_file(CHAIN, "api = 0, skip = _skip, fallback = _fallback");
    let fx = Fixture::new(&[("lang.axl", &src)]);
    let mut langs = fx.load("lang.axl", &["lang", "finder"]).unwrap().languages;
    let finder = langs.pop().unwrap().spec;
    let spec = langs.pop().unwrap().spec;
    let imp = |imp: &str, multiple: bool| {
        AttrValue::Import(Import {
            lang: "lang".into(),
            imp: imp.into(),
            optional: false,
            multiple,
            ancestor: false,
            src: None,
        })
    };
    let request = RuleRequest {
        rel: "me".into(),
        label: "//me:me".into(),
        rule: Arc::new(RuleView {
            kind: "lib".into(),
            name: "me".into(),
            attrs: vec![
                (
                    "deps".into(),
                    AttrValue::List(vec![
                        imp("std/io", false),
                        imp("over", false),
                        imp("indexed", false),
                        imp("mine", false),
                        imp("found", false),
                        imp("late", true),
                        imp("nothing", false),
                    ]),
                ),
                ("one".into(), imp("indexed", false)),
                ("none".into(), imp("nothing", false)),
            ],
            ..Default::default()
        }),
        finders: Arc::new(vec![Finder {
            language: finder,
            config: vec![("flavor".into(), AttrValue::String("x".into()))],
            data: vec![],
        }]),
        host: HostRef::new(ChainHost),
        ..Default::default()
    };
    let out = with_worker(|w| w.resolve(&spec, &request)).unwrap();
    let s = |v: &str| AttrValue::String(v.into());
    assert_eq!(
        out.attrs,
        vec![
            (
                "deps".into(),
                AttrValue::List(vec![
                    s("//over:ride"),
                    s("//ix:a"),
                    s("//found:lang_x"),
                    s("//fall:back"),
                    s("//fall:twice"),
                ])
            ),
            ("one".into(), s("//ix:a")),
            ("none".into(), AttrValue::None),
        ]
    );
}

#[test]
fn placeholders_a_resolve_callback_sets_are_resolved_by_the_library() {
    let src = language_file(
        r#"
load("@orion//resolve.axl", "resolution")

def _resolve(ctx, rule):
    rule.set_attr("deps", [orion.Import("lang", "indexed"), "//kept"])
    resolution.unresolved(ctx, orion.Import("lang", "gone", src = "a.x"), "error")
"#,
        "api = 0, resolve = _resolve",
    );
    let fx = Fixture::new(&[("lang.axl", &src)]);
    let spec = fx.load("lang.axl", &["lang"]).unwrap().languages.remove(0).spec;
    let request = RuleRequest {
        rel: "me".into(),
        label: "//me:me".into(),
        host: HostRef::new(ChainHost),
        ..Default::default()
    };
    let out = with_worker(|w| w.resolve(&spec, &request)).unwrap();
    let s = |v: &str| AttrValue::String(v.into());
    assert_eq!(out.attrs, vec![("deps".into(), AttrValue::List(vec![s("//ix:a"), s("//kept")]))]);
    assert_eq!(
        out.messages,
        vec![Message::Report {
            severity: Severity::Error,
            message: "//me:me: no rule provides import \"gone\" of language lang".into(),
            path: Some("me/a.x".into()),
        }]
    );
}
