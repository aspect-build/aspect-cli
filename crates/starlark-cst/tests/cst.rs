//! Parsing, comment attachment, printing in both styles, traversal and edits.

use starlark_cst::*;

fn print(src: &str, style: Style) -> String {
    print_file(&parse("test", src).unwrap(), &PrintOptions::new(style))
}

#[test]
fn attaches_comments_where_buildtools_does() {
    let src = "# file header\n\n# before call\nfoo(\n    a = 1,  # suffix of a\n    # before b\n    b = 2,\n    # before the closing paren\n)\n# after call\n";
    let f = parse("BUILD", src).unwrap();
    assert_eq!(f.stmts.len(), 2);
    assert!(matches!(f.stmts[0], Expr::CommentBlock(_)));
    let call = f.stmts[1].as_call().unwrap();
    assert_eq!(call.comments.before[0].token, "# before call");
    assert_eq!(call.comments.after[0].token, "# after call");
    assert_eq!(call.list[0].comments().suffix[0].token, "# suffix of a");
    assert_eq!(call.list[1].comments().before[0].token, "# before b");
    assert_eq!(
        call.end.comments.before[0].token,
        "# before the closing paren"
    );
    assert_eq!(print(src, Style::Default), src);
}

#[test]
fn styles_differ_in_sequence_layout() {
    let src = "foo(name = \"x\", srcs = [\"a\", \"b\"])\n";
    assert_eq!(print(src, Style::Default), src);
    assert_eq!(
        print(src, Style::Declarative),
        "foo(\n    name = \"x\",\n    srcs = [\n        \"a\",\n        \"b\",\n    ],\n)\n"
    );
}

/// Print rules that keep every pair of statements together and print every
/// call compactly.
struct Together;

impl PrintRules for Together {
    fn keep_together(&self, _: &Expr, _: &Expr) -> bool {
        true
    }
    fn call_compact(&self, _: &CallExpr) -> Option<bool> {
        Some(true)
    }
}

#[test]
fn print_rules_control_blank_lines_and_compact_calls() {
    let src = "a()\nb(\n    1,\n    2,\n)\n";
    let f = parse("BUILD", src).unwrap();
    let mut opts = PrintOptions::new(Style::Declarative);
    assert_eq!(print_file(&f, &opts), "a()\n\nb(\n    1,\n    2,\n)\n");
    opts.rules = Some(&Together);
    assert_eq!(print_file(&f, &opts), "a()\nb(1, 2)\n");
}

#[test]
fn parses_typed_parameters_and_return_types() {
    let src =
        "def f(a: str, *args: int, b: list[str] = [], **kwargs: dict) -> bool:\n    return True\n";
    let f = parse("x.axl", src).unwrap();
    let Expr::Def(def) = &f.stmts[0] else {
        panic!()
    };
    assert_eq!(def.params.len(), 4);
    assert!(matches!(def.params[0], Expr::TypedIdent(_)));
    assert!(def.type_.is_some());
    assert_eq!(print(src, Style::Default), src);
}

#[test]
fn reports_syntax_errors() {
    let e = parse("BUILD", "foo(\n").unwrap_err();
    assert_eq!(e.filename, "BUILD");
    assert!(parse("BUILD", "x = = 1\n").is_err());
    assert!(parse("BUILD", "if x:\n  a\n b\n").is_err());
}

#[test]
fn walks_in_preorder_with_ancestors() {
    let f = parse("BUILD", "foo(a = [1, 2])\n").unwrap();
    let mut seen = Vec::new();
    walk(&f.stmts[0], &mut Vec::new(), &mut |x, stk| {
        seen.push((stk.len(), print_expr(x, &PrintOptions::new(Style::Default))));
        true
    });
    let depths: Vec<usize> = seen.iter().map(|s| s.0).collect();
    assert_eq!(depths, vec![0, 1, 1, 2, 2, 3, 3]);
    assert_eq!(seen[4].1, "[1, 2]");
}

