//! The ctx surfaces that come from the core: extraction results on sources,
//! private data and `ctx.other_gen`, BUILD file loads, and the host-backed
//! methods (`ctx.apparent_name`, `ctx.match`, `ctx.override`, `ctx.find`,
//! `ctx.relative`).

use std::collections::BTreeMap;
use std::sync::Arc;

use super::{Fixture, language_file};
use crate::generate::{AttrValue, GenerateRequest, generate, with_worker};
use crate::hooks::{ConfigureRequest, RuleRequest};
use crate::host::{Found, Host, HostRef};
use crate::view::{BuildFileView, LoadView, RuleView};

fn s(v: &str) -> AttrValue {
    AttrValue::String(v.into())
}

struct TestHost;

impl Host for TestHost {
    fn apparent_name(&self, module: &str) -> String {
        if module == "rules_go" { "io_bazel_rules_go".into() } else { String::new() }
    }

    fn match_rule(&self, kind: &str, name: &str, attrs: &[(String, AttrValue)]) -> Result<Option<usize>, String> {
        let srcs = attrs.iter().find(|(k, _)| k == "srcs").map(|(_, v)| v.clone());
        Ok((kind == "lib" && (name == "old" || srcs == Some(AttrValue::List(vec![s("a.x")])))).then_some(0))
    }

    fn override_label(&self, lang: &str, imp: &str) -> Result<Option<String>, String> {
        Ok((lang == "x" && imp == "o").then(|| "//over:ride".to_owned()))
    }

    fn find(&self, _lang: &str, imp: &str) -> Result<Vec<Found>, String> {
        Ok(vec![Found {
            label: format!("//found:{imp}"),
            embeds: vec![],
            self_import: imp == "me",
        }])
    }

    fn relative(&self, label: &str) -> Result<String, String> {
        Ok(label.replace("//found", ""))
    }
}

const LANG: &str = r#"
def _configure(ctx):
    ctx.data["fix"] = ctx.should_fix
    ctx.data["go"] = ctx.apparent_name("rules_go")
    ctx.data["loads"] = [l.name + ":" + ",".join(l.symbols) for l in ctx.build_file.loads]

def _generate(ctx):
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
        rule.private("tag"),
        ctx.label,
    ])
"#;

const KWARGS: &str = r#"api = 0,
    kinds = [orion.kind(name = "lib", resolve = ["deps"])],
    sources = {"x": orion.match.extensions(".x")},
    extract = {"info": orion.extract.proto_file()},
    configure = _configure, generate = _generate, resolve = _resolve"#;

fn spec() -> crate::LanguageSpec {
    let fx = Fixture::new(&[("lang.axl", &language_file(LANG, KWARGS))]);
    fx.load("lang.axl", &["lang"]).unwrap().languages[0].spec.clone()
}

fn info(package: &str) -> Arc<orion_extract::Value> {
    Arc::new(orion_extract::Value::record([("package", orion_extract::Value::String(package.into()))]))
}

#[test]
fn generate_reads_extraction_other_rules_and_the_host() {
    let spec = spec();
    let mut extracted = BTreeMap::new();
    extracted.insert("a.x".to_owned(), Arc::new(vec![("info".to_owned(), Some(info("p.q")))]));
    let other = Arc::new(RuleView {
        kind: "proto_library".into(),
        name: "p_proto".into(),
        private: vec![("tag".into(), s("theirs"))],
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
            extracted,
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
            ("others".into(), AttrValue::List(vec![s("proto_library:p_proto:theirs")])),
        ]
    );
    assert_eq!(
        t.private,
        vec![
            ("tag".into(), s("mine")),
            (
                "nested".into(),
                AttrValue::Dict(vec![("a".into(), AttrValue::List(vec![AttrValue::Int(1), AttrValue::Bool(true)]))])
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
                        }],
                        ..Default::default()
                    })),
                    host: HostRef::new(TestHost),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(
            out.data,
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
                        private: vec![("tag".into(), s("mine"))],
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
                AttrValue::List(vec![s("//over:ride"), s(":dep"), s("True"), s("mine"), s("//pkg:new")])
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
    assert!(err.message.contains("ctx.find is available only in resolve"), "{}", err.message);
}
