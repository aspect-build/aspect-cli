//! The TypeScript and TSX grammars of tree-sitter-typescript 0.23.2, with
//! Orion's grammar patch, for `orion_extract::grammar`.
//!
//! The upstream inputs are vendored unchanged under `upstream/`: each
//! dialect's `src/grammar.json` and `src/scanner.c`, `common/scanner.h` and
//! the license. `patches/` holds the change: `define-grammar.js.diff`, the
//! source of truth, and the `<dialect>-grammar.json.diff` it produces when
//! tree-sitter's JSON step runs (`check.sh` verifies that). `build.rs`
//! applies the `grammar.json` patches, generates each parser with the
//! `tree-sitter-generate` crate matching the tree-sitter runtime (no Node,
//! no committed `parser.c`), and compiles it with the dialect's scanner.
//!
//! The patch lets the grammars parse two constructs TypeScript accepts that
//! the 0.23.2 release does not: an import type as the type argument of a call
//! or an instantiation (`x<typeof import("a")>()`, `x<import("a").T>()`), and
//! `export type * from "a"` and `export type * as A from "a"`.
//!
//! Setting `TREE_SITTER_TYPESCRIPT_ORION_UNPATCHED` when building generates
//! the unpatched grammars instead, for `check.sh`'s comparison with the
//! released parsers.

use tree_sitter_language::LanguageFn;

unsafe extern "C" {
    fn tree_sitter_typescript() -> *const ();
    fn tree_sitter_tsx() -> *const ();
}

/// The TypeScript grammar.
pub const LANGUAGE_TYPESCRIPT: LanguageFn = unsafe { LanguageFn::from_raw(tree_sitter_typescript) };

/// The TSX grammar.
pub const LANGUAGE_TSX: LanguageFn = unsafe { LanguageFn::from_raw(tree_sitter_tsx) };

#[cfg(test)]
mod tests {
    use tree_sitter::{Language, Parser};

    fn has_error(language: Language, src: &str) -> bool {
        let mut p = Parser::new();
        p.set_language(&language).unwrap();
        p.parse(src, None).unwrap().root_node().has_error()
    }

    /// Valid TypeScript, including the constructs the patch adds and the
    /// neighbouring ones the release already parsed.
    const VALID: &[&str] = &[
        "x<typeof import('b')>()",
        "x<import('b').T>()",
        "(x<typeof import('b')>)(null)",
        "x<typeof y>()",
        "x<Array<typeof import('b')>>()",
        "const a: Array<typeof import('b')> = []",
        "new Set<typeof import('e')>()",
        "type A = import('x').B",
        "function x<T>(a: typeof import('jquery')): T { return a as T; }",
        "(async function() {\n return [...(await x<typeof import(\"d\")>())]\n})()",
        "export type * as Foo from 'f'",
        "export type * from 'f'",
        "export type { A } from 'f'",
        "export type { A }",
        "import type * as Bar from 'g'",
    ];

    #[test]
    fn both_dialects_parse_every_construct() {
        for language in [super::LANGUAGE_TYPESCRIPT, super::LANGUAGE_TSX] {
            let language = Language::new(language);
            for src in VALID {
                assert!(
                    !has_error(language.clone(), src),
                    "{:?}: {src}",
                    language.name()
                );
            }
            assert!(has_error(language.clone(), "x<typeof import('b')>("));
            let mut p = Parser::new();
            p.set_language(&language).unwrap();
            let multi_line = "await vi.importActual<\n  typeof import('./a')\n>('./a')";
            let sexp = p.parse(multi_line, None).unwrap().root_node().to_sexp();
            assert!(
                sexp.contains("type_arguments") && !sexp.contains("binary_expression"),
                "{sexp}"
            );
            assert!(has_error(language, "export type * as from 'f'"));
        }
    }
}