#[test]
fn edits_calls_lists_and_comments() {
    let mut f = parse(
        "BUILD",
        "go_library(\n    name = \"x\",\n    srcs = [\"a.go\"],  # keep\n)\n",
    )
    .unwrap();
    let call = f.calls_mut().next().unwrap();
    assert_eq!(call.function_name().as_deref(), Some("go_library"));
    call.kwarg_mut("srcs")
        .unwrap()
        .as_list_mut()
        .unwrap()
        .add_string("b.go");
    call.set_kwarg("visibility", Expr::string_list(["//visibility:public"]));
    assert!(call.remove_kwarg("missing").is_none());
    call.comments.add_before("# generated");
    f.insert_stmt(
        0,
        Expr::call(
            "package",
            vec![Expr::kwarg(
                "default_visibility",
                Expr::string_list(["//x"]),
            )],
        ),
    );
    let out = print_file(&f, &PrintOptions::new(Style::Declarative));
    assert_eq!(
        out,
        "package(default_visibility = [\"//x\"])\n\n# generated\ngo_library(\n    name = \"x\",\n    srcs = [\n        \"a.go\",\n        \"b.go\",\n    ],  # keep\n    visibility = [\"//visibility:public\"],\n)\n"
    );
}

fn print_at(src: &str, style: Style, features: impl Into<Features>) -> String {
    let features = features.into();
    let mut opts = PrintOptions::new(style);
    opts.features = features;
    print_file(&parse_with("test.bzl", src, features).unwrap(), &opts)
}

/// buildtools eaa4d125's `TestParseError`, plus the type syntax 2eb4fcc rejects.
#[test]
fn eaa4_reports_type_syntax_errors() {
    let eaa4 = |src| parse_with("test", src, Buildtools::AtEaa4d125);
    for (src, want) in [
        ("x: dict[str, int,]", "test:1:19: syntax error near ]"),
        ("x: str, int", "test:1:8: syntax error near ,"),
        ("x: str,", "test:1:8: syntax error near ,"),
        (
            "def f():\n  type T = int\n",
            "test:2:3: syntax error: type alias not at top level",
        ),
        ("tpye MyInt = int\n", "test:1:11: syntax error near MyInt"),
        ("foo bar\n", "test:1:8: syntax error near bar"),
    ] {
        assert_eq!(eaa4(src).unwrap_err().to_string(), want, "{src:?}");
    }
    for src in [
        "x: int = 1\n",
        "type T = int\n",
        "def f[T](x: T) -> T:\n    pass\n",
        "x: tuple[int, ...]\n",
    ] {
        assert!(eaa4(src).is_ok(), "{src:?}");
        assert!(parse("test", src).is_err(), "{src:?}");
    }
}

/// The trees of buildtools eaa4d125's `parseTests` for type syntax.
#[test]
fn eaa4_parses_type_aliases_and_applications() {
    let f = parse_with(
        "test",
        "type OptionalDict[T, U] = dict[T, U] | None",
        Buildtools::AtEaa4d125,
    )
    .unwrap();
    let Expr::TypeAlias(alias) = &f.stmts[0] else {
        panic!("{:?}", f.stmts[0]);
    };
    assert_eq!(alias.type_pos.byte, 0);
    assert_eq!(alias.name.as_ident(), Some("OptionalDict"));
    let Some(Expr::List(params)) = &alias.type_params else {
        panic!()
    };
    assert_eq!((params.start.byte, params.end.pos.byte), (17, 22));
    assert_eq!(alias.equal_pos.byte, 24);
    let Expr::Binary(union) = &alias.type_ else {
        panic!()
    };
    assert_eq!((union.op.as_str(), union.op_start.byte), ("|", 37));
    let Expr::TypeApp(app) = &union.x else {
        panic!()
    };
    assert_eq!(app.type_.as_ident(), Some("dict"));
    assert_eq!((app.args_start.byte, app.end.pos.byte), (30, 35));
    assert_eq!(app.args.len(), 2);
    assert!(app.force_compact);

    let f = parse_with(
        "test",
        "type T = typing.Sequence[int]",
        Buildtools::AtEaa4d125,
    )
    .unwrap();
    let Expr::TypeAlias(alias) = &f.stmts[0] else {
        panic!()
    };
    let Expr::TypeApp(app) = &alias.type_ else {
        panic!()
    };
    assert!(matches!(&app.type_, Expr::Dot(d) if d.name == "Sequence"));
    assert!(!app.force_compact);
}

