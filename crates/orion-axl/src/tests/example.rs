//! The toy extension under `orion/extensions/example`, loaded and generating
//! once through the worker calling convention.

use super::Fixture;
use crate::generate::{AttrValue, GenerateRequest, Target, generate};
use crate::values::{Import, Symbol};

/// The extension's files, embedded so the test needs no source tree.
const FILES: &[(&str, &str)] = &[
    (
        "MODULE.aspect",
        include_str!("../../../../orion/extensions/example/MODULE.aspect"),
    ),
    (
        "example.axl",
        include_str!("../../../../orion/extensions/example/example.axl"),
    ),
    (
        "naming.axl",
        include_str!("../../../../orion/extensions/example/naming.axl"),
    ),
];

fn strings(items: &[&str]) -> AttrValue {
    AttrValue::List(
        items
            .iter()
            .map(|s| AttrValue::String(s.to_string()))
            .collect(),
    )
}

#[test]
fn the_example_extension_declares_its_language() {
    let fx = Fixture::new(FILES);
    let ext = fx.load("example.axl", &["example"]).unwrap();
    let spec = &ext.languages[0].spec;
    assert_eq!(spec.name, "example");
    assert_eq!(
        spec.kinds
            .iter()
            .map(|k| k.name.as_str())
            .collect::<Vec<_>>(),
        vec!["example_library", "example_test"]
    );
    assert_eq!(
        spec.directives
            .iter()
            .map(|(n, _)| n.as_str())
            .collect::<Vec<_>>(),
        vec!["example_visibility", "example_tests"]
    );
}

#[test]
fn the_example_extension_generates_from_a_fake_ctx() {
    let fx = Fixture::new(FILES);
    let ext = fx.load("example.axl", &["example"]).unwrap();
    let out = generate(
        &ext.languages[0].spec,
        &GenerateRequest {
            rel: "lib/strings".into(),
            sources: vec![(
                "ex".into(),
                vec!["b.ex".into(), "a.ex".into(), "a_test.ex".into()],
            )],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        out.targets,
        vec![
            Target {
                kind: "example_library".into(),
                name: "strings".into(),
                attrs: vec![
                    ("srcs".into(), strings(&["a.ex", "b.ex"])),
                    ("visibility".into(), strings(&["//visibility:public"])),
                ],
                provides: vec![Symbol {
                    lang: "example".into(),
                    imp: "lib/strings".into(),
                    file: None,
                }],
                insert_at: None,
                change_kind: false,
                lacks: vec![],
                map_kind_key: None,
                private: Vec::new().into(),
            },
            Target {
                kind: "example_test".into(),
                name: "strings_test".into(),
                attrs: vec![
                    ("srcs".into(), strings(&["a_test.ex"])),
                    (
                        "deps".into(),
                        AttrValue::List(vec![AttrValue::Import(Box::new(Import {
                            lang: "example".into(),
                            imp: "lib/strings".into(),
                            optional: false,
                            multiple: false,
                            ancestor: false,
                            src: None,
                        }))])
                    ),
                ],
                provides: vec![],
                insert_at: None,
                change_kind: false,
                lacks: vec![],
                map_kind_key: None,
                private: Vec::new().into(),
            },
        ]
    );
}

#[test]
fn a_directory_without_sources_generates_nothing() {
    let fx = Fixture::new(FILES);
    let ext = fx.load("example.axl", &["example"]).unwrap();
    let out = generate(
        &ext.languages[0].spec,
        &GenerateRequest {
            rel: String::new(),
            sources: vec![],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(out.targets.is_empty());
}
