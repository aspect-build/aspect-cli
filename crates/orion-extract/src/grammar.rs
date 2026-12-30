//! The tree-sitter grammars every extraction parses through: one per
//! language, pinned, shared by native extractors and AST queries alike.
//!
//! A grammar's `version` is the pinned release (or commit) of its crate, and
//! part of the extension API: an extraction over a grammar is cached under it,
//! so an upgrade invalidates every cached result, and one that changes node
//! types needs a new API version. Versions follow aspect-gazelle's
//! tree-sitter module where it pins the grammar. A grammar the repository
//! patches carries the patch's revision in its version, `+orion.N`: TypeScript
//! and TSX, from `crates/tree-sitter-typescript-orion`.
//!
//! [`Source`] is a file's content as extractions see it: the bytes, and each
//! grammar's tree, parsed on first use and shared by every extraction of the
//! file, so a file is parsed at most once per grammar per run.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

use tree_sitter::{Language, Parser, Tree};

/// One grammar.
pub struct Grammar {
    /// The name extensions use, such as `go` or `tsx`.
    pub id: &'static str,
    /// The pinned version of the grammar.
    pub version: &'static str,
    language: fn() -> Language,
}

impl std::fmt::Debug for Grammar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Grammar({} {})", self.id, self.version)
    }
}

impl Grammar {
    /// The grammar's tree-sitter language.
    pub fn language(&self) -> Language {
        (self.language)()
    }

    /// `content` parsed. A tree with syntax errors is still a tree; its
    /// `ERROR` and missing nodes say where.
    pub fn parse(&self, content: &[u8]) -> Result<Tree, String> {
        thread_local! {
            static PARSER: RefCell<Parser> = RefCell::new(Parser::new());
        }
        PARSER.with(|p| {
            let mut p = p.borrow_mut();
            p.set_language(&self.language())
                .map_err(|e| format!("grammar {}: {e}", self.id))?;
            p.parse(content, None)
                .ok_or_else(|| format!("grammar {}: the parse did not finish", self.id))
        })
    }
}

/// Every grammar, by id.
pub const GRAMMARS: &[Grammar] = &[
    Grammar {
        id: "c",
        version: "0.24.2",
        language: || tree_sitter_c::LANGUAGE.into(),
    },
    Grammar {
        id: "cpp",
        version: "0.23.4",
        language: || tree_sitter_cpp::LANGUAGE.into(),
    },
    Grammar {
        id: "go",
        version: "0.25.0",
        language: || tree_sitter_go::LANGUAGE.into(),
    },
    Grammar {
        id: "hcl",
        version: "1.2.0",
        language: || tree_sitter_hcl::LANGUAGE.into(),
    },
    Grammar {
        id: "java",
        version: "0.23.5",
        language: || tree_sitter_java::LANGUAGE.into(),
    },
    Grammar {
        id: "javascript",
        version: "0.25.0",
        language: || tree_sitter_javascript::LANGUAGE.into(),
    },
    Grammar {
        id: "json",
        version: "0.24.8",
        language: || tree_sitter_json::LANGUAGE.into(),
    },
    Grammar {
        id: "kotlin",
        version: "fwcd-6b97885",
        language: tree_sitter_kotlin::language,
    },
    Grammar {
        id: "python",
        version: "0.25.0",
        language: || tree_sitter_python::LANGUAGE.into(),
    },
    Grammar {
        id: "ruby",
        version: "0.23.1",
        language: || tree_sitter_ruby::LANGUAGE.into(),
    },
    Grammar {
        id: "rust",
        version: "0.24.2",
        language: || tree_sitter_rust::LANGUAGE.into(),
    },
    Grammar {
        id: "starlark",
        version: "1.3.0",
        language: || tree_sitter_starlark::LANGUAGE.into(),
    },
    Grammar {
        id: "tsx",
        version: "0.23.2+orion.1",
        language: || tree_sitter_typescript_orion::LANGUAGE_TSX.into(),
    },
    Grammar {
        id: "typescript",
        version: "0.23.2+orion.1",
        language: || tree_sitter_typescript_orion::LANGUAGE_TYPESCRIPT.into(),
    },
];

