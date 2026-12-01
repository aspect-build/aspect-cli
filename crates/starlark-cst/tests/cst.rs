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

#[test]
fn keep_together_hook_controls_blank_lines() {
    let src = "a()\nb()\n";
    let f = parse("BUILD", src).unwrap();
    let mut opts = PrintOptions::new(Style::Declarative);
    assert_eq!(print_file(&f, &opts), "a()\n\nb()\n");
    let together = |_: &Expr, _: &Expr| true;
    opts.keep_together = Some(&together);
    assert_eq!(print_file(&f, &opts), "a()\nb()\n");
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
