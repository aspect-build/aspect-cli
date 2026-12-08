//! `toml_document`: a TOML file, untyped.
//!
//! The document is read as TOML 1.1 (`Cargo.toml`, `pyproject.toml`), the
//! way aspect-gazelle's orion reads one into a Go value before its query:
//! strings, integers and booleans keep their type, and a value Orion has no
//! type for becomes text: a float its shortest decimal form (`1.5`, `1e300`,
//! `inf`, `nan`), a date or time its RFC 3339 form.
//!
//! The result, schema version 1, is a record:
//!
//! | field | value |
//! | --- | --- |
//! | `value` | the document: tables are dicts (keys sorted), arrays lists, scalars as above; None when it does not parse |
//! | `error` | why it does not parse, with its line and column, or `""` |

use std::sync::Arc;

use crate::grammar::Source;
use crate::registry::{Kind, Run};
use crate::value::Value;

/// `generate.extract.toml_document`.
pub struct TomlDocument;

impl Kind for TomlDocument {
    fn id(&self) -> &'static str {
        "toml_document"
    }

    fn version(&self) -> u32 {
        1
    }

    fn arity(&self) -> usize {
        0
    }

    fn compile(&self, _args: &[String]) -> Result<Arc<dyn Run>, String> {
        Ok(Arc::new(TomlDocument))
    }
}

impl Run for TomlDocument {
    fn run(&self, source: &Source) -> Result<Value, String> {
        let text = String::from_utf8_lossy(source.content());
        let (value, error) = match ::toml::from_str::<::toml::Table>(&text) {
            Ok(table) => (table_value(table), String::new()),
            Err(e) => (Value::None, error_text(&text, &e)),
        };
        Ok(Value::record([
            ("value", value),
            ("error", Value::String(error)),
        ]))
    }
}

fn table_value(table: ::toml::Table) -> Value {
    Value::Map(table.into_iter().map(|(k, v)| (k, value(v))).collect())
}

fn value(v: ::toml::Value) -> Value {
    match v {
        ::toml::Value::String(s) => Value::String(s),
        ::toml::Value::Integer(i) => Value::Int(i),
        ::toml::Value::Boolean(b) => Value::Bool(b),
        ::toml::Value::Float(f) => Value::String(float_text(f)),
        ::toml::Value::Datetime(d) => Value::String(d.to_string()),
        ::toml::Value::Array(items) => Value::List(items.into_iter().map(value).collect()),
        ::toml::Value::Table(t) => table_value(t),
    }
}

/// `f` as TOML spells the special values, else its shortest decimal form.
fn float_text(f: f64) -> String {
    if f.is_nan() {
        "nan".to_owned()
    } else if f.is_infinite() {
        if f > 0.0 { "inf" } else { "-inf" }.to_owned()
    } else {
        format!("{f:?}")
    }
}

/// The parse error's message, prefixed with the 1-based line and column it
/// starts at.
fn error_text(text: &str, e: &::toml::de::Error) -> String {
    let message = e.message().trim();
    match e.span() {
        Some(span) => {
            let before = &text.as_bytes()[..span.start.min(text.len())];
            let line = before.iter().filter(|&&b| b == b'\n').count() + 1;
            let column = before.iter().rev().take_while(|&&b| b != b'\n').count() + 1;
            format!("line {line}, column {column}: {message}")
        }
        None => message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(src: &str) -> Value {
        TomlDocument
            .compile(&[])
            .unwrap()
            .run(&Source::new(src.as_bytes()))
            .unwrap()
    }

    #[test]
    fn scalars_keep_their_type_and_others_become_text() {
        let v = run(
            "imports = [\"b\", \"lib/l\"]\ntestonly = true\nn = 3\nf = 1.5\nbig = 1e300\nday = 2026-12-03\n\n[project]\nname = \"x\"\n\n[[bin]]\nname = \"a\"\n",
        );
        let doc = v.get("value").unwrap();
        assert_eq!(doc.get("imports"), Some(&Value::strings(["b", "lib/l"])));
        assert_eq!(doc.get("testonly"), Some(&Value::Bool(true)));
        assert_eq!(doc.get("n"), Some(&Value::Int(3)));
        assert_eq!(doc.get("f"), Some(&Value::String("1.5".into())));
        assert_eq!(doc.get("big"), Some(&Value::String("1e300".into())));
        assert_eq!(doc.get("day"), Some(&Value::String("2026-12-03".into())));
        assert_eq!(
            doc.get("project").unwrap().get("name"),
            Some(&Value::String("x".into()))
        );
        assert_eq!(
            doc.get("bin"),
            Some(&Value::List(vec![Value::Map(vec![(
                "name".into(),
                Value::String("a".into())
            )])]))
        );
        let Value::Map(entries) = doc else {
            panic!("{doc:?}")
        };
        let keys: Vec<&str> = entries.iter().map(|(k, _)| k.as_str()).collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
        assert_eq!(v.get("error"), Some(&Value::String(String::new())));
    }

    #[test]
    fn an_empty_file_is_an_empty_table_and_a_bad_one_an_error() {
        assert_eq!(run("").get("value"), Some(&Value::Map(Vec::new())));
        let bad = run("a = 1\na = 2\n");
        assert_eq!(bad.get("value"), Some(&Value::None));
        let error = bad.get("error").unwrap().as_str().unwrap();
        assert!(error.starts_with("line 2, column 1: "), "{error}");
    }
}
