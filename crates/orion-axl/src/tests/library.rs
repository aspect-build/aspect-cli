//! The `@aspect//generate/` library's helpers, `ctx.report`, and the callbacks the
//! core calls besides `generate_rules`: `fix`, the lifecycle callbacks, and the
//! resolution chain's `skip`, `find` and `fallback` through
//! `resolution.resolve_rule`, with its ancestor imports and its handling of
//! unresolved and ambiguous imports.

use std::sync::Arc;

use super::{Fixture, language_file};
use crate::generate::{AttrValue, GenerateRequest, generate, with_worker};
use crate::hooks::{Finder, FixRequest, LifecycleRequest, RuleRequest};
use crate::host::{FindAnswer, FindQuery, Found, Host, HostRef};
use crate::language::Hook;
use crate::loader::Loader;
use crate::report::{Message, Severity};
use crate::values::Import;
use crate::view::{BuildFileView, FileEdit, LoadView, RuleView};

/// Evaluates `src` as a module of a fixture, so its top-level assertions
/// run.
fn eval(src: &str) -> anyhow::Result<()> {
    let fx = Fixture::new(&[("check.axl", src)]);
    Loader::new()
        .eval(&fx.root(), &fx.root().join("check.axl"))
        .map(|_| ())
}

#[test]
fn paths_labels_and_naming_follow_go_and_gazelle() {
    eval(
        r#"
load("@aspect//generate/paths.axl", "paths")
load("@aspect//generate/labels.axl", "labels")
load("@aspect//generate/naming.axl", "naming")
load("@aspect//generate/api.axl", "generate")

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
check(labels.parse("@r-1.x~+_//p:n").repo, "r-1.x~+_")
check(labels.parse("@é//p:n"), None)
check(labels.parse("@r²//p:n"), None)
check(labels.format(labels.parse("@r//p:n")), "@r//p:n")
check(labels.parse_error("//a:b"), None)
check(labels.parse_error("@é//p:n"), 'label parse error: repository has invalid characters: "@é//p:n"')
check(labels.parse_error("//a:b:c"), 'label parse error: name has invalid characters: "//a:b:c"')
check(labels.parse_error("//p\\q:n"), 'label parse error: package has invalid characters: "//p\\\\q:n"')
check(labels.parse_error("//p:\tn\x01"), 'label parse error: name has invalid characters: "//p:\\tn\\x01"')
check(labels.parse_error("//p:"), 'label parse error: empty name: "//p:"')
check(labels.parse_error("//"), 'label parse error: empty package and name: "//"')
check(labels.parse_error("//p:n\u00a0"), None)
check(labels.parse_error("//p:n\u00a0", ascii_names = True), 'label parse error: name has invalid characters: "//p:n\\u00a0"')
check(labels.parse("//:文.csv").name, "文.csv")
check(labels.parse("@a//b:中文/文.csv").name, "中文/文.csv")
check(labels.parse("//:文.csv", ascii_names = True), None)
check(labels.parse("//文:a"), None)
check(labels.parse("//:a\x7f"), None)
check(labels.format(labels.parse("@r")), "@r")
check(labels.format(labels.parse("@@r")), "@@r//:r")
check(labels.format(labels.parse("/n")), ":/n")
check(generate.go_quote("é\u00ad'"), '"é\\u00ad\'"')
check(generate.go_quote("\u20c1"), '"\\u20c1"')
check(generate.go_quote("\u20c1", unicode = "17.0.0"), '"\u20c1"')
check(labels.parse_error("//p\u20c1:n"), 'label parse error: package has invalid characters: "//p\\u20c1:n"')
check(labels.parse_error("//p:n\u20c1", unicode = "17.0.0", ascii_names = True), 'label parse error: name has invalid characters: "//p:n\u20c1"')
check(labels.relative("//a:b", "", "a"), ":b")
check(labels.relative("//a:b", "", "c"), "//a:b")
check(labels.relative("@r//a:b", "", "a"), "@r//a:b")
check(labels.absolute(":b", "", "a"), "//a:b")
check(labels.same("//a:a", "//a"), True)
check(labels.relative("//café:x", "", "café"), ":x")
check(labels.relative("//café", "", "naïve"), "//café")
check(labels.relative("@é//p:x", "é", "p"), ":x")
check(labels.absolute(":x", "", "café"), "//café:x")
check(labels.absolute(":a\\b", "", "p"), "//p:a\\b")
check(labels.same("//café:café", "//café"), True)
check(labels.same("@@é//p:n", "@é//p:n"), True)
check(labels.relative("//p:", "", "p"), "//p:")
check(labels.relative("//café:", "", "café"), "//café:")
check(labels.relative("//", "", ""), "//")
check(labels.absolute(":", "", "p"), ":")
check(labels.same("//p:", "//p:p"), False)
check(labels.same("//p:", "//p:"), True)
check(labels.parse_unchecked("@m//naïve:é.svg"), labels.Label(repo = "m", pkg = "naïve", name = "é.svg"))
check(labels.parse_unchecked("//文").name, "文")
check(labels.parse_unchecked("@@r²//p").canonical, True)
check(labels.parse_unchecked("//p:"), labels.Label(pkg = "p", name = ""))
check(labels.parse_unchecked("@m//:"), labels.Label(repo = "m", pkg = "", name = ""))
check(labels.format(labels.parse_unchecked("//:")), "//:")
check(labels.parse_unchecked("//"), None)

check(naming.identifier("a-b.c"), "a_b_c")
check(naming.rule_name(["", "example.com/foo;bar_pkg", "x"], "_proto"), "bar_pkg_proto")
check(naming.rule_name(["a/b.c"], "_go_proto"), "c_go_proto")
check(naming.rule_name(["--"], "_proto"), "root_proto")
"#,
    )
    .unwrap();
}

