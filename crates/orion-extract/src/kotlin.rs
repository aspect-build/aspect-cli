//! `kotlin_file`: what aspect-gazelle's Kotlin language reads from a `.kt` or
//! `.kts` file, a port of its parser (`language/kotlin/parser/parser.go`,
//! Apache 2.0) over the shared `kotlin` grammar.
//!
//! The parser runs one tree-sitter query, the reference's own text, and reads
//! each match as a map from capture name to the captured node's text:
//!
//! - **Package**: the `identifier` of the file's `package_header`.
//! - **Imports**: each `import_header` of an `import_list`, its `identifier`,
//!   whether it ends in `.*` and its `as` alias.
//! - **Main detection**: a top-level `function_declaration` whose name is
//!   `main`. Members, such as an object's `main`, do not count.
//! - **Top-level identifiers**: the names of the file's top-level classes,
//!   properties, functions (except `main`), type aliases and objects, each
//!   once, in match order.
//!
//! A dotted identifier is split on `.` and each segment checked against the
//! reference's `^[\p{L}_][\p{L}_\d]*$` (with `\d` the ASCII digits, as in Go),
//! once a backtick-quoted segment whose inside matches has lost its
//! backticks. A package or import that fails the check is left out and its
//! error recorded; an alias that fails it is dropped the same way.
//!
//! The result, schema version 1, is a record:
//!
//! | field | value |
//! | --- | --- |
//! | `package` | the package, segments normalised and joined with `.`, or `""` |
//! | `imports` | each import as a record with `name` (the imported identifier, normalised, without `.*`), `star` and `alias` (`""` for none), in match order |
//! | `has_main` | whether the file declares a top-level `main` function |
//! | `top_level` | the top-level identifiers |
//! | `errors` | the identifier errors in match order, then each `ERROR` node of the tree rendered as its source line with a caret under it |

use std::sync::{Arc, OnceLock};

use regex::Regex;
use streaming_iterator::StreamingIterator;
use tree_sitter::{Query, QueryCursor};

use crate::grammar::{self, Grammar, Source};
use crate::registry::{Kind, Run};
use crate::value::Value;

/// `orion.extract.kotlin_file`.
pub struct KotlinFile;

/// The reference's `parserQuery`, verbatim.
const PARSER_QUERY: &str = r#"
	(source_file
		(package_header
			(identifier) @package
		)
	)

	(source_file
		(import_list
			(import_header
				(identifier) @import_name
				(wildcard_import)? @import_wildcard
				(import_alias (type_identifier) @import_alias)?
			)
		)
	)

	(source_file
		(function_declaration
			(simple_identifier) @equals_main
		)
		(#eq? @equals_main "main")
	)

	(source_file
		(class_declaration
			(type_identifier) @class_id
		)
	)

	(source_file
		(property_declaration
			(variable_declaration
				(simple_identifier) @property_id
			)
		)
	)

	(source_file
		(function_declaration
			(simple_identifier) @function_id
		)
	)

	(source_file
		(type_alias
			(type_identifier) @type_alias_id
		)
	)

	(source_file
		(object_declaration
			(type_identifier) @object_id
		)
	)
"#;

/// The reference's `kotlinUnquotedIdentifierRegexp` source, as its errors
/// print it.
const SEGMENT_PATTERN: &str = r"^[\p{L}_][\p{L}_\d]*$";

fn kotlin() -> &'static Grammar {
    grammar::get("kotlin").expect("the kotlin grammar is registered")
}

fn queries() -> &'static (Query, Query) {
    static QUERIES: OnceLock<(Query, Query)> = OnceLock::new();
    QUERIES.get_or_init(|| {
        let lang = kotlin().language();
        (
            Query::new(&lang, PARSER_QUERY).expect("the Kotlin parser query compiles"),
            Query::new(&lang, "(ERROR) @error").expect("the error query compiles"),
        )
    })
}

fn segment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[\p{L}_][\p{L}_0-9]*$").expect("the segment pattern compiles"))
}

impl Kind for KotlinFile {
    fn id(&self) -> &'static str {
        "kotlin_file"
    }

    fn version(&self) -> u32 {
        1
    }

    fn arity(&self) -> usize {
        0
    }

    fn compile(&self, _args: &[String]) -> Result<Arc<dyn Run>, String> {
        Ok(Arc::new(KotlinFile))
    }

    fn key_extra(&self, _args: &[String]) -> String {
        kotlin().version.to_owned()
    }
}

