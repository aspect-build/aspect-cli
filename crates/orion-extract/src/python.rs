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
//! - **`pytest_plugins`**: an assignment to the identifier `pytest_plugins`
//!   outside any function, class or lambda (annotated, chained, in an `if`
//!   or not) declares plugins: each string literal of a list, tuple or bare
//!   tuple value, or the comma-separated names of a lone string value, the
//!   value unwrapped from parentheses. A string counts when it is a literal
//!   the plugin evaluates (`pytest_plugin_string`): plain, `r` or `u`
//!   prefixed, implicitly concatenated, with Python's escapes; an f-string,
//!   bytes or `\N{...}` escape does not.
//!
//! The result, schema version 2, is a record:
//!
//! | field | value |
//! | --- | --- |
//! | `modules` | each import or declared plugin as a record with `name`, `lineno` (1-based), `from_module` (`""` for a plain import or a plugin), `type_checking_only` and `pytest_plugin`, in walk order |
//! | `comments` | the text of every comment, `#` included, in walk order |
//! | `has_main` | whether the module has an `if __name__ == "__main__":` block |
//! | `has_error` | whether the tree holds a syntax error, which the plugin warns about and otherwise ignores |

use std::sync::Arc;

use tree_sitter::Node;

use crate::grammar::{self, Grammar, Source};
use crate::registry::{Kind, Run};
use crate::value::Value;

/// `generate.extract.python_module`.
pub struct PythonModule;

fn python() -> &'static Grammar {
    grammar::get("python").expect("the python grammar is registered")
}

impl Kind for PythonModule {
    fn id(&self) -> &'static str {
        "python_module"
    }

    fn version(&self) -> u32 {
        2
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
            local_scope: false,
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
    /// Inside a function, class or lambda, where `pytest_plugins` is no
    /// declaration.
    local_scope: bool,
}

/// The plugin's `cleanImportString`: `s` without backslashes and whitespace.
fn clean(s: &str) -> String {
    s.replace("\r\n", "").replace(['\\', ' ', '\n', '\t'], "")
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
        self.push(name, lineno, from, false);
    }

    fn push(&mut self, name: String, lineno: i64, from: String, plugin: bool) {
        self.modules.push(Value::record([
            ("name", Value::String(name)),
            ("lineno", Value::Int(lineno)),
            ("from_module", Value::String(from)),
            ("type_checking_only", Value::Bool(self.type_checking)),
            ("pytest_plugin", Value::Bool(plugin)),
        ]));
    }

    /// `parsePytestPlugins`: the plugins `n` declares when it is an
    /// assignment to `pytest_plugins` outside a local scope.
    fn pytest_plugins(&mut self, n: Node) {
        if self.local_scope || n.kind() != "assignment" {
            return;
        }
        let Some(left) = n.child_by_field_name("left") else {
            return;
        };
        if left.kind() != "identifier" || self.text(left) != "pytest_plugins" {
            return;
        }
        let mut right = n.child_by_field_name("right");
        while let Some(r) = right.filter(|r| r.kind() == "assignment") {
            right = r.child_by_field_name("right");
        }
        let Some(right) = unparenthesized(right).filter(|r| !r.has_error()) else {
            return;
        };
        let line = |n: Node| n.start_position().row as i64 + 1;
        if matches!(right.kind(), "list" | "tuple" | "expression_list") {
            let mut cursor = right.walk();
            let items: Vec<Node> = right.named_children(&mut cursor).collect();
            for item in items {
                if item.kind() == "comment" {
                    continue;
                }
                if let Some(name) = pytest_plugin_string(Some(item), self.code)
                    && !name.is_empty()
                {
                    self.push(name, line(item), String::new(), true);
                }
            }
        } else if let Some(value) = pytest_plugin_string(Some(right), self.code) {
            for name in value.split(',').filter(|n| !n.is_empty()) {
                self.push(name.to_owned(), line(right), String::new(), true);
            }
        }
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
        let was = (self.type_checking, self.local_scope);
        if matches!(
            n.kind(),
            "function_definition" | "class_definition" | "lambda"
        ) {
            self.local_scope = true;
        }
        if self.is_type_checking(n) {
            self.type_checking = true;
        }
        for i in 0..n.child_count() {
            let Some(child) = n.child(i) else { continue };
            self.pytest_plugins(child);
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
        (self.type_checking, self.local_scope) = was;
    }
}