/// buildtools eaa4d125's `TestPrintTypeExprForceMultiLine`: type expressions keep
/// their layout.
#[test]
fn eaa4_prints_type_expressions_as_written() {
    for src in [
        "type T = list[\n    int,\n    str\n]\n",
        "x: list[\n    # comment 1\n    int,\n    # comment 2\n    str\n    # comment 3\n] = [123, \"four\"]\n",
        "type T = Callable[[\n    int,\n    str,\n], int]\n",
        "type NumericResult = struct[{\n    \"name\": str,\n    \"data\": Sequence[_Numeric] | None,\n}, ...]\n",
        "type T = struct[\n    {\n        \"a\": int,\n        \"b\": str,\n    },\n    ...\n]\n",
        "type T = typing.Sequence\n",
        "type T = typing.Sequence[int]\n",
        "type T = a.b.c.D[int, str]\n",
        "type T = typing.Mapping[str, typing.Sequence[int]]\n",
    ] {
        assert_eq!(print_at(src, Style::Default, Buildtools::AtEaa4d125), src);
    }
}

/// The comment placements that changed at eaa4d125 (buildtools testdata 056 and
/// 078): before the `)` of a `def` header, after its `:`, and after a one-line
/// block.
#[test]
fn eaa4_moves_def_header_and_block_comments() {
    let header = "def f(\n        a,\n        b):  # c\n    pass\n";
    assert_eq!(
        print_at(header, Style::Default, Buildtools::At2eb4fcc),
        header
    );
    let f = parse_with("test", header, Buildtools::AtEaa4d125).unwrap();
    let Expr::Def(def) = &f.stmts[0] else {
        panic!()
    };
    assert_eq!(def.colon.as_ref().unwrap().comments.suffix[0].token, "# c");
    assert_eq!(
        print_at(header, Style::Default, Buildtools::AtEaa4d125),
        header
    );
    let src = "def f(\n        a,\n        b\n        # before\n        ):\n    pass\n";
    assert_eq!(
        print_at(src, Style::Default, Buildtools::AtEaa4d125),
        "def f(\n        a,\n        b\n        # before\n):\n    pass\n"
    );
    assert_eq!(
        print_at(src, Style::Default, Buildtools::At2eb4fcc),
        "def f(\n        a,\n        b):\n    # before\n    pass\n"
    );
    let src = "def f(): pass\n# after\n\nx = 1\n";
    let f = parse_with("test", src, Buildtools::AtEaa4d125).unwrap();
    assert!(matches!(f.stmts[1], Expr::CommentBlock(_)));
    let f = parse("test", src).unwrap();
    assert_eq!(f.stmts[0].comments().after[0].token, "# after");
}

#[test]
fn eaa4_walks_type_annotations() {
    let src = "def f(a: list[int]) -> str:\n    pass\n";
    let count = |buildtools| {
        let f = parse_with("test", src, buildtools).unwrap();
        let mut kinds = Vec::new();
        walk_with(&f.stmts[0], buildtools, &mut Vec::new(), &mut |x, _| {
            kinds.push(x.kind_name());
            true
        });
        kinds
    };
    assert_eq!(
        count(Buildtools::At2eb4fcc),
        ["Def", "TypedIdent", "Branch"]
    );
    assert_eq!(
        count(Buildtools::AtEaa4d125),
        [
            "Def",
            "TypedIdent",
            "TypeApp",
            "Ident",
            "Ident",
            "Ident",
            "Branch"
        ]
    );
}

#[test]
fn load_symbols_keep_their_bytes() {
    let f = parse("BUILD", "load(\"//:a.bzl\", \"a\\377\", b = \"c\\376\")\n").unwrap();
    let Expr::Load(load) = &f.stmts[0] else {
        panic!()
    };
    assert_eq!(load.from[0].name, b"a\xff");
    assert_eq!(load.to[0].name, b"a\xff");
    assert_eq!(load.from[1].name, b"c\xfe");
    assert_eq!(load.to[1].as_str(), Some("b"));
    assert_eq!(
        print_file(&f, &PrintOptions::new(Style::Default)),
        "load(\"//:a.bzl\", \"a\\377\", b = \"c\\376\")\n"
    );
}