/// Go's `%q` of `s`, for the strings the reference's errors quote.
fn go_quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// `NewSimpleIdentifier`: `value` without its backticks when what they quote
/// is a plain segment, or the error the reference gives.
fn simple_identifier(value: &str) -> Result<String, String> {
    let re = segment_re();
    let normalized = match value.strip_prefix('`').and_then(|v| v.strip_suffix('`')) {
        Some(inner) if value.len() >= 2 && re.is_match(inner) => inner,
        _ => value,
    };
    if re.is_match(normalized) {
        Ok(normalized.to_owned())
    } else {
        Err(format!(
            "NewSimpleIdentifier only supports identifiers that match {SEGMENT_PATTERN}; {} doesn't match",
            go_quote(value)
        ))
    }
}

/// `ParseIdentifier`: a dotted identifier with each segment normalised.
fn identifier(literal: &str) -> Result<String, String> {
    literal
        .split('.')
        .map(simple_identifier)
        .collect::<Result<Vec<_>, _>>()
        .map(|parts| parts.join("."))
}

/// `queryErrorAt`: the source line of an error at `row` and byte column
/// `col`, starting at `start`, with a caret under it.
fn error_at(content: &[u8], row: usize, col: usize, start: usize) -> String {
    let line_start = start - col;
    let line_end = content[start..]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(content.len(), |i| start + i);
    let pre = format!("     {}: ", row + 1);
    let caret = format!("{}^", " ".repeat(pre.len() + col));
    format!(
        "{pre}{}\n{caret}",
        String::from_utf8_lossy(&content[line_start..line_end])
    )
}

