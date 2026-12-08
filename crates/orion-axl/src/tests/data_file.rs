//! `generate.data_file`: where its path leads, what loading checks, that the file
//! is read only when a callback asks, from any thread, and that it is listed
//! among the extension files.

use super::{Fixture, language_file};
use crate::generate::{AttrValue, GenerateRequest, generate};

/// A language whose `generate_rules` emits one rule per entry of the JSON object in
/// `data/table.json` that names the directory: `{"rel": ["name", ...]}`.
const TABLE_LANGUAGE: &str = r#"
_TABLE = generate.data_file("./data/table.json")

def _generate_rules(ctx):
    for name in _TABLE.json().get(ctx.rel, []):
        ctx.targets.add("x_library", name, attrs = {"rel": ctx.rel})
"#;

fn table(json: &str, preamble: &str) -> Fixture {
    Fixture::new(&[
        (
            "lang.axl",
            &language_file(
                &format!("{preamble}\n{TABLE_LANGUAGE}"),
                "api = 0, kinds = [generate.kind(name = \"x_library\")], generate_rules = _generate_rules",
            ),
        ),
        ("data/table.json", json),
    ])
}

fn names(fx: &Fixture, rel: &str) -> Vec<String> {
    let spec = fx.load("lang.axl", &["lang"]).unwrap().languages[0]
        .spec
        .clone();
    let out = generate(
        &spec,
        &GenerateRequest {
            rel: rel.into(),
            ..Default::default()
        },
    )
    .unwrap();
    out.targets.into_iter().map(|t| t.name).collect()
}

#[test]
fn callbacks_read_the_decoded_file() {
    let fx = table(r#"{"a": ["one", "two"], "b": []}"#, "");
    assert_eq!(names(&fx, "a"), ["one", "two"]);
    assert!(names(&fx, "c").is_empty());
}

#[test]
fn the_file_is_listed_and_read_only_when_a_callback_asks() {
    for preamble in ["", "print(\"loading\")"] {
        let fx = table(r#"{"a": ["one"]}"#, preamble);
        let loaded = fx.load("lang.axl", &["lang"]).unwrap();
        assert!(
            loaded
                .files
                .contains(&fx.root().join("data").join("table.json")),
            "{:?}",
            loaded.files
        );
        std::fs::write(fx.root().join("data/table.json"), "not json").unwrap();
        let err = generate(
            &loaded.languages[0].spec,
            &GenerateRequest {
                rel: "a".into(),
                ..Default::default()
            },
        )
        .unwrap_err();
        assert!(err.message.contains("table.json"), "{}", err.message);
    }
}

#[test]
fn many_threads_share_one_decoding() {
    let fx = table(r#"{"a": ["one"]}"#, "");
    let spec = fx.load("lang.axl", &["lang"]).unwrap().languages[0]
        .spec
        .clone();
    let request = GenerateRequest {
        rel: "a".into(),
        ..Default::default()
    };
    let outs: Vec<_> = std::thread::scope(|s| {
        let threads: Vec<_> = (0..8)
            .map(|_| s.spawn(|| generate(&spec, &request).unwrap()))
            .collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    for out in outs {
        assert_eq!(out.targets[0].name, "one");
        assert_eq!(
            out.targets[0].attrs,
            [("rel".to_owned(), AttrValue::String("a".into()))]
        );
    }
}

#[test]
fn the_file_must_exist_inside_the_module_and_be_declared_when_loading() {
    let fx = Fixture::new(&[
        (
            "missing.axl",
            "load(\"@aspect//generate/api.axl\", \"generate\")\nT = generate.data_file(\"./none.json\")\n",
        ),
        (
            "escape.axl",
            "load(\"@aspect//generate/api.axl\", \"generate\")\nT = generate.data_file(\"../x.json\")\n",
        ),
        (
            "late.axl",
            &language_file(
                "def _generate_rules(ctx):\n    generate.data_file(\"x.json\")\n",
                "api = 0, generate_rules = _generate_rules",
            ),
        ),
        ("x.json", "{}"),
    ]);
    assert!(fx.load_err("missing.axl", &[]).contains("no file"));
    assert!(
        fx.load_err("escape.axl", &[])
            .contains("leaves the module root")
    );
    let spec = fx.load("late.axl", &["lang"]).unwrap().languages[0]
        .spec
        .clone();
    let err = generate(&spec, &GenerateRequest::default()).unwrap_err();
    assert!(
        err.message.contains("when an extension module loads"),
        "{}",
        err.message
    );
}
