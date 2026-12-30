//! The `generate` namespace's constructors and validation, the `api` check, and
//! the loader's rules for what an extension may load.

use super::{Fixture, diamond, language_file};
use crate::language::Hook;
use crate::values::{DirectiveSpec, DirectiveType, KindSpec, SelectMerge, SourceMatcher};

#[test]
fn a_full_language_round_trips_into_its_spec() {
    let src = language_file(
        "def _cb(ctx):\n    pass\n",
        r#"api = 0,
    kinds = [generate.kind(name = "go_library", loaded_from = "@rules_go//go:def.bzl",
        match_attrs = ["importpath"], non_empty = ["srcs"], mergeable = ["srcs"],
        resolve = ["deps"], substitute = ["embed"])],
    directives = {
        "go_prefix": generate.directive.string(gazelle_prefix = True),
        "go_search": generate.directive.list(args = 2, repeated = True),
        "go_naming_convention": generate.directive.enum(["import", "go_default_library"], default = "import"),
        "go_generate_proto": generate.directive.bool(default = True),
    },
    sources = {"go": generate.match.extensions(".go"), "mod": generate.match.files("go.mod"), "s": generate.match.globs("**/*.s", exclude = ["gen/**"])},
    extract = {"info": generate.extract.proto_file(filter = "*.proto"), "pkg": generate.extract.regex("^name: (.*)$", prefilter = "name")},
    configure = _cb, generate_rules = _cb, resolve = _cb, on_finish = _cb,"#,
    );
    let fx = Fixture::new(&[("lang.axl", &src)]);
    let ext = fx.load("lang.axl", &["lang"]).unwrap();
    let spec = &ext.languages[0].spec;
    assert_eq!(spec.name, "lang");
    assert_eq!(spec.api, 0);
    assert_eq!(
        spec.kinds,
        vec![KindSpec {
            name: "go_library".into(),
            loaded_from: Some("@rules_go//go:def.bzl".into()),
            workspace_repo: None,
            match_any: false,
            match_attrs: vec!["importpath".into()],
            non_empty: Some(vec!["srcs".into()]),
            mergeable: vec!["srcs".into()],
            resolve: vec!["deps".into()],
            substitute: vec!["embed".into()],
            select_merge: SelectMerge::Platforms,
            qualified_map_kind: false,
        }]
    );
    assert_eq!(
        spec.directives,
        vec![
            (
                "go_prefix".into(),
                DirectiveSpec {
                    ty: DirectiveType::String { default: None },
                    gazelle_prefix: true
                }
            ),
            (
                "go_search".into(),
                DirectiveSpec {
                    ty: DirectiveType::List {
                        args: Some(2),
                        repeated: true
                    },
                    gazelle_prefix: false
                }
            ),
            (
                "go_naming_convention".into(),
                DirectiveSpec {
                    ty: DirectiveType::Enum {
                        values: vec!["import".into(), "go_default_library".into()],
                        default: Some("import".into()),
                    },
                    gazelle_prefix: false
                }
            ),
            (
                "go_generate_proto".into(),
                DirectiveSpec {
                    ty: DirectiveType::Bool {
                        default: true,
                        true_values: None,
                    },
                    gazelle_prefix: false
                }
            ),
        ]
    );
    assert_eq!(
        spec.sources,
        vec![
            ("go".into(), SourceMatcher::Extensions(vec![".go".into()])),
            ("mod".into(), SourceMatcher::Files(vec!["go.mod".into()])),
            (
                "s".into(),
                SourceMatcher::Globs {
                    patterns: vec!["**/*.s".into()],
                    exclude: vec!["gen/**".into()],
                }
            ),
        ]
    );
    assert_eq!(
        spec.extract[0].1.spec,
        orion_extract::Spec {
            kind: "proto_file".into(),
            args: vec![],
            filter: Some("*.proto".into()),
            prefilter: None,
        }
    );
    assert_eq!(
        spec.extract[1].1.spec,
        orion_extract::Spec {
            kind: "regex".into(),
            args: vec!["^name: (.*)$".into()],
            filter: None,
            prefilter: Some("name".into()),
        }
    );
    assert_eq!(
        spec.hooks().collect::<Vec<_>>(),
        vec![
            Hook::Configure,
            Hook::GenerateRules,
            Hook::Resolve,
            Hook::OnFinish
        ]
    );
    assert!(spec.callback(Hook::Fix).is_none());
}