impl Run for KotlinFile {
    fn run(&self, source: &Source) -> Result<Value, String> {
        let tree = source.tree(kotlin())?;
        let content = source.content();
        let (query, errors_query) = queries();
        let names = query.capture_names();
        let mut package = String::new();
        let mut imports = Vec::new();
        let mut has_main = false;
        let mut top_level: Vec<String> = Vec::new();
        let mut errors = Vec::new();
        let mut cursor = QueryCursor::new();
        let mut matches = cursor.matches(query, tree.root_node(), content);
        while let Some(m) = matches.next() {
            let mut caps: Vec<(&str, String)> = Vec::new();
            for c in m.captures {
                let name = names[c.index as usize];
                let text = String::from_utf8_lossy(&content[c.node.byte_range()]).into_owned();
                match caps.iter_mut().find(|(n, _)| *n == name) {
                    Some(slot) => slot.1 = text,
                    None => caps.push((name, text)),
                }
            }
            let cap = |name: &str| {
                caps.iter()
                    .find(|(n, _)| *n == name)
                    .map(|(_, t)| t.as_str())
            };
            if let Some(p) = cap("package") {
                match identifier(p) {
                    Ok(id) => package = id,
                    Err(e) => errors.push(e),
                }
            }
            if let Some(imp) = cap("import_name") {
                let name = match identifier(imp) {
                    Ok(id) => id,
                    Err(e) => {
                        errors.push(e);
                        continue;
                    }
                };
                let alias = match cap("import_alias").map(simple_identifier) {
                    Some(Ok(a)) => a,
                    Some(Err(e)) => {
                        errors.push(e);
                        String::new()
                    }
                    None => String::new(),
                };
                imports.push(Value::record([
                    ("name", Value::String(name)),
                    ("star", Value::Bool(cap("import_wildcard").is_some())),
                    ("alias", Value::String(alias)),
                ]));
            }
            if cap("equals_main").is_some() {
                has_main = true;
            }
            let top = [
                "class_id",
                "property_id",
                "function_id",
                "type_alias_id",
                "object_id",
            ]
            .into_iter()
            .find_map(cap);
            if let Some(id) = top.filter(|id| !id.is_empty() && *id != "main")
                && let Ok(id) = simple_identifier(id)
                && !top_level.contains(&id)
            {
                top_level.push(id);
            }
        }
        if tree.root_node().has_error() {
            let mut cursor = QueryCursor::new();
            let mut matches = cursor.matches(errors_query, tree.root_node(), content);
            while let Some(m) = matches.next() {
                for c in m.captures {
                    let at = c.node.start_position();
                    errors.push(error_at(content, at.row, at.column, c.node.start_byte()));
                }
            }
        }
        Ok(Value::record([
            ("package", Value::String(package)),
            ("imports", Value::List(imports)),
            ("has_main", Value::Bool(has_main)),
            ("top_level", Value::strings(top_level)),
            ("errors", Value::strings(errors)),
        ]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(src: &str) -> Value {
        KotlinFile
            .compile(&[])
            .unwrap()
            .run(&Source::new(src.as_bytes()))
            .unwrap()
    }

    fn imports(v: &Value) -> Vec<(String, bool, String)> {
        let Some(Value::List(is)) = v.get("imports") else {
            panic!("{v:?}")
        };
        is.iter()
            .map(|i| {
                (
                    i.get("name").unwrap().as_str().unwrap().to_owned(),
                    i.get("star") == Some(&Value::Bool(true)),
                    i.get("alias").unwrap().as_str().unwrap().to_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn package_and_imports_as_the_reference_reads_them() {
        let v = run(
            "package com.`example`.app\n\nimport a.b.C\nimport d.e.*\nimport f.G as H\nimport test.`widgets`.Thing\n\nclass X\n",
        );
        assert_eq!(v.get("package").unwrap().as_str(), Some("com.example.app"));
        assert_eq!(
            imports(&v),
            vec![
                ("a.b.C".into(), false, "".into()),
                ("d.e".into(), true, "".into()),
                ("f.G".into(), false, "H".into()),
                ("test.widgets.Thing".into(), false, "".into()),
            ]
        );
        assert_eq!(v.get("has_main"), Some(&Value::Bool(false)));
        assert_eq!(v.get("top_level"), Some(&Value::strings(["X"])));
        assert_eq!(v.get("errors"), Some(&Value::strings(Vec::<String>::new())));
    }

    #[test]
    fn main_is_a_top_level_function_only() {
        let v = run("fun funcBefore() {}\n\nfun main() {\n    println(\"x\")\n}\n");
        assert_eq!(v.get("has_main"), Some(&Value::Bool(true)));
        assert_eq!(v.get("top_level"), Some(&Value::strings(["funcBefore"])));
        let member = run(
            "package test.lib\n\nobject Constants {\n    fun main() {}\n}\n\nfun nonMain() {}\n",
        );
        assert_eq!(member.get("has_main"), Some(&Value::Bool(false)));
        assert_eq!(
            member.get("top_level"),
            Some(&Value::strings(["Constants", "nonMain"]))
        );
        let none = run("// no imports!\n");
        assert_eq!(none.get("package").unwrap().as_str(), Some(""));
        assert_eq!(none.get("has_main"), Some(&Value::Bool(false)));
    }

    #[test]
    fn top_level_identifiers_are_unique_and_cover_every_declaration_kind() {
        let v = run(
            "val a = 1\ntypealias B = String\nobject C\nclass D\nfun e() {}\nfun e(x: Int) {}\n",
        );
        assert_eq!(
            v.get("top_level"),
            Some(&Value::strings(["a", "B", "C", "D", "e"]))
        );
    }

    #[test]
    fn identifiers_are_validated_segment_by_segment() {
        assert_eq!(identifier("a.`b`.c_1").unwrap(), "a.b.c_1");
        assert_eq!(identifier("ä.ü").unwrap(), "ä.ü");
        assert_eq!(
            simple_identifier("`a b`").unwrap_err(),
            simple_identifier("`a b`").unwrap_err()
        );
        assert_eq!(
            simple_identifier("`a b`").unwrap_err(),
            r#"NewSimpleIdentifier only supports identifiers that match ^[\p{L}_][\p{L}_\d]*$; "`a b`" doesn't match"#
        );
        assert!(simple_identifier("1a").is_err());
        assert!(
            simple_identifier("a\u{0663}").is_err(),
            "\\d is ASCII, as in Go"
        );
    }

    #[test]
    fn syntax_errors_render_their_line() {
        let v = run("package a\n\nfun f( {\n");
        let Some(Value::List(errs)) = v.get("errors") else {
            panic!()
        };
        assert!(!errs.is_empty(), "{v:?}");
        let first = errs[0].as_str().unwrap();
        assert!(first.starts_with("     "), "{first}");
        assert!(first.contains('^'), "{first}");
    }

    #[test]
    fn error_lines_are_rendered_as_the_reference_renders_them() {
        assert_eq!(
            error_at(b"ab\ncd ef\ngh", 1, 3, 6),
            "     2: cd ef\n           ^"
        );
        assert_eq!(error_at(b"x", 0, 0, 0), "     1: x\n        ^");
    }
}
