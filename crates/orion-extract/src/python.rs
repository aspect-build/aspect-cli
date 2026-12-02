//! `python_module`: what rules_python's Gazelle plugin reads from a `.py`
//! file, a port of its `FileParser` (`gazelle/python/file_parser.go`, Apache
//! 2.0) over the shared `python` grammar.
//!
//! The walk is the plugin's, node for node:
//!
//! - **Main detection** looks only at the module's top-level statements: an
//!   `if` whose condition is an `==` comparison of the identifier `__name__`
//!   with a string whose text between its first and last byte is `__main__`,
//!   in either order.
//! - **Imports and comments** come from a depth-first walk that does not
//!   descend into import statements or comments. `import a.b, c as d` gives
//!   `a.b` and `c`; a dotted name starting with `.` is dropped. `from m import
//!   x, y` gives `m.x` and `m.y` with `from_module` `m`, and `from m import *`
//!   gives `m.*`; `from . import x` gives nothing. Names and `from_module`
//!   have backslashes and whitespace removed.
//! - **Type checking**: an import is `type_checking_only` when it sits
//!   anywhere inside an `if TYPE_CHECKING:` or `if typing.TYPE_CHECKING:`
//!   statement, its `elif` and `else` clauses included, as the plugin marks
//!   them.
//!
//! The result, schema version 1, is a record:
//!
//! | field | value |
//! | --- | --- |
//! | `modules` | each import as a record with `name`, `lineno` (1-based), `from_module` (`""` for a plain import) and `type_checking_only`, in walk order |
//! | `comments` | the text of every comment, `#` included, in walk order |
//! | `has_main` | whether the module has an `if __name__ == "__main__":` block |
//! | `has_error` | whether the tree holds a syntax error, which the plugin warns about and otherwise ignores |

use std::sync::Arc;

use tree_sitter::Node;

use crate::grammar::{self, Grammar, Source};
use crate::registry::{Kind, Run};
use crate::value::Value;

/// `orion.extract.python_module`.
pub struct PythonModule;

fn python() -> &'static Grammar {
    grammar::get("python").expect("the python grammar is registered")
}

impl Kind for PythonModule {
    fn id(&self) -> &'static str {
        "python_module"
    }

    fn version(&self) -> u32 {
        1
    }

    fn arity(&self) -> usize {
        0
    }

    fn compile(&self, _args: &[String]) -> Result<Arc<dyn Run>, String> {
        Ok(Arc::new(PythonModule))
    }

    fn key_extra(&self, _args: &[String]) -> String {
        python().version.to_owned()
    }
}

impl Run for PythonModule {
    fn run(&self, source: &Source) -> Result<Value, String> {
        let tree = source.tree(python())?;
        let root = tree.root_node();
        let mut p = Parser {
            code: source.content(),
            modules: Vec::new(),
            comments: Vec::new(),
            type_checking: false,
        };
        let has_main = p.has_main(root);
        p.walk(root);
        Ok(Value::record([
            ("modules", Value::List(p.modules)),
            ("comments", Value::strings(p.comments)),
            ("has_main", Value::Bool(has_main)),
            ("has_error", Value::Bool(root.has_error())),
        ]))
    }
}

struct Parser<'a> {
    code: &'a [u8],
    modules: Vec<Value>,
    comments: Vec<String>,
    type_checking: bool,
}

/// The plugin's `cleanImportString`: `s` without backslashes and whitespace.
fn clean(s: &str) -> String {
    s.replace("\r\n", "")
        .replace('\\', "")
        .replace(' ', "")
        .replace('\n', "")
        .replace('\t', "")
}