#[test]
fn source_groups_take_paths_and_lists_of_matchers() {
    let src = language_file(
        "",
        r#"api = 0,
    sources = {"cfg": [generate.match.paths("config.json", "sub/x.json"), generate.match.extensions(".cfg")]},
    directives = {
        "n": generate.directive.int(default = 3),
        "l": generate.directive.lines(default = ["a b"], gazelle_prefix = True),
        "b": generate.directive.bool(true_values = ["true"]),
    },
    extract = {"y": generate.extract.yaml_document(typed = True), "s": generate.extract.yaml_document()},"#,
    );
    let fx = Fixture::new(&[("lang.axl", &src)]);
    let ext = fx.load("lang.axl", &["lang"]).unwrap();
    let spec = &ext.languages[0].spec;
    let cfg = &spec.sources[0].1;
    assert_eq!(
        *cfg,
        SourceMatcher::Any(vec![
            SourceMatcher::Paths(vec!["config.json".into(), "sub/x.json".into()]),
            SourceMatcher::Extensions(vec![".cfg".into()]),
        ])
    );
    for (path, claimed) in [
        ("config.json", true),
        ("sub/x.json", true),
        ("sub/config.json", false),
        ("x.json", false),
        ("sub/deep/a.cfg", true),
    ] {
        assert_eq!(cfg.matches(path), claimed, "{path}");
    }
    let ty = |i: usize| spec.directives[i].1.ty.clone();
    assert_eq!(ty(0), DirectiveType::Int { default: Some(3) });
    assert_eq!(
        ty(1),
        DirectiveType::Lines {
            default: vec!["a b".into()]
        }
    );
    assert_eq!(
        ty(2),
        DirectiveType::Bool {
            default: false,
            true_values: Some(vec!["true".into()]),
        }
    );
    assert_eq!(spec.extract[0].1.spec.args, ["typed"]);
    assert_eq!(spec.extract[1].1.spec.args, ["strings"]);
}

#[test]
fn a_newer_api_is_refused_with_a_clear_message() {
    let fx = Fixture::new(&[("lang.axl", &language_file("", "api = 1"))]);
    let err = fx.load_err("lang.axl", &["lang"]);
    assert!(err.contains("needs generate language API 1"), "{err}");
    assert!(err.contains("Upgrade the Aspect CLI"), "{err}");
}