/// `pytestPluginExpression`: `n` without the parentheses around it, each
/// pair's first named child that is not a comment.
fn unparenthesized(mut n: Option<Node>) -> Option<Node> {
    while let Some(p) = n.filter(|p| p.kind() == "parenthesized_expression") {
        let mut cursor = p.walk();
        n = p
            .named_children(&mut cursor)
            .find(|c| c.kind() != "comment");
    }
    n
}

/// `pytestPluginString`: the value of the string literal `n`, unwrapped from
/// parentheses, as the plugin evaluates it without running Python: an
/// implicit concatenation of literals joins their values; a literal with a
/// prefix other than `r` or `u` (either case), a syntax error, a malformed
/// escape or a `\N{...}` escape has none. Python's newline normalization
/// applies first; hex and octal escapes are code points, as in Python 3,
/// not the bytes buildtools' `Unquote` reads them as.
fn pytest_plugin_string(n: Option<Node>, code: &[u8]) -> Option<String> {
    let n = unparenthesized(n)?;
    if n.kind() == "concatenated_string" {
        let mut cursor = n.walk();
        let parts: Vec<Node> = n.named_children(&mut cursor).collect();
        let mut value = String::new();
        for part in parts {
            if part.kind() == "comment" {
                continue;
            }
            value.push_str(&pytest_plugin_string(Some(part), code)?);
        }
        return Some(value);
    }
    if n.kind() != "string" || n.has_error() {
        return None;
    }
    let literal = String::from_utf8_lossy(&code[n.byte_range()]);
    let quote = literal.find(['"', '\''])?;
    let prefix = literal[..quote].to_lowercase();
    if !matches!(prefix.as_str(), "" | "r" | "u") {
        return None;
    }
    let content = literal[quote..].replace("\r\n", "\n").replace('\r', "\n");
    let unquote = |q: &str| {
        let u = starlark_cst::quote::unquote(q);
        u.error
            .is_none()
            .then(|| String::from_utf8_lossy(&u.value).into_owned())
    };
    if prefix == "r" {
        return unquote(&format!("r{content}"));
    }
    if !content.contains('\\') {
        return unquote(&content);
    }
    let mut rest = content.as_bytes();
    let mut normalized: Vec<u8> = Vec::with_capacity(rest.len());
    while let Some(&c) = rest.first() {
        if c != b'\\' {
            normalized.push(c);
            rest = &rest[1..];
            continue;
        }
        let next = *rest.get(1)?;
        if next == b'N' {
            return None;
        }
        if next == b'x' || (b'0'..=b'7').contains(&next) {
            let (start, end, radix) = if next == b'x' {
                if rest.len() < 4 {
                    return None;
                }
                (2, 4, 16)
            } else {
                let mut end = 2;
                while end < rest.len() && end < 4 && (b'0'..=b'7').contains(&rest[end]) {
                    end += 1;
                }
                (1, end, 8)
            };
            let digits = std::str::from_utf8(&rest[start..end]).ok()?;
            if digits.starts_with(['+', '-']) {
                return None;
            }
            let r = u16::from_str_radix(digits, radix).ok()?;
            normalized.extend_from_slice(format!("\\u{r:04x}").as_bytes());
            rest = &rest[end..];
            continue;
        }
        normalized.extend_from_slice(&rest[..2]);
        rest = &rest[2..];
    }
    unquote(&String::from_utf8_lossy(&normalized))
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

    fn plugins(src: &str) -> Vec<String> {
        let v = run(src);
        let Some(Value::List(ms)) = v.get("modules") else {
            panic!("{v:?}")
        };
        ms.iter()
            .filter(|m| m.get("pytest_plugin") == Some(&Value::Bool(true)))
            .map(|m| m.get("name").unwrap().as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn pytest_plugins_as_the_plugin_reads_them() {
        let cases: &[(&str, &[&str])] = &[
            (r#"pytest_plugins = "foo.bar""#, &["foo.bar"]),
            (r#"pytest_plugins = 'foo.bar'"#, &["foo.bar"]),
            (
                r#"pytest_plugins = ["foo.bar", 'foo.baz']"#,
                &["foo.bar", "foo.baz"],
            ),
            (
                r#"pytest_plugins = ("foo.bar", "foo.baz")"#,
                &["foo.bar", "foo.baz"],
            ),
            (
                r#"pytest_plugins = "foo.bar", "foo.baz""#,
                &["foo.bar", "foo.baz"],
            ),
            (r#"pytest_plugins = ("foo.bar",)"#, &["foo.bar"]),
            (r#"pytest_plugins = (("foo.bar"))"#, &["foo.bar"]),
            (r#"pytest_plugins = (["foo.bar"])"#, &["foo.bar"]),
            ("pytest_plugins = (\n# comment\n'foo.bar'\n)", &["foo.bar"]),
            (
                "pytest_plugins = (\n# comment\n['foo.bar']\n)",
                &["foo.bar"],
            ),
            (
                "pytest_plugins = [(\n# comment\n'foo.bar'\n)]",
                &["foo.bar"],
            ),
            (r#"pytest_plugins: list[str] = ["foo.bar"]"#, &["foo.bar"]),
            (r#"pytest_plugins = other = ["foo.bar"]"#, &["foo.bar"]),
            (r#"other = pytest_plugins = ["foo.bar"]"#, &["foo.bar"]),
            (
                r#"pytest_plugins = "foo.bar,foo.baz""#,
                &["foo.bar", "foo.baz"],
            ),
            (
                r#"pytest_plugins = ["foo.bar,foo.baz"]"#,
                &["foo.bar,foo.baz"],
            ),
            (r#"pytest_plugins = R"foo.bar""#, &["foo.bar"]),
            (r#"pytest_plugins = u'foo.bar'"#, &["foo.bar"]),
            (r#"pytest_plugins = """foo.bar""""#, &["foo.bar"]),
            (r#"pytest_plugins = '''foo.bar'''"#, &["foo.bar"]),
            (r#"pytest_plugins = r'''foo.bar'''"#, &["foo.bar"]),
            ("pytest_plugins = r'''foo\r\nbar'''", &["foo\nbar"]),
            ("pytest_plugins = r'''foo\rbar'''", &["foo\nbar"]),
            ("pytest_plugins = '''foo\r\nbar'''", &["foo\nbar"]),
            ("pytest_plugins = 'foo.caf\u{e9}'", &["foo.caf\u{e9}"]),
            (r#"pytest_plugins = "foo." 'bar'"#, &["foo.bar"]),
            ("pytest_plugins = (\"foo.\" # comment\n'bar')", &["foo.bar"]),
            (
                r#"pytest_plugins = ["foo\x2ebar", 'foo\u002ebaz', "foo\U0000002equx", 'foo\056last']"#,
                &["foo.bar", "foo.baz", "foo.qux", "foo.last"],
            ),
            (r#"pytest_plugins = 'foo\7bar'"#, &["foo\u{7}bar"]),
            (r#"pytest_plugins = 'foo.\351'"#, &["foo.\u{e9}"]),
            (r#"pytest_plugins = 'foo.\xe9'"#, &["foo.\u{e9}"]),
            (r#"pytest_plugins = 'foo\\bar'"#, &[r"foo\bar"]),
            (
                r#"pytest_plugins = '\a\b\f\n\r\t\v'"#,
                &["\u{7}\u{8}\u{c}\n\r\t\u{b}"],
            ),
            (r#"pytest_plugins = 'foo.\ud800'"#, &[]),
            (r#"pytest_plugins = 'foo.\U00110000'"#, &[]),
            (
                r#"pytest_plugins = ["foo\"bar", 'foo\'baz']"#,
                &["foo\"bar", "foo'baz"],
            ),
            (r#"pytest_plugins = 'foo\qbar'"#, &[r"foo\qbar"]),
            (r#"pytest_plugins = r'foo\u002ebar'"#, &[r"foo\u002ebar"]),
            ("pytest_plugins = 'foo.\\\nbar'", &["foo.bar"]),
            ("pytest_plugins = 'foo.\\\r\nbar'", &["foo.bar"]),
            (
                "if condition:\n    pytest_plugins = ['foo.bar']\nelse:\n    pytest_plugins = ['foo.baz']",
                &["foo.bar", "foo.baz"],
            ),
            (
                "pytest_plugins = ['foo.bar']\npytest_plugins = ['foo.baz']",
                &["foo.bar", "foo.baz"],
            ),
            (r#"pytest_plugins = """#, &[]),
            ("pytest_plugins = []", &[]),
            ("pytest_plugins = ()", &[]),
            ("pytest_plugins = [\n# comment\n]", &[]),
            ("pytest_plugins = None", &[]),
            ("pytest_plugins: list[str]", &[]),
            (r#"other_plugins = ["foo.bar"]"#, &[]),
            (r#"module.pytest_plugins = ["foo.bar"]"#, &[]),
            (r#"pytest_plugins, other = ["foo.bar", "foo.baz"]"#, &[]),
            ("def f():\n    pytest_plugins = ['foo.bar']", &[]),
            ("class C:\n    pytest_plugins = ['foo.bar']", &[]),
            ("async def f():\n    pytest_plugins = ['foo.bar']", &[]),
            ("@decorate\ndef f():\n    pytest_plugins = ['foo.bar']", &[]),
            (
                "def f():\n    pytest_plugins = ['foo.local']\npytest_plugins = ['foo.bar']",
                &["foo.bar"],
            ),
            ("pytest_plugins = plugins()", &[]),
            ("pytest_plugins = plugins", &[]),
            (r#"pytest_plugins = ["foo.bar", plugin]"#, &["foo.bar"]),
            (
                r#"pytest_plugins = [plugin, "foo.bar", *plugins, "foo.baz"]"#,
                &["foo.bar", "foo.baz"],
            ),
            (r#"pytest_plugins = (plugin, "foo.bar")"#, &["foo.bar"]),
            (r#"pytest_plugins = [f"{name}", "foo.bar"]"#, &["foo.bar"]),
            (r#"pytest_plugins = 'foo\\N{bar}'"#, &[r"foo\N{bar}"]),
            (r#"pytest_plugins = r'foo\N{bar}'"#, &[r"foo\N{bar}"]),
            (r#"pytest_plugins = "foo." f"{name}""#, &[]),
            (r#"pytest_plugins = [["foo.bar"]]"#, &[]),
            (r#"pytest_plugins = ["foo.bar", *plugins]"#, &["foo.bar"]),
            ("pytest_plugins = [name for name in plugins]", &[]),
            (r#"pytest_plugins = ["foo.bar"] + plugins"#, &[]),
            (r#"pytest_plugins += ["foo.bar"]"#, &[]),
            (r#"pytest_plugins = {"foo.bar"}"#, &[]),
            (r#"pytest_plugins = b"foo.bar""#, &[]),
            (r#"pytest_plugins = f"foo.{name}""#, &[]),
            (r#"pytest_plugins = f"foo.bar""#, &[]),
            ("pytest_plugins = [", &[]),
            (r#"pytest_plugins = ["foo.bar","#, &[]),
            (r#"pytest_plugins = "foo\xZZbar""#, &[]),
            (r#"pytest_plugins = "foo\N{FULL STOP}bar""#, &[]),
        ];
        for (src, want) in cases {
            assert_eq!(plugins(src), *want, "{src:?}");
        }
        let imports = run("def f():\n    import foo.bar\n    pytest_plugins = ['foo.local']");
        assert_eq!(
            modules(&imports),
            vec![("foo.bar".into(), 2, "".into(), false)]
        );
    }

    #[test]
    fn pytest_plugins_have_their_lines_and_type_checking() {
        let v = run(
            "pytest_plugins = [\n    'foo.bar', # gazelle:ignore foo.bar\n    'foo.baz',\n]\n\
             if TYPE_CHECKING:\n    pytest_plugins = 'foo.typing'\n",
        );
        assert_eq!(
            modules(&v),
            vec![
                ("foo.bar".into(), 2, "".into(), false),
                ("foo.baz".into(), 3, "".into(), false),
                ("foo.typing".into(), 6, "".into(), true),
            ]
        );
        assert_eq!(
            v.get("comments"),
            Some(&Value::strings(["# gazelle:ignore foo.bar"]))
        );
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
