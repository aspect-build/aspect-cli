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

fn print_at(src: &str, style: Style) -> String {
    print_file(&parse("test.bzl", src).unwrap(), &PrintOptions::new(style))
}

/// buildtools' `TestParseError` for type syntax.
#[test]
fn reports_type_syntax_errors() {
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
        assert_eq!(parse("test", src).unwrap_err().to_string(), want, "{src:?}");
    }
    for src in [
        "x: int = 1\n",
        "type T = int\n",
        "def f[T](x: T) -> T:\n    pass\n",
        "x: tuple[int, ...]\n",
    ] {
        assert!(parse("test", src).is_ok(), "{src:?}");
    }
}

/// The trees of buildtools' `parseTests` for type syntax.
#[test]
fn parses_type_aliases_and_applications() {
    let f = parse("test", "type OptionalDict[T, U] = dict[T, U] | None").unwrap();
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

    let f = parse("test", "type T = typing.Sequence[int]").unwrap();
    let Expr::TypeAlias(alias) = &f.stmts[0] else {
        panic!()
    };
    let Expr::TypeApp(app) = &alias.type_ else {
        panic!()
    };
    assert!(matches!(&app.type_, Expr::Dot(d) if d.name == "Sequence"));
    assert!(!app.force_compact);
}

/// buildtools' `TestPrintTypeExprForceMultiLine`: type expressions keep their
/// layout.
#[test]
fn prints_type_expressions_as_written() {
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
        assert_eq!(print_at(src, Style::Default), src);
    }
}

/// buildtools testdata 056 and 078: comments before the `)` of a `def` header,
/// after its `:`, and after a one-line block.
#[test]
fn keeps_def_header_and_block_comments() {
    let header = "def f(\n        a,\n        b):  # c\n    pass\n";
    let f = parse("test", header).unwrap();
    let Expr::Def(def) = &f.stmts[0] else {
        panic!()
    };
    assert_eq!(def.colon.as_ref().unwrap().comments.suffix[0].token, "# c");
    assert_eq!(print_at(header, Style::Default), header);
    let src = "def f(\n        a,\n        b\n        # before\n        ):\n    pass\n";
    assert_eq!(
        print_at(src, Style::Default),
        "def f(\n        a,\n        b,\n        # before\n):\n    pass\n"
    );
    let src = "def f(): pass\n# after\n\nx = 1\n";
    let f = parse("test", src).unwrap();
    assert!(matches!(f.stmts[1], Expr::CommentBlock(_)));
}