#[test]
fn a_file_the_library_lacks_is_refused_naming_the_files_it_has() {
    let err = format!(
        "{:#}",
        eval(r#"load("@aspect//generate/nope.axl", "x")"#).unwrap_err()
    );
    assert!(
        err.contains(
            "`@aspect//generate/` has no `nope.axl`; its files are api.axl, paths.axl, labels.axl, naming.axl, resolve.axl, driver.axl"
        ),
        "{err}"
    );
}

const REPORTING: &str = r#"
def _generate_rules(ctx):
    print("first")
    ctx.report("warning", "second", path = "a/BUILD.bazel", code = "second-cause")
    print("third")
    ctx.report("info", "fourth", code = ["a-cause", "b-cause"], plain = True)
    ctx.index_dirs(["x/y", ""])
"#;

#[test]
fn reports_keep_their_place_among_prints_and_index_dirs_come_back() {
    let fx = Fixture::new(&[(
        "lang.axl",
        &language_file(REPORTING, "api = 0, generate_rules = _generate_rules"),
    )]);
    let spec = fx
        .load("lang.axl", &["lang"])
        .unwrap()
        .languages
        .remove(0)
        .spec;
    let out = generate(&spec, &GenerateRequest::default()).unwrap();
    assert_eq!(
        out.messages,
        vec![
            Message::Print("first".into()),
            Message::Report {
                severity: Severity::Warning,
                message: "second".into(),
                path: Some("a/BUILD.bazel".into()),
                codes: vec!["second-cause".into()],
                plain: false,
            },
            Message::Print("third".into()),
            Message::Report {
                severity: Severity::Info,
                message: "fourth".into(),
                path: None,
                codes: vec!["a-cause".into(), "b-cause".into()],
                plain: true,
            },
        ]
    );
    assert_eq!(out.index_dirs, vec!["x/y", ""]);
}

#[test]
fn an_unknown_severity_an_invalid_code_a_plain_warning_and_an_absolute_index_dir_fail() {
    for body in [
        r#"ctx.report("fatal", "x")"#,
        r#"ctx.report("warning", "x", plain = True)"#,
        r#"ctx.report("error", "x", code = "Bad")"#,
        r#"ctx.report("info", "x", code = [])"#,
        r#"ctx.report("info", "x", code = ["ok", 1])"#,
        r#"fail("x", code = [])"#,
        r#"fail("x", code = "a--b")"#,
        r#"ctx.index_dirs(["/abs"])"#,
    ] {
        let src = language_file(
            &format!("def _generate_rules(ctx):\n    {body}\n"),
            "api = 0, generate_rules = _generate_rules",
        );
        let fx = Fixture::new(&[("lang.axl", &src)]);
        let spec = fx
            .load("lang.axl", &["lang"])
            .unwrap()
            .languages
            .remove(0)
            .spec;
        assert!(
            generate(&spec, &GenerateRequest::default()).is_err(),
            "{body}"
        );
    }
}

/// `fail` reads as Starlark's, and carries the codes `code` gives.
#[test]
fn a_failure_carries_its_codes() {
    for (body, codes) in [
        (r#"fail("went", "wrong")"#, &[][..]),
        (
            r#"fail("went", "wrong", code = "one-cause")"#,
            &["one-cause"][..],
        ),
        (
            r#"fail("went", "wrong", code = ["b-cause", "a-cause"])"#,
            &["b-cause", "a-cause"][..],
        ),
    ] {
        let src = language_file(
            &format!("def _generate_rules(ctx):\n    {body}\n"),
            "api = 0, generate_rules = _generate_rules",
        );
        let fx = Fixture::new(&[("lang.axl", &src)]);
        let spec = fx
            .load("lang.axl", &["lang"])
            .unwrap()
            .languages
            .remove(0)
            .spec;
        let err = generate(&spec, &GenerateRequest::default()).unwrap_err();
        assert_eq!(err.codes, codes, "{body}");
        assert!(err.message.contains("fail: went wrong"), "{}", err.message);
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
            r.flatten_attr("srcs")
            if r.keep and r.args == ["x"]:
                r.squash_into(f.rules[0])
    ctx.report("info", "fixed " + ctx.rel)

def _on_start(ctx):
    print("start " + str(ctx.config.flag))
"#;

fn fixing_spec(fx: &Fixture) -> crate::LanguageSpec {
    fx.load("lang.axl", &["lang"])
        .unwrap()
        .languages
        .remove(0)
        .spec
}

#[test]
fn fix_edits_come_back_in_call_order_and_lifecycle_callbacks_run() {
    let src = language_file(
        FIXING,
        r#"api = 0, directives = {"flag": generate.directive.bool()}, fix = _fix, on_start = _on_start"#,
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
                args: vec![AttrValue::String("x".into())],
                keep: true,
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
                FileEdit::SetAttr(
                    1,
                    s("tags"),
                    AttrValue::List(vec![AttrValue::String(s("fixed"))])
                ),
                FileEdit::DelAttr(1, s("old")),
                FileEdit::FlattenAttr(1, s("srcs")),
                FileEdit::Squash { src: 1, dst: 0 },
            ]
        );
        assert_eq!(
            out.messages,
            vec![Message::Report {
                severity: Severity::Info,
                message: s("fixed p"),
                path: None,
                codes: vec![],
                plain: false,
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
        assert!(
            w.lifecycle(&spec, Hook::OnFinish, &LifecycleRequest::default())
                .unwrap()
                .messages
                .is_empty()
        );
    });
}

#[test]
fn only_fix_may_edit_a_build_file() {
    let src = language_file(
        r#"
def _generate_rules(ctx):
    ctx.build_file.loads[0].delete()
"#,
        "api = 0, generate_rules = _generate_rules",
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
    assert!(
        err.message.contains("the load is read-only"),
        "{}",
        err.message
    );
}

/// A host whose index knows `indexed` and `mine` (the rule itself).
struct ChainHost;

impl Host for ChainHost {
    fn override_label(&self, _lang: &str, imp: &str, _: &str) -> Result<Option<String>, String> {
        Ok((imp == "over").then(|| "//over:ride".to_owned()))
    }

    fn find(&self, q: &FindQuery<'_>) -> Result<FindAnswer, crate::report::CodedFailure> {
        let found = match q.imp {
            "indexed" => vec![Found {
                label: "//ix:a".into(),
                embeds: vec![],
                self_import: false,
                lacks: None,
                lacks_in: vec![],
            }],
            "mine" => vec![Found {
                label: "//me:me".into(),
                embeds: vec![],
                self_import: true,
                lacks: None,
                lacks_in: vec![],
            }],
            _ => vec![],
        };
        Ok(FindAnswer {
            found,
            unresolved: vec![],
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
        return [generate.FindResult("//found:" + lang + "_" + ctx.config.flavor), generate.FindResult("//me:me")]
    return []

finder = generate.language(name = "finder", api = 0, directives = {"flavor": generate.directive.string()}, find = _find)
"#;

#[test]
fn the_default_chain_runs_skip_override_index_finders_and_fallback() {
    let src = language_file(CHAIN, "api = 0, skip = _skip, fallback = _fallback");
    let fx = Fixture::new(&[("lang.axl", &src)]);
    let mut langs = fx.load("lang.axl", &["lang", "finder"]).unwrap().languages;
    let finder = langs.pop().unwrap().spec;
    let spec = langs.pop().unwrap().spec;
    let imp = |imp: &str, multiple: bool| {
        AttrValue::Import(Box::new(Import {
            lang: "lang".into(),
            imp: imp.into(),
            optional: false,
            multiple,
            ancestor: false,
            src: None,
        }))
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
            data: crate::Data::default(),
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
load("@aspect//generate/resolve.axl", "resolution")

def _resolve(ctx, rule):
    rule.set_attr("deps", [generate.Import("lang", "indexed"), "//kept"])
    resolution.unresolved(ctx, generate.Import("lang", "gone", src = "a.x"), "error")
"#,
        "api = 0, resolve = _resolve",
    );
    let fx = Fixture::new(&[("lang.axl", &src)]);
    let spec = fx
        .load("lang.axl", &["lang"])
        .unwrap()
        .languages
        .remove(0)
        .spec;
    let request = RuleRequest {
        rel: "me".into(),
        label: "//me:me".into(),
        host: HostRef::new(ChainHost),
        ..Default::default()
    };
    let out = with_worker(|w| w.resolve(&spec, &request)).unwrap();
    let s = |v: &str| AttrValue::String(v.into());
    assert_eq!(
        out.attrs,
        vec![(
            "deps".into(),
            AttrValue::List(vec![s("//ix:a"), s("//kept")])
        )]
    );
    assert_eq!(
        out.messages,
        vec![Message::Report {
            severity: Severity::Error,
            message: "//me:me: no rule provides import \"gone\" of language lang".into(),
            path: Some("me/a.x".into()),
            codes: vec!["unresolved-import".into()],
            plain: false,
        }]
    );
}

/// A host whose index knows `a/cfg`, `cfg` and `sib` (a rule of `a/b`)
/// once each, and `two` twice;
/// `deferred` as a deferred provider does, one rule for an import of one
/// and two for an import of several, and `lost` as one whose import nothing
/// provides.
struct AncestorHost;

impl Host for AncestorHost {
    fn override_label(&self, _lang: &str, _imp: &str, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn find(&self, q: &FindQuery<'_>) -> Result<FindAnswer, crate::report::CodedFailure> {
        let found = |label: &str| Found {
            label: label.into(),
            embeds: vec![],
            self_import: false,
            lacks: None,
            lacks_in: vec![],
        };
        let found = match q.imp {
            "a/cfg" => vec![found("//a:cfg")],
            "cfg" => vec![found("//:cfg")],
            "sib" => vec![found("//a/b:sib")],
            "two" => vec![found("//x:one"), found("//x:two")],
            "deferred" if q.multiple => vec![found("//d:near"), found("//d:far")],
            "deferred" => vec![found("//d:near")],
            _ => vec![],
        };
        let unresolved = match q.imp {
            "lost" => vec!["deferred lost".to_owned()],
            _ => vec![],
        };
        Ok(FindAnswer { found, unresolved })
    }

    fn relative(&self, label: &str) -> Result<String, String> {
        Ok(label.replace("//a/b:", ":"))
    }

    fn is_self(&self, _label: &str) -> Result<bool, String> {
        Ok(false)
    }
}

/// Sets each of `attrs` on a rule in `a/b` to `resolve_value(ctx, value,
/// <kwargs>)`.
fn resolve_in_a_b(attrs: &str, kwargs: &str) -> Result<crate::ResolveOutput, crate::CallbackError> {
    let src = language_file(
        &format!(
            r#"
load("@aspect//generate/resolve.axl", "resolution")

def _resolve(ctx, rule):
    for key, value in {attrs}.items():
        rule.set_attr(key, resolution.resolve_value(ctx, value, {kwargs}))
"#
        ),
        "api = 0, resolve = _resolve",
    );
    let fx = Fixture::new(&[("lang.axl", &src)]);
    let spec = fx
        .load("lang.axl", &["lang"])
        .unwrap()
        .languages
        .remove(0)
        .spec;
    let request = RuleRequest {
        rel: "a/b".into(),
        label: "//a/b:me".into(),
        host: HostRef::new(AncestorHost),
        ..Default::default()
    };
    with_worker(|w| w.resolve(&spec, &request))
}

/// The host of a rule `me` in the non-ASCII package `naïve` of repository
/// `m`, whose index has `sib` beside it, written without the repository.
struct NonAsciiHost;

impl Host for NonAsciiHost {
    fn override_label(&self, _lang: &str, _imp: &str, _: &str) -> Result<Option<String>, String> {
        Ok(None)
    }

    fn find(&self, q: &FindQuery<'_>) -> Result<FindAnswer, crate::report::CodedFailure> {
        let found = match q.imp {
            "sib" => vec![Found {
                label: "//naïve:sib".into(),
                embeds: vec![],
                self_import: false,
                lacks: None,
                lacks_in: vec![],
            }],
            _ => vec![],
        };
        Ok(FindAnswer {
            found,
            unresolved: vec![],
        })
    }

    fn relative(&self, label: &str) -> Result<String, String> {
        Ok(label.replace("@m//naïve:", ":"))
    }

    fn is_self(&self, _label: &str) -> Result<bool, String> {
        Ok(false)
    }
}

#[test]
fn main_repo_reads_the_rules_own_label_whatever_its_characters() {
    let src = language_file(
        r#"
load("@aspect//generate/resolve.axl", "resolution")

def _resolve(ctx, rule):
    rule.set_attr("deps", resolution.resolve_value(ctx, [generate.Import("lang", "sib")], main_repo = True))
"#,
        "api = 0, resolve = _resolve",
    );
    let fx = Fixture::new(&[("lang.axl", &src)]);
    let spec = fx
        .load("lang.axl", &["lang"])
        .unwrap()
        .languages
        .remove(0)
        .spec;
    let request = RuleRequest {
        rel: "naïve".into(),
        label: "@m//naïve:me".into(),
        host: HostRef::new(NonAsciiHost),
        ..Default::default()
    };
    let out = with_worker(|w| w.resolve(&spec, &request)).unwrap();
    assert_eq!(
        out.attrs,
        vec![(
            "deps".into(),
            AttrValue::List(vec![AttrValue::String(":sib".into())])
        )]
    );
}

#[test]
fn ancestor_imports_resolve_to_the_nearest_candidate() {
    let out = resolve_in_a_b(
        r#"{"deps": [generate.Import("lang", "cfg", ancestor = True)], "one": generate.Import("lang", "two")}"#,
        "",
    )
    .unwrap();
    let s = |v: &str| AttrValue::String(v.into());
    assert_eq!(
        out.attrs,
        vec![
            ("deps".into(), AttrValue::List(vec![s("//a:cfg")])),
            ("one".into(), s("//x:one"))
        ]
    );
}

#[test]
fn the_index_step_asks_for_deferred_providers_as_the_import_and_reports_what_they_miss() {
    let out = resolve_in_a_b(
        r#"{
            "one": generate.Import("lang", "deferred"),
            "all": [generate.Import("lang", "deferred", multiple = True)],
            "lost": [generate.Import("lang", "lost")],
            "quiet": [generate.Import("lang", "lost", optional = True)],
        }"#,
        r#"unresolved = "warning", ambiguous = "error""#,
    )
    .unwrap();
    let s = |v: &str| AttrValue::String(v.into());
    assert_eq!(
        out.attrs,
        vec![
            ("one".into(), s("//d:near")),
            (
                "all".into(),
                AttrValue::List(vec![s("//d:near"), s("//d:far")])
            ),
            ("lost".into(), AttrValue::List(vec![])),
            ("quiet".into(), AttrValue::List(vec![])),
        ]
    );
    let warning = |message: &str| Message::Report {
        severity: Severity::Warning,
        message: message.into(),
        path: None,
        codes: vec!["unresolved-import".into()],
        plain: false,
    };
    assert_eq!(
        out.messages,
        vec![
            warning("deferred lost"),
            warning("//a/b:me: no rule provides import \"lost\" of language lang"),
        ]
    );
    let err = resolve_in_a_b(
        r#"{"lost": [generate.Import("lang", "lost")]}"#,
        r#"unresolved = "critical""#,
    )
    .unwrap_err();
    assert!(err.message.contains("deferred lost"), "{}", err.message);
    assert!(!err.message.contains("no rule provides"), "{}", err.message);
    assert_eq!(err.codes, ["unresolved-import"]);
}

#[test]
fn ambiguous_imports_are_reported_at_the_severity_asked_for() {
    let out = resolve_in_a_b(
        r#"{"deps": [generate.Import("lang", "two")], "one": generate.Import("lang", "two", multiple = True)}"#,
        r#"ambiguous = "error""#,
    )
    .unwrap();
    assert_eq!(
        out.attrs,
        vec![
            ("deps".into(), AttrValue::List(vec![])),
            ("one".into(), AttrValue::None)
        ]
    );
    let messages: Vec<&str> = out
        .messages
        .iter()
        .map(|m| match m {
            Message::Report { message, .. } => message.as_str(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        messages,
        vec![
            "//a/b:me: import \"two\" of language lang resolves to several rules: //x:one, //x:two";
            2
        ]
    );
}

#[test]
fn critical_imports_fail_the_callback() {
    let err = resolve_in_a_b(
        r#"{"deps": [generate.Import("lang", "gone")]}"#,
        r#"unresolved = "critical""#,
    )
    .unwrap_err();
    assert!(
        err.message
            .contains("no rule provides import \"gone\" of language lang"),
        "{}",
        err.message
    );
    assert_eq!(err.codes, ["unresolved-import"]);
    let err = resolve_in_a_b(
        r#"{"deps": [generate.Import("lang", "two")]}"#,
        r#"ambiguous = "critical""#,
    )
    .unwrap_err();
    assert!(
        err.message.contains("resolves to several rules"),
        "{}",
        err.message
    );
    assert_eq!(err.codes, ["ambiguous-import"]);
    let optional = resolve_in_a_b(
        r#"{"deps": [generate.Import("lang", "gone", optional = True)]}"#,
        r#"unresolved = "critical""#,
    );
    assert!(optional.is_ok());
}

#[test]
fn a_lists_labels_keep_their_order_or_are_sorted_once_each_after_its_other_values() {
    let attrs = r#"{"deps": [
        generate.Import("lang", "two", multiple = True),
        "@r//c",
        generate.Import("lang", "deferred", multiple = True),
        generate.Import("lang", "sib"),
        ":kept",
        generate.Import("lang", "cfg"),
        generate.Import("lang", "two", multiple = True),
    ], "one": generate.Import("lang", "cfg")}"#;
    let s = |v: &str| AttrValue::String(v.into());
    let deps = |kwargs: &str| {
        let out = resolve_in_a_b(attrs, kwargs).unwrap();
        assert_eq!(out.attrs[1], ("one".into(), s("//:cfg")));
        out.attrs[0].clone()
    };
    let list = |v: &[&str]| {
        (
            "deps".into(),
            AttrValue::List(v.iter().map(|l| s(l)).collect()),
        )
    };
    let resolved = list(&[
        "//x:one", "//x:two", "@r//c", "//d:near", "//d:far", ":sib", ":kept", "//:cfg", "//x:one",
        "//x:two",
    ]);
    assert_eq!(deps(""), resolved);
    assert_eq!(deps(r#"order = "resolved""#), resolved);
    assert_eq!(
        deps(r#"order = "sorted""#),
        list(&[
            "@r//c", ":kept", ":sib", "//:cfg", "//d:far", "//d:near", "//x:one", "//x:two"
        ])
    );
    let err = resolve_in_a_b(attrs, r#"order = "name""#).unwrap_err();
    assert!(
        err.message
            .contains("order = \"name\": want one of \"resolved\", \"sorted\""),
        "{}",
        err.message
    );
}