#[test]
fn constructors_refuse_invalid_arguments() {
    for (preamble, kwargs, want) in [
        (
            "",
            r#"api = 0, kinds = [generate.kind(name = "a"), generate.kind(name = "a")]"#,
            "kind `a` is declared twice",
        ),
        (
            "",
            r#"api = 0, kinds = [generate.kind(name = "a", loaded_from = "defs.bzl")]"#,
            "must be a label of a .bzl file",
        ),
        (
            "",
            r#"api = 0, kinds = [generate.kind(name = "a", workspace_repo = "x")]"#,
            "workspace_repo needs loaded_from",
        ),
        (
            "",
            r#"api = 0, kinds = [generate.kind(name = "a", loaded_from = "@m//:d.bzl", workspace_repo = "@x")]"#,
            "is not a repository name",
        ),
        (
            "",
            r#"api = 0, kinds = [generate.kind(name = "a", select_merge = "some")]"#,
            "select_merge \"some\" is neither \"platforms\" nor \"any\"",
        ),
        (
            "",
            r#"api = 0, directives = {"x": generate.directive.enum(["a"], default = "b")}"#,
            "is not one of",
        ),
        (
            "",
            r#"api = 0, directives = {"x": generate.directive.list(args = 0)}"#,
            "args must be at least 1",
        ),
        (
            "",
            r#"api = 0, directives = {"Bad": generate.directive.string()}"#,
            "directive \"Bad\"",
        ),
        (
            "",
            r#"api = 0, sources = {"go": generate.match.extensions("go")}"#,
            "must start with `.`",
        ),
        (
            "",
            r#"api = 0, sources = {"go": generate.match.extensions()}"#,
            "at least one argument",
        ),
        (
            "",
            r#"api = 0, sources = {"m": generate.match.files("a/go.mod")}"#,
            "must be a base name",
        ),
        (
            "",
            r#"api = 0, extract = {"q": generate.extract.regex("")}"#,
            "the query is empty",
        ),
        (
            "",
            r#"api = 0, extract = {"q": generate.extract.regex("(")}"#,
            "generate.extract.regex: regex parse error",
        ),
        (
            "",
            r#"api = 0, extract = {"q": generate.extract.json(".a")}"#,
            "generate.extract.json is not available in this Aspect CLI",
        ),
        (
            "",
            r#"api = 0, extract = {"q": generate.extract.ast("cobol", "(x)")}"#,
            "no grammar \"cobol\" in this Aspect CLI",
        ),
        (
            "",
            r#"api = 0, extract = {"q": generate.extract.ast(grammar = "go", query = "(nope)")}"#,
            "generate.extract.ast: query:",
        ),
        (
            "",
            r#"api = 0, extract = {"q": generate.extract.raw(filter = "[")}"#,
            "is not a valid glob",
        ),
        (
            "",
            r#"api = 0, sources = {"s": generate.match.globs("**/[")}"#,
            "generate.match.globs: \"**/[\" is not a valid glob",
        ),
        (
            "",
            r#"api = 0, sources = {"s": generate.match.globs("**", exclude = ["["])}"#,
            "generate.match.globs: \"[\" is not a valid glob",
        ),
        (
            "",
            r#"api = 0, sources = {"p": generate.match.paths("a/../b")}"#,
            "generate.match.paths: \"a/../b\" must be a path relative to the directory",
        ),
        (
            "",
            r#"api = 0, sources = {"p": generate.match.paths("/a")}"#,
            "generate.match.paths: \"/a\" must be a path relative to the directory",
        ),
        (
            "",
            r#"api = 0, sources = {"p": []}"#,
            "sources[\"p\"] is an empty list",
        ),
        (
            "",
            r#"api = 0, sources = {"p": [generate.match.files("a"), "b"]}"#,
            "sources[\"p\"] must be a generate.match value or a list of them, not string",
        ),
        (
            "",
            r#"api = 0, directives = {"b": generate.directive.bool(true_values = [])}"#,
            "generate.directive.bool: true_values is empty",
        ),
        (
            r#"_Q = generate.go_quote("x", unicode = "16.0.0")"#,
            "api = 0",
            "unknown Unicode version \"16.0.0\": use \"15.0.0\" or \"17.0.0\"",
        ),
        (
            "",
            r#"api = 0, generate_rules = "not a function""#,
            "generate_rules",
        ),
        ("", r#"api = 0, kinds = ["go_library"]"#, "kinds"),
    ] {
        let fx = Fixture::new(&[("lang.axl", &language_file(preamble, kwargs))]);
        let err = fx.load_err("lang.axl", &["lang"]);
        assert!(err.contains(want), "{kwargs}: {err}");
    }
}

/// A callback keyword `generate.language` does not take, such as `generate` for
/// `generate_rules`, fails the load naming it.
#[test]
fn an_unknown_callback_keyword_fails_naming_it() {
    let fx = Fixture::new(&[(
        "lang.axl",
        &language_file("def _cb(ctx):\n    pass", "api = 0, generate = _cb"),
    )]);
    let err = fx.load_err("lang.axl", &["lang"]);
    assert!(
        err.contains("Found `generate` extra named parameter(s) for call to language"),
        "{err}"
    );
}

#[test]
fn a_language_name_must_be_a_lower_case_identifier() {
    let src = "load(\"@aspect//generate/api.axl\", \"generate\")\nlang = generate.language(name = \"Go\", api = 0)\n";
    let fx = Fixture::new(&[("lang.axl", src)]);
    assert!(fx.load_err("lang.axl", &["lang"]).contains("lower-case"));
}

#[test]
fn records_expose_their_fields_and_compare_by_value() {
    let src = r#"load("@aspect//generate/api.axl", "generate")
i = generate.Import("go", "fmt", optional = True, src = "a.go")
ok = [
    i.lang == "go", i.imp == "fmt", i.optional, not i.multiple, i.src == "a.go",
    i == generate.Import("go", "fmt", optional = True, src = "a.go"),
    i != generate.Import("go", "os"),
    generate.Symbol("go", "x").imp == "x",
    generate.ImportSpec("go", "x") == generate.ImportSpec("go", "x"),
    generate.FindResult("//a:b", embeds = ["//a:c"]).embeds == ["//a:c"],
    type(generate.Indexed(imports = [generate.ImportSpec("go", "x")])) == "generate.Indexed",
    not generate.has("no_such_feature"),
]
if not all(ok):
    fail("unexpected: %s" % ok)
lang = generate.language(name = "lang", api = 0)
"#;
    let fx = Fixture::new(&[("lang.axl", src)]);
    fx.load("lang.axl", &["lang"]).unwrap();
}

#[test]
fn extensions_load_files_of_their_own_module_only() {
    let fx = Fixture::new(&[
        (
            "a/lang.axl",
            &language_file(
                "load(\"./helper.axl\", \"X\")\nload(\"b/other.axl\", \"Y\")\nload(\"../b/other.axl\", Z = \"Y\")",
                "api = 0",
            ),
        ),
        ("a/helper.axl", "X = 1\n"),
        ("b/other.axl", "Y = 2\n"),
        ("std.axl", "load(\"@std//time.axl\", \"time\")\n"),
        ("task.axl", "load(\"@aspect//bazel.axl\", \"x\")\n"),
        ("dep.axl", "load(\"@dep//x.axl\", \"x\")\n"),
        ("escape.axl", "load(\"../outside.axl\", \"x\")\n"),
        (
            "noapi.axl",
            "lang = generate.language(name = \"lang\", api = 0)\n",
        ),
    ]);
    fx.load("a/lang.axl", &["lang"]).unwrap();
    let only =
        "a generate language can load only `@aspect//generate/...` and its own module's files; ";
    assert!(
        fx.load_err("std.axl", &[])
            .contains(&format!("{only}`@std//time.axl` is task code"))
    );
    assert!(
        fx.load_err("task.axl", &[])
            .contains(&format!("{only}`@aspect//bazel.axl` is task code"))
    );
    assert!(
        fx.load_err("dep.axl", &[])
            .contains(&format!("{only}`@dep//x.axl` is a file of module `dep`"))
    );
    assert!(
        fx.load_err("escape.axl", &[])
            .contains("leaves the module root")
    );
    assert!(
        fx.load_err("noapi.axl", &["lang"])
            .contains("Variable `generate` not found")
    );
}

#[test]
fn bzl_files_of_the_module_load_as_axl() {
    let fx = Fixture::new(&[
        (
            "a/lang.axl",
            &language_file(
                "load(\"./consts.bzl\", \"NAMES\")\nload(\"b/more.bzl\", \"twice\")\nN = twice(len(NAMES))",
                "api = 0",
            ),
        ),
        (
            "a/consts.bzl",
            "load(\"../b/more.bzl\", \"twice\")\nNAMES = [\"a\", \"b\"] * twice(1)\n",
        ),
        ("b/more.bzl", "def twice(n):\n    return n * 2\n"),
    ]);
    let ext = fx.load("a/lang.axl", &["lang"]).unwrap();
    assert!(ext.files.iter().any(|f| f.ends_with("a/consts.bzl")));
    assert!(ext.files.iter().any(|f| f.ends_with("b/more.bzl")));
}

/// A `.bzl` file is loaded by a label of the module's repository too, as
/// Bazel loads it: `//pkg:x.bzl` when the module's root is the repository's,
/// `:x.bzl` from the loading file's package, from a `.axl` file or another
/// `.bzl` file. A label of another repository, of the repository from a
/// module that is not its root, and of a `.axl` file fail, saying why.
#[test]
fn bzl_files_load_by_label_of_their_repository() {
    let lang = language_file(
        "load(\"./consts.bzl\", \"NAMES\")\nN = len(NAMES)",
        "api = 0",
    );
    let consts = |load: &str| format!("load(\"{load}\", \"twice\")\nNAMES = [\"a\"] * twice(1)\n");
    let more = "def twice(n):\n    return n * 2\n";
    for load in ["//b:more.bzl", "//b:sub/more.bzl", ":c/more.bzl"] {
        let fx = Fixture::new(&[
            ("a/lang.axl", &lang),
            ("a/consts.bzl", &consts(load)),
            ("b/more.bzl", more),
            ("b/sub/more.bzl", more),
            ("a/c/more.bzl", more),
        ]);
        let err = fx.load_err("a/lang.axl", &["lang"]);
        let want = if load.starts_with("//") {
            "is not the repository's root"
        } else {
            "no directory from there up to the module root holds a BUILD"
        };
        assert!(err.contains(want), "{load}: {err}");
        std::fs::write(fx.root().join("MODULE.bazel"), "").unwrap();
        std::fs::write(fx.root().join("a/BUILD.bazel"), "").unwrap();
        let ext = fx.load("a/lang.axl", &["lang"]).unwrap();
        let file = match load {
            "//b:more.bzl" => "b/more.bzl",
            "//b:sub/more.bzl" => "b/sub/more.bzl",
            _ => "a/c/more.bzl",
        };
        assert!(ext.files.iter().any(|f| f.ends_with(file)), "{load}");
    }
    for (load, want) in [
        (
            "@other//b:more.bzl",
            "names a file of another Bazel repository",
        ),
        ("@//b:more.bzl", "names a file of another Bazel repository"),
        (
            "//b/more.bzl",
            "names no file; write the label as `//pkg:x.bzl`",
        ),
    ] {
        let fx = Fixture::new(&[
            ("WORKSPACE", ""),
            ("a/lang.axl", &lang),
            ("a/consts.bzl", &consts(load)),
        ]);
        let err = fx.load_err("a/lang.axl", &["lang"]);
        assert!(err.contains(want), "{load}: {err}");
    }
    let fx = Fixture::new(&[
        ("WORKSPACE", ""),
        (
            "lang.axl",
            &language_file("load(\"//b:more.bzl\", \"twice\")", "api = 0"),
        ),
        (
            "axl.axl",
            &language_file("load(\"//b:more.axl\", \"twice\")", "api = 0"),
        ),
        ("b/more.bzl", more),
        ("b/more.axl", more),
    ]);
    fx.load("lang.axl", &["lang"]).unwrap();
    assert!(
        fx.load_err("axl.axl", &["lang"])
            .contains("load path \"//b:more.axl\" is a Bazel label")
    );
    for (load, want) in [
        ("//b:more.axl", "names no .bzl file"),
        (":more.axl", "names no .bzl file"),
        ("//b:data.txt", "names no .bzl file"),
        ("@std//x.axl", "is task code"),
    ] {
        let fx = Fixture::new(&[
            ("WORKSPACE", ""),
            ("BUILD.bazel", ""),
            ("lang.axl", &lang),
            ("consts.bzl", &consts(load)),
            ("more.axl", more),
            ("b/more.axl", more),
            ("b/data.txt", "twice = 1\n"),
        ]);
        let err = fx.load_err("lang.axl", &["lang"]);
        assert!(err.contains(want), "{load}: {err}");
    }
}

/// In a `.bzl` file, a Bazel global AXL lacks is a stand-in that fails only
/// when called, directly or through an attribute, naming the file, line and
/// global; a file whose macros use them loads for its constants.
#[test]
fn bzl_files_fail_only_where_they_call_a_bazel_global() {
    let defs = "NAMES = [\"a\"]\nGLOB = native.glob\n\ndef lib(name):\n    native.cc_library(name = name)\n\ndef info():\n    return provider()\n";
    let fx = Fixture::new(&[
        (
            "lang.axl",
            &language_file("load(\"./defs.bzl\", \"NAMES\")\nN = len(NAMES)", "api = 0"),
        ),
        ("defs.bzl", defs),
        (
            "calls.axl",
            &language_file("load(\"./defs.bzl\", \"lib\")\nX = lib(\"x\")", "api = 0"),
        ),
        (
            "module.axl",
            &language_file("load(\"./module.bzl\", \"I\")", "api = 0"),
        ),
        ("module.bzl", "I = provider()\n"),
        (
            "attr.axl",
            &language_file(
                "load(\"./defs.bzl\", \"GLOB\")\nX = GLOB([\"*\"])",
                "api = 0",
            ),
        ),
        ("other.axl", "load(\"./other.txt\", \"x\")\n"),
    ]);
    fx.load("lang.axl", &["lang"]).unwrap();
    let err = fx.load_err("calls.axl", &["lang"]);
    assert!(
        err.contains("defs.bzl:5:5: `native.cc_library` is one of Bazel's globals"),
        "{err}"
    );
    assert!(
        err.contains("evaluated as AXL, without Bazel's globals"),
        "{err}"
    );
    let err = fx.load_err("module.axl", &["lang"]);
    assert!(err.contains("module.bzl:1:5: `provider`"), "{err}");
    let err = fx.load_err("attr.axl", &["lang"]);
    assert!(
        err.contains("`native.glob` is one of Bazel's globals"),
        "{err}"
    );
    assert!(
        fx.load_err("other.axl", &[])
            .contains("must name a .axl or .bzl file")
    );
}

#[test]
fn load_cycles_are_reported() {
    let fx = Fixture::new(&[
        ("a.axl", "load(\"./b.axl\", \"B\")\nA = 1\n"),
        ("b.axl", "load(\"./a.axl\", \"A\")\nB = 1\n"),
    ]);
    assert!(fx.load_err("a.axl", &[]).contains("load cycle"));
}

#[test]
fn exported_symbols_must_be_public_languages_with_distinct_names() {
    let fx = Fixture::new(&[(
        "lang.axl",
        &language_file(
            "_private = 1\nnot_a_language = 2\nother = generate.language(name = \"lang\", api = 0)",
            "api = 0",
        ),
    )]);
    assert!(
        fx.load_err("lang.axl", &["missing"])
            .contains("no public `missing`")
    );
    assert!(
        fx.load_err("lang.axl", &["_private"])
            .contains("no public `_private`")
    );
    assert!(
        fx.load_err("lang.axl", &["not_a_language"])
            .contains("expected a generate.language")
    );
    assert!(
        fx.load_err("lang.axl", &["lang", "other"])
            .contains("two generate languages are named `lang`")
    );
}

#[test]
fn module_prints_are_collected() {
    let fx = Fixture::new(&[("lang.axl", &language_file("print(\"hello\")", "api = 0"))]);
    assert_eq!(
        fx.load("lang.axl", &["lang"]).unwrap().prints,
        vec!["hello"]
    );
}

#[test]
fn a_diamond_of_loads_evaluates_each_file_once() {
    let fx = diamond(false);
    let loaded = fx.load("lang.axl", &["lang"]).unwrap();
    let names: Vec<&str> = loaded.languages[0]
        .spec
        .directives
        .iter()
        .map(|(n, _)| n.as_str())
        .collect();
    assert_eq!(names, ["d1", "d2", "d3"]);
    let files: Vec<String> = loaded
        .files
        .iter()
        .map(|f| f.strip_prefix(fx.root()).unwrap().display().to_string())
        .collect();
    assert_eq!(files, ["base.axl", "l.axl", "lang.axl", "r.axl"]);
}

#[test]
fn module_prints_keep_load_order() {
    assert_eq!(
        diamond(true).load("lang.axl", &["lang"]).unwrap().prints,
        vec!["base", "l", "r", "lang"]
    );
}