#[test]
fn walks_type_annotations() {
    let f = parse("test", "def f(a: list[int]) -> str:\n    pass\n").unwrap();
    let mut kinds = Vec::new();
    walk(&f.stmts[0], &mut Vec::new(), &mut |x, _| {
        kinds.push(x.kind_name());
        true
    });
    assert_eq!(
        kinds,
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

/// buildtools' `parseTests` and `TestParseError` for `cast`, `isinstance` and
/// `...` as a value.
#[test]
fn cast_isinstance_and_ellipsis_values_parse() {
    for src in [
        "cast(value, struct[{\"name\": str}, ...])\n",
        "isinstance(struct[{\"name\": str}, ...], value)\n",
        "provider_field(Callable[..., bool], default = lambda x: False)\n",
        "x = ...\n",
    ] {
        assert!(parse("test", src).is_ok(), "{src:?}");
        assert_eq!(print_at(src, Style::Default), src);
    }
    for (src, want) in [
        ("cast(foo(bar), type)", "test:1:10: syntax error near ("),
        (
            "isinstance(type, foo(bar))",
            "test:1:22: syntax error near (",
        ),
        ("cast = 1\n", "test:1:7: syntax error near ="),
    ] {
        let err = parse("test", src).unwrap_err().to_string();
        assert_eq!(err, want, "{src:?}");
    }
}

/// buildtools' `TestPrintDefParameterAndHeaderComments`: a comment on the final
/// parameter stays on it, after its trailing comma, and one after the header's
/// `:` stays there.
#[test]
fn final_parameter_and_header_comments_stay_apart() {
    for param in ["x", "x = None", "x: int", "x: int = 0", "*args", "**kwargs"] {
        for ret in ["", " -> int"] {
            for header in ["", "  # header"] {
                for before in ["", "\n    "] {
                    let src =
                        format!("def f({before}{param},  # @unused\n){ret}:{header}\n    pass\n");
                    let want =
                        format!("def f(\n        {param},  # @unused\n){ret}:{header}\n    pass\n");
                    let got = print_at(&src, Style::Default);
                    assert_eq!(got, want, "{src:?}");
                    let f = parse("test.bzl", &got).unwrap();
                    let Expr::Def(def) = &f.stmts[0] else {
                        panic!()
                    };
                    let suffix = &def.params[0].comments().suffix;
                    assert_eq!(suffix.len(), 1, "{src:?}");
                    assert_eq!(suffix[0].token, "# @unused");
                    let colon = &def.colon.as_ref().unwrap().comments.suffix;
                    assert_eq!(colon.len(), usize::from(!header.is_empty()), "{src:?}");
                    assert_eq!(print_at(&got, Style::Default), got, "idempotent");
                }
            }
        }
    }
}

/// buildtools' `TestPrintMultipleEndOfLineComments`: further comments of the
/// final parameter line up with it, not with the `)`.
#[test]
fn final_parameter_comments_line_up() {
    let src = "def f(x: # type\n int # param\n):\n    pass\n";
    let want = "def f(\n        x: int,  # type\n        # param\n):\n    pass\n";
    assert_eq!(print_at(src, Style::Default), want);
    assert_eq!(print_at(want, Style::Default), want);
}

/// buildtools' `TestPrintDefWithGeneratedParameter`: a parameter without a
/// source position goes before a `)` the source put on its own line.
#[test]
fn generated_parameters_keep_the_closing_parenthesis_on_its_own_line() {
    let mut f = parse("test.bzl", "def f(\n        x,\n):\n    pass\n").unwrap();
    let Expr::Def(def) = &mut f.stmts[0] else {
        panic!()
    };
    def.params.push(Expr::ident("y"));
    assert_eq!(
        print_file(&f, &PrintOptions::new(Style::Default)),
        "def f(\n        x,\n        y,\n):\n    pass\n"
    );
}

/// buildtools' `TestPrintEmptyDef`: an empty parameter list prints `()`, even
/// when the source broke the line inside it.
#[test]
fn empty_parameter_lists_print_compactly() {
    let body = "\n    pass\n";
    assert_eq!(
        print_at(&format!("def f(\n):{body}"), Style::Default),
        format!("def f():{body}")
    );
    let mut f = parse("test.bzl", &format!("def f[T](\n):{body}")).unwrap();
    let Expr::Def(def) = &mut f.stmts[0] else {
        panic!()
    };
    def.type_params.as_mut().unwrap().comments_mut().suffix =
        vec![Comment::new("# type parameters")];
    assert_eq!(
        print_file(&f, &PrintOptions::new(Style::Default)),
        format!("def f[T]():  # type parameters{body}")
    );
}

/// buildtools testdata 081: multi-line calls and `def`s whose `)` is on its own
/// line end in a comma, also after `*args` and `**kwargs`; a `def` that closes
/// on its last parameter's line keeps that layout.
#[test]
fn trailing_commas_follow_the_closing_bracket() {
    for (src, want) in [
        (
            "f(\n    a,\n    *args,\n    **kwargs\n)\n",
            "f(\n    a,\n    *args,\n    **kwargs,\n)\n",
        ),
        (
            "def f(\n        a,\n        *args\n):\n    pass\n",
            "def f(\n        a,\n        *args,\n):\n    pass\n",
        ),
        (
            "def f(\n        a,\n        b):\n    pass\n",
            "def f(\n        a,\n        b):\n    pass\n",
        ),
    ] {
        assert_eq!(print_at(src, Style::Default), want, "{src:?}");
    }
}

/// A `not` directly inside another `not` keeps its meaning: the parser reads
/// `not not a >= b` as `(not not a) >= b`, which prints back as written.
#[test]
fn double_negation_prints_without_parentheses() {
    for src in ["a = not not 1 >= 1\n", "b = not not \"x\" in \"xy\"\n"] {
        assert_eq!(print_at(src, Style::Default), src);
    }
    assert_eq!(print_at("c = - +foo\n", Style::Default), "c = -(+foo)\n");
}