/// Every feature: buildifier v10.2.0's parser and printer.
fn v10() -> Features {
    Feature::ALL.into_iter().collect()
}

/// buildtools v10.2.0's `parseTests` and `TestParseError` for `cast`,
/// `isinstance` and `...` as a value.
#[test]
fn cast_isinstance_and_ellipsis_values_parse() {
    for src in [
        "cast(value, struct[{\"name\": str}, ...])\n",
        "isinstance(struct[{\"name\": str}, ...], value)\n",
        "provider_field(Callable[..., bool], default = lambda x: False)\n",
        "x = ...\n",
    ] {
        assert!(parse_with("test", src, v10()).is_ok(), "{src:?}");
        assert_eq!(print_at(src, Style::Default, v10()), src);
    }
    for (src, want) in [
        ("cast(foo(bar), type)", "test:1:10: syntax error near ("),
        (
            "isinstance(type, foo(bar))",
            "test:1:22: syntax error near (",
        ),
    ] {
        let err = parse_with("test", src, v10()).unwrap_err().to_string();
        assert_eq!(err, want, "{src:?}");
    }
    // Without the feature, `cast` and `isinstance` are plain names.
    let eaa4 = Buildtools::AtEaa4d125.features();
    assert!(parse_with("test", "cast(foo(bar), type)\ncast = 1\n", eaa4).is_ok());
    assert!(parse_with("test", "cast = 1\n", v10()).is_err());
    assert!(parse_with("test", "x = ...\n", eaa4).is_err());
}

/// buildtools v10.2.0's `TestPrintDefParameterAndHeaderComments`: a comment on
/// the final parameter stays on it, and one after the header's `:` stays there.
#[test]
fn final_parameter_and_header_comments_stay_apart() {
    for param in ["x", "x = None", "x: int", "x: int = 0", "*args", "**kwargs"] {
        for ret in ["", " -> int"] {
            for header in ["", "  # header"] {
                for before in ["", "\n    "] {
                    let src =
                        format!("def f({before}{param},  # @unused\n){ret}:{header}\n    pass\n");
                    let want =
                        format!("def f(\n        {param}  # @unused\n){ret}:{header}\n    pass\n");
                    let got = print_at(&src, Style::Default, v10());
                    assert_eq!(got, want, "{src:?}");
                    let f = parse_with("test.bzl", &got, v10()).unwrap();
                    let Expr::Def(def) = &f.stmts[0] else {
                        panic!()
                    };
                    let suffix = &def.params[0].comments().suffix;
                    assert_eq!(suffix.len(), 1, "{src:?}");
                    assert_eq!(suffix[0].token, "# @unused");
                    let colon = &def.colon.as_ref().unwrap().comments.suffix;
                    assert_eq!(colon.len(), usize::from(!header.is_empty()), "{src:?}");
                    assert_eq!(print_at(&got, Style::Default, v10()), got, "idempotent");
                }
            }
        }
    }
}

/// buildtools v10.2.0's `TestPrintMultipleEndOfLineComments`: further comments
/// of the final parameter line up with it, not with the `)`.
#[test]
fn final_parameter_comments_line_up() {
    let src = "def f(x: # type\n int # param\n):\n    pass\n";
    let want = "def f(\n        x: int  # type\n        # param\n):\n    pass\n";
    assert_eq!(print_at(src, Style::Default, v10()), want);
    assert_eq!(print_at(want, Style::Default, v10()), want);
}

/// The features combine independently: printing a `def` whose last parameter
/// has a comment with only `flush_comments_before_dedent` keeps buildtools
/// 2eb4fccefb52's placement after `):` instead of breaking the header.
#[test]
fn flushing_before_dedent_alone_keeps_the_header_whole() {
    let src = "def f(\n        a,\n        b):  # c\n    pass\n";
    let flush = Features::from(Feature::FlushCommentsBeforeDedent);
    let f = parse("test.bzl", src).unwrap();
    let mut opts = PrintOptions::new(Style::Default);
    opts.features = flush;
    assert_eq!(print_file(&f, &opts), src);
}
