//! The JSON kinds.
//!
//! `jsonc`: a JSON document that may hold comments and trailing commas, read
//! as aspect-gazelle reads `tsconfig.json` and `package.json`: through
//! `github.com/goexlib/jsonc`'s `Strip`, then a JSON parser.
//!
//! `Strip` drops whitespace outside strings, `//` comments up to the end of
//! the line, `/* */` comments, a `/` that starts neither, and every comma
//! that only whitespace and a comment separate from a `}` or `]`. Whatever
//! remains must be one JSON value.
//!
//! `json_document`: a strict JSON document, as Go's `encoding/json` accepts
//! one: no comments or trailing commas, and invalid UTF-8 read as U+FFFD.
//! An object is a record whose one field, `entries`, lists its `[key, value]`
//! pairs in file order, every occurrence of a repeated key included: Go's
//! decoder decodes each occurrence in turn into the field its key folds onto,
//! so an earlier one can merge into what a later one leaves, or fail on its
//! type.
//!
//! The result of either is a record, schema version 1 for `jsonc` and 2 for
//! `json_document`:
//!
//! | field | value |
//! | --- | --- |
//! | `value` | the document: objects are dicts for `jsonc` (keys sorted, a repeated key keeping its last value) and records of `entries` for `json_document`, arrays lists, numbers ints when they are integers that fit 64 bits and otherwise their text, or None when it does not parse |
//! | `error` | why it does not parse, or `""` |

use std::fmt;
use std::sync::Arc;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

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

/// `orion.extract.json_document`.
pub struct JsonDocument;

impl Kind for JsonDocument {
    fn id(&self) -> &'static str {
        "json_document"
    }

    fn version(&self) -> u32 {
        2
    }

    fn arity(&self) -> usize {
        0
    }

    fn compile(&self, _args: &[String]) -> Result<Arc<dyn Run>, String> {
        Ok(Arc::new(JsonDocument))
    }
}

impl Run for JsonDocument {
    fn run(&self, source: &Source) -> Result<Value, String> {
        let text = String::from_utf8_lossy(source.content());
        let (value, error) = match serde_json::from_str::<Ordered>(&text) {
            Ok(Ordered(v)) => (v, String::new()),
            Err(e) => (Value::None, e.to_string()),
        };
        Ok(Value::record([
            ("value", value),
            ("error", Value::String(error)),
        ]))
    }
}

/// A JSON value whose objects are records of their `[key, value]` entries in
/// file order, as `json_document` returns it.
struct Ordered(Value);

impl<'de> Deserialize<'de> for Ordered {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(OrderedVisitor)
    }
}

struct OrderedVisitor;

impl<'de> Visitor<'de> for OrderedVisitor {
    type Value = Ordered;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_unit<E>(self) -> Result<Ordered, E> {
        Ok(Ordered(Value::None))
    }

    fn visit_bool<E>(self, b: bool) -> Result<Ordered, E> {
        Ok(Ordered(Value::Bool(b)))
    }

    fn visit_i64<E>(self, n: i64) -> Result<Ordered, E> {
        Ok(Ordered(Value::Int(n)))
    }

    fn visit_u64<E>(self, n: u64) -> Result<Ordered, E> {
        Ok(Ordered(
            i64::try_from(n).map_or_else(|_| Value::String(n.to_string()), Value::Int),
        ))
    }

    fn visit_f64<E>(self, n: f64) -> Result<Ordered, E> {
        let text = serde_json::Number::from_f64(n).map_or_else(|| n.to_string(), |x| x.to_string());
        Ok(Ordered(Value::String(text)))
    }

    fn visit_str<E>(self, s: &str) -> Result<Ordered, E> {
        Ok(Ordered(Value::String(s.to_owned())))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Ordered, A::Error> {
        let mut items = Vec::new();
        while let Some(Ordered(v)) = seq.next_element()? {
            items.push(v);
        }
        Ok(Ordered(Value::List(items)))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Ordered, A::Error> {
        let mut entries = Vec::new();
        while let Some((k, Ordered(v))) = map.next_entry::<String, Ordered>()? {
            entries.push(Value::List(vec![Value::String(k), v]));
        }
        Ok(Ordered(Value::record([("entries", Value::List(entries))])))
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

    fn strict(s: &str) -> Value {
        JsonDocument.run(&Source::new(s.as_bytes())).unwrap()
    }

    fn object(entries: Vec<(&str, Value)>) -> Value {
        Value::record([(
            "entries",
            Value::List(
                entries
                    .into_iter()
                    .map(|(k, v)| Value::List(vec![Value::String(k.into()), v]))
                    .collect(),
            ),
        )])
    }

    #[test]
    fn json_document_keeps_every_key_in_file_order() {
        let v = strict(
            "{\"b\": 1, \"a\": [true, null, 1.5], \"b\": {\"c\": \"x\"}, \"B\": 18446744073709551615}",
        );
        assert_eq!(v.get("error"), Some(&Value::String(String::new())));
        assert_eq!(
            v.get("value"),
            Some(&object(vec![
                ("b", Value::Int(1)),
                (
                    "a",
                    Value::List(vec![
                        Value::Bool(true),
                        Value::None,
                        Value::String("1.5".into())
                    ])
                ),
                ("b", object(vec![("c", Value::String("x".into()))])),
                ("B", Value::String("18446744073709551615".into())),
            ]))
        );
        assert_eq!(strict("{}").get("value"), Some(&object(vec![])));
    }

    #[test]
    fn json_document_refuses_what_jsonc_strips() {
        for bad in ["{\"a\": 1,}", "// c\n{}", "{} x", "\u{feff}{}"] {
            let v = strict(bad);
            assert_eq!(v.get("value"), Some(&Value::None), "{bad}");
            assert_ne!(v.get("error"), Some(&Value::String(String::new())), "{bad}");
        }
        assert_eq!(strict(" null ").get("value"), Some(&Value::None));
        assert_eq!(
            strict(" null ").get("error"),
            Some(&Value::String(String::new()))
        );
    }
}
