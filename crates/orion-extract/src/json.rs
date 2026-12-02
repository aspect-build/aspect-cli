//! `jsonc`: a JSON document that may hold comments and trailing commas, read
//! as aspect-gazelle reads `tsconfig.json` and `package.json`: through
//! `github.com/goexlib/jsonc`'s `Strip`, then a JSON parser.
//!
//! `Strip` drops whitespace outside strings, `//` comments up to the end of
//! the line, `/* */` comments, a `/` that starts neither, and every comma
//! that only whitespace and a comment separate from a `}` or `]`. Whatever
//! remains must be one JSON value.
//!
//! The result, schema version 1, is a record:
//!
//! | field | value |
//! | --- | --- |
//! | `value` | the document: objects are dicts (keys sorted; a repeated key keeps its last value), arrays lists, numbers ints when they are integers that fit 64 bits and otherwise their text, or None when it does not parse |
//! | `error` | why it does not parse, or `""` |

use std::sync::Arc;

use crate::grammar::Source;
use crate::registry::{Kind, Run};
use crate::value::Value;

/// `orion.extract.jsonc`.
pub struct Jsonc;

impl Kind for Jsonc {
    fn id(&self) -> &'static str {
        "jsonc"
    }

    fn version(&self) -> u32 {
        1
    }

    fn arity(&self) -> usize {
        0
    }

    fn compile(&self, _args: &[String]) -> Result<Arc<dyn Run>, String> {
        Ok(Arc::new(Jsonc))
    }
}

impl Run for Jsonc {
    fn run(&self, source: &Source) -> Result<Value, String> {
        let content = source.content();
        let (value, error) = match serde_json::from_slice::<serde_json::Value>(&strip(content)) {
            Ok(v) => (to_value(&v), String::new()),
            Err(e) => (Value::None, e.to_string()),
        };
        Ok(Value::record([
            ("value", value),
            ("error", Value::String(error)),
        ]))
    }
}

fn skip_white(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r') {
        i += 1;
    }
    i
}

fn skip_comment(b: &[u8], mut i: usize) -> usize {
    if i + 1 < b.len() {
        if b[i + 1] == b'/' {
            i += 2;
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            return (i + 1).min(b.len());
        }
        if b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            return if i + 1 < b.len() { i + 2 } else { i };
        }
    }
    i + 1
}

/// `jsonc.Strip`.
fn strip(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut i = skip_white(b, 0);
    while i < b.len() {
        match b[i] {
            b'/' => i = skip_comment(b, i),
            b'"' => {
                out.push(b'"');
                i += 1;
                while i < b.len() {
                    if b[i] == b'\\' {
                        out.push(b[i]);
                        i += 1;
                        if i < b.len() {
                            out.push(b[i]);
                            i += 1;
                        }
                    } else if b[i] == b'"' {
                        out.push(b'"');
                        i += 1;
                        break;
                    } else {
                        out.push(b[i]);
                        i += 1;
                    }
                }
            }
            b',' => {
                i = skip_white(b, i + 1);
                if i < b.len() {
                    if b[i] == b'/' {
                        i = skip_comment(b, i);
                    }
                    i = skip_white(b, i);
                    if i < b.len() && (b[i] == b'}' || b[i] == b']') {
                        continue;
                    }
                }
                out.push(b',');
            }
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

fn to_value(v: &serde_json::Value) -> Value {
    match v {
        serde_json::Value::Null => Value::None,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(n) => n
            .as_i64()
            .map_or_else(|| Value::String(n.to_string()), Value::Int),
        serde_json::Value::String(s) => Value::String(s.clone()),
        serde_json::Value::Array(items) => Value::List(items.iter().map(to_value).collect()),
        serde_json::Value::Object(m) => {
            Value::Map(m.iter().map(|(k, v)| (k.clone(), to_value(v))).collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Value {
        Jsonc.run(&Source::new(s.as_bytes())).unwrap()
    }

    #[test]
    fn comments_and_trailing_commas_are_dropped() {
        let v = parse(
            "// c\n{ /* x */ \"a\": [1, 2,], \"//\": \"x\", \"//\": \"y\", \"b\": {\"c\": true, // t\n},\n}",
        );
        assert_eq!(v.get("error"), Some(&Value::String(String::new())));
        let doc = v.get("value").unwrap();
        assert_eq!(
            doc.get("a"),
            Some(&Value::List(vec![Value::Int(1), Value::Int(2)]))
        );
        assert_eq!(doc.get("//"), Some(&Value::String("y".into())));
        assert_eq!(doc.get("b").unwrap().get("c"), Some(&Value::Bool(true)));
    }

    #[test]
    fn invalid_documents_report_an_error() {
        let v = parse("this is bad json");
        assert_eq!(v.get("value"), Some(&Value::None));
        assert_ne!(v.get("error"), Some(&Value::String(String::new())));
    }

    #[test]
    fn strings_keep_comment_markers_and_spaces() {
        let v = parse("{\"a\": \"x // y /* z */\"}");
        assert_eq!(
            v.get("value").unwrap().get("a"),
            Some(&Value::String("x // y /* z */".into()))
        );
    }
}