impl Parser<'_> {
    fn text(&self, n: Node) -> String {
        String::from_utf8_lossy(&self.code[n.byte_range()]).into_owned()
    }

    fn kind_is(n: Option<Node>, kind: &str) -> bool {
        n.is_some_and(|n| n.kind() == kind)
    }

    /// `parseMain`.
    fn has_main(&self, root: Node) -> bool {
        for i in 0..root.child_count() {
            let Some(child) = root.child(i) else { continue };
            if child.kind() != "if_statement" {
                continue;
            }
            let Some(cond) = child.child(1) else { continue };
            if cond.kind() != "comparison_operator" || !Self::kind_is(cond.child(1), "==") {
                continue;
            }
            let (Some(mut a), Some(mut b)) = (cond.child(0), cond.child(2)) else {
                continue;
            };
            if b.kind() == "identifier" {
                std::mem::swap(&mut a, &mut b);
            }
            let range = b.byte_range();
            if a.kind() == "identifier"
                && self.text(a) == "__name__"
                && b.kind() == "string"
                && range.len() >= 2
                && &self.code[range.start + 1..range.end - 1] == b"__main__"
            {
                return true;
            }
        }
        false
    }

    /// `parseImportStatement`: the name and line of one imported item.
    fn import_item(&self, n: Node) -> Option<(String, i64)> {
        match n.kind() {
            "dotted_name" => Some((self.text(n), n.start_position().row as i64 + 1)),
            "aliased_import" => self.import_item(n.child(0)?),
            "wildcard_import" => Some(("*".to_owned(), n.start_position().row as i64 + 1)),
            _ => None,
        }
    }

    fn module(&mut self, name: String, lineno: i64, from: String) {
        self.modules.push(Value::record([
            ("name", Value::String(name)),
            ("lineno", Value::Int(lineno)),
            ("from_module", Value::String(from)),
            ("type_checking_only", Value::Bool(self.type_checking)),
        ]));
    }

    /// `parseImportStatements`: whether `n` is an import statement, recording
    /// its modules.
    fn imports(&mut self, n: Node) -> bool {
        match n.kind() {
            "import_statement" => {
                for j in 1..n.child_count() {
                    let Some((name, line)) = n.child(j).and_then(|c| self.import_item(c)) else {
                        continue;
                    };
                    let name = clean(&name);
                    if !name.starts_with('.') {
                        self.module(name, line, String::new());
                    }
                }
                true
            }
            "import_from_statement" => {
                let from = clean(&n.child(1).map(|c| self.text(c)).unwrap_or_default());
                if from == "." {
                    return true;
                }
                for j in 3..n.child_count() {
                    let Some((name, line)) = n.child(j).and_then(|c| self.import_item(c)) else {
                        continue;
                    };
                    let name = format!("{from}.{}", clean(&name));
                    self.module(name, line, from.clone());
                }
                true
            }
            _ => false,
        }
    }

    /// `isTypeCheckingBlock`.
    fn is_type_checking(&self, n: Node) -> bool {
        if n.kind() != "if_statement" || n.child_count() < 2 {
            return false;
        }
        let Some(cond) = n.child(1) else { return false };
        if cond.kind() == "identifier" && self.text(cond) == "TYPE_CHECKING" {
            return true;
        }
        if cond.kind() == "attribute" && cond.child_count() >= 3 {
            let (Some(object), Some(attr)) = (cond.child(0), cond.child(2)) else {
                return false;
            };
            return object.kind() == "identifier"
                && self.text(object) == "typing"
                && attr.kind() == "identifier"
                && self.text(attr) == "TYPE_CHECKING";
        }
        false
    }

    /// `parse`: the depth-first walk.
    fn walk(&mut self, n: Node) {
        let was = self.type_checking;
        if self.is_type_checking(n) {
            self.type_checking = true;
        }
        for i in 0..n.child_count() {
            let Some(child) = n.child(i) else { continue };
            if self.imports(child) {
                continue;
            }
            if child.kind() == "comment" {
                let text = self.text(child);
                self.comments.push(text);
                continue;
            }
            self.walk(child);
        }
        self.type_checking = was;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(src: &str) -> Value {
        PythonModule
            .compile(&[])
            .unwrap()
            .run(&Source::new(src.as_bytes()))
            .unwrap()
    }

    fn modules(v: &Value) -> Vec<(String, i64, String, bool)> {
        let Some(Value::List(ms)) = v.get("modules") else {
            panic!("{v:?}")
        };
        ms.iter()
            .map(|m| {
                (
                    m.get("name").unwrap().as_str().unwrap().to_owned(),
                    match m.get("lineno") {
                        Some(Value::Int(i)) => *i,
                        _ => panic!(),
                    },
                    m.get("from_module").unwrap().as_str().unwrap().to_owned(),
                    m.get("type_checking_only") == Some(&Value::Bool(true)),
                )
            })
            .collect()
    }

    #[test]
    fn imports_as_the_plugin_reads_them() {
        let v = run(
            "import a.b, c as d\nfrom e.f import g, h as i\nfrom .j import k\nfrom . import l\n\
             from m import *\nfrom n import (\n    o,\n    p,\n)\ndef f():\n    import q\n",
        );
        assert_eq!(
            modules(&v),
            vec![
                ("a.b".into(), 1, "".into(), false),
                ("c".into(), 1, "".into(), false),
                ("e.f.g".into(), 2, "e.f".into(), false),
                ("e.f.h".into(), 2, "e.f".into(), false),
                (".j.k".into(), 3, ".j".into(), false),
                ("m.*".into(), 5, "m".into(), false),
                ("n.o".into(), 7, "n".into(), false),
                ("n.p".into(), 8, "n".into(), false),
                ("q".into(), 11, "".into(), false),
            ]
        );
        assert_eq!(v.get("has_main"), Some(&Value::Bool(false)));
        assert_eq!(v.get("has_error"), Some(&Value::Bool(false)));
    }

    #[test]
    fn type_checking_blocks_mark_their_imports_and_else_clauses() {
        let v = run(
            "from typing import TYPE_CHECKING\nif TYPE_CHECKING:\n    import a\nelse:\n    import b\n\
             if typing.TYPE_CHECKING:\n    import c\nimport d\n",
        );
        let tc: Vec<(String, bool)> = modules(&v).into_iter().map(|m| (m.0, m.3)).collect();
        assert_eq!(
            tc,
            vec![
                ("typing.TYPE_CHECKING".into(), false),
                ("a".into(), true),
                ("b".into(), true),
                ("c".into(), true),
                ("d".into(), false),
            ]
        );
    }

    #[test]
    fn main_blocks_and_comments() {
        let v = run("# gazelle:ignore x\nif '__main__' == __name__:\n    pass  # trailing\n");
        assert_eq!(v.get("has_main"), Some(&Value::Bool(true)));
        assert_eq!(
            v.get("comments"),
            Some(&Value::strings(["# gazelle:ignore x", "# trailing"]))
        );
        let nested = run("def f():\n    if __name__ == \"__main__\":\n        pass\n");
        assert_eq!(nested.get("has_main"), Some(&Value::Bool(false)));
        let bad = run("def search_one_more_level[T](:\n");
        assert_eq!(bad.get("has_error"), Some(&Value::Bool(true)));
    }
}