/// The grammar named `id`.
pub fn get(id: &str) -> Option<&'static Grammar> {
    GRAMMARS.iter().find(|g| g.id == id)
}

/// The grammar named `id`, or an error naming the ones there are.
pub fn require(id: &str) -> Result<&'static Grammar, String> {
    get(id).ok_or_else(|| {
        format!(
            "no grammar {id:?} in this Aspect CLI (available: {})",
            GRAMMARS.iter().map(|g| g.id).collect::<Vec<_>>().join(", ")
        )
    })
}

/// A file's path, its content and the trees parsed from it, for the
/// extractions of one file on one thread.
pub struct Source<'a> {
    path: &'a str,
    content: &'a [u8],
    trees: RefCell<BTreeMap<&'static str, Result<Rc<Tree>, String>>>,
    parses: Cell<usize>,
}

impl<'a> Source<'a> {
    /// The file with `content`, at no particular path.
    pub fn new(content: &'a [u8]) -> Source<'a> {
        Source::at("", content)
    }

    /// The file at `path`, relative to its package or to the repository
    /// root, with `content`.
    pub fn at(path: &'a str, content: &'a [u8]) -> Source<'a> {
        Source {
            path,
            content,
            trees: RefCell::new(BTreeMap::new()),
            parses: Cell::new(0),
        }
    }

    /// The file's path, as [`Source::at`] gave it.
    pub fn path(&self) -> &'a str {
        self.path
    }

    /// The file's bytes.
    pub fn content(&self) -> &'a [u8] {
        self.content
    }

    /// The file parsed with `grammar`, parsed the first time it is asked for.
    pub fn tree(&self, grammar: &'static Grammar) -> Result<Rc<Tree>, String> {
        if let Some(t) = self.trees.borrow().get(grammar.id) {
            return t.clone();
        }
        self.parses.set(self.parses.get() + 1);
        let t = grammar.parse(self.content).map(Rc::new);
        self.trees.borrow_mut().insert(grammar.id, t.clone());
        t
    }

    /// How many parses this source has run.
    pub fn parses(&self) -> usize {
        self.parses.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_grammar_parses() {
        let samples = [
            ("c", "int main(void) { return 0; }"),
            ("cpp", "class A {};"),
            ("go", "package a\n"),
            ("hcl", "a = 1\n"),
            ("java", "class A {}"),
            ("javascript", "export const a = 1;"),
            ("json", "{\"a\": 1}"),
            ("kotlin", "fun main() {}"),
            ("python", "import os\n"),
            ("ruby", "require 'faker'\n"),
            ("rust", "fn main() {}"),
            ("starlark", "load(\":a.bzl\", \"a\")\n"),
            ("tsx", "const a = <div/>;"),
            ("typescript", "let a: number = 1;"),
        ];
        assert_eq!(samples.len(), GRAMMARS.len());
        for (id, src) in samples {
            let t = require(id).unwrap().parse(src.as_bytes()).unwrap();
            assert!(
                !t.root_node().has_error(),
                "{id}: {}",
                t.root_node().to_sexp()
            );
        }
        assert!(
            require("cobol")
                .unwrap_err()
                .contains("available: c, cpp, go")
        );
    }

    #[test]
    fn a_source_parses_once_per_grammar() {
        let s = Source::new(b"package a\n");
        let go = get("go").unwrap();
        let a = s.tree(go).unwrap();
        let b = s.tree(go).unwrap();
        assert!(Rc::ptr_eq(&a, &b));
        s.tree(get("python").unwrap()).unwrap();
        assert_eq!(s.parses(), 2);
    }
}
