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
//! one: no comments or trailing commas, and in a string each byte of invalid
//! UTF-8 and each `\u` escape of a UTF-16 surrogate that does not pair with
//! the escape after it read as U+FFFD. An object is a record whose one field,
//! `entries`, lists its `[key, value]` pairs in file order, every occurrence
//! of a repeated key included: Go's decoder decodes each occurrence in turn
//! into the field its key folds onto, so a later one merges into what an
//! earlier one set, and an earlier one can fail on its type. A number is an
//! int when it fits a signed 64-bit integer and otherwise a record whose one
//! field, `number`, is its text, so a reader tells it from a string, as Go's
//! decoder refuses a number for a string field.
//!
//! The result of either is a record, schema version 1 for `jsonc` and 3 for
//! `json_document`:
//!
//! | field | value |
//! | --- | --- |
//! | `value` | the document: objects are dicts for `jsonc` (keys sorted, a repeated key keeping its last value) and records of `entries` for `json_document`, arrays lists, numbers ints when they fit a signed 64-bit integer and otherwise their text for `jsonc` and records of their `number` text for `json_document`, or None when it does not parse |
//! | `error` | why it does not parse, or `""` |

use std::fmt;
use std::sync::Arc;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

use crate::grammar::Source;
use crate::registry::{Kind, Run};
use crate::value::Value;

/// `generate.extract.jsonc`.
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

/// `generate.extract.json_document`.
pub struct JsonDocument;

impl Kind for JsonDocument {
    fn id(&self) -> &'static str {
        "json_document"
    }

    fn version(&self) -> u32 {
        3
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
        let (value, error) = match serde_json::from_str::<Ordered>(&go_strings(source.content())) {
            Ok(Ordered(v)) => (v, String::new()),
            Err(e) => (Value::None, e.to_string()),
        };
        Ok(Value::record([
            ("value", value),
            ("error", Value::String(error)),
        ]))
    }
}

/// The JSON text `b` with its strings as Go's `encoding/json` reads them: each
/// byte of invalid UTF-8 is U+FFFD, and so is each `\u` escape of a surrogate
/// that is not a high one followed by a `\u` escape of a low one, which
/// serde_json refuses. Outside strings an invalid byte is U+FFFD too, which no
/// JSON value accepts, as Go refuses the byte.
fn go_strings(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len());
    let mut in_string = false;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c >= 0x80 {
            let width = match c {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => 0,
            };
            match b
                .get(i..i + width)
                .and_then(|r| std::str::from_utf8(r).ok())
            {
                Some(r) if width > 0 => {
                    out.push_str(r);
                    i += width;
                }
                _ => {
                    out.push('\u{fffd}');
                    i += 1;
                }
            }
            continue;
        }
        if in_string && c == b'\\' {
            match escaped_unit(b, i) {
                Some(0xd800..=0xdbff)
                    if matches!(escaped_unit(b, i + 6), Some(0xdc00..=0xdfff)) =>
                {
                    out.push_str(std::str::from_utf8(&b[i..i + 12]).unwrap());
                    i += 12;
                }
                Some(0xd800..=0xdfff) => {
                    out.push_str("\\ufffd");
                    i += 6;
                }
                _ => {
                    out.push('\\');
                    i += 1;
                    if i < b.len() && b[i] < 0x80 {
                        out.push(b[i] as char);
                        i += 1;
                    }
                }
            }
            continue;
        }
        if c == b'"' {
            in_string = !in_string;
        }
        out.push(c as char);
        i += 1;
    }
    out
}

/// The UTF-16 code unit of the `\uXXXX` escape at `b[i..]`, if there is one.
fn escaped_unit(b: &[u8], i: usize) -> Option<u32> {
    let e = b.get(i..i + 6)?;
    if !e.starts_with(b"\\u") || !e[2..].iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u32::from_str_radix(std::str::from_utf8(&e[2..]).ok()?, 16).ok()
}

/// A JSON value as `json_document` returns it: objects are records of their
/// `[key, value]` entries in file order, and numbers that are not `i64`s are
/// records of their text.
///
/// Under serde_json's `arbitrary_precision` feature, which this crate enables
/// and starlark enables in the engine, a number that is neither an `i64` nor a
/// `u64` reaches the visitor as a map of [`NUMBER_TOKEN`] to its text as
/// written. serde_json hands that text to the value's visitor as an owned
/// `String` (`visit_string`), while a string written in the file arrives
/// borrowed or copied (`visit_borrowed_str`, `visit_str`), so [`TokenValue`]
/// tells a number from an object written with that key, which stays an
/// object.
struct Ordered(Value);

/// The key of serde_json's `arbitrary_precision` number map.
const NUMBER_TOKEN: &str = "$serde_json::private::Number";

/// The `json_document` value of a number that is not an `i64`.
fn number(text: String) -> Ordered {
    Ordered(Value::record([("number", Value::String(text))]))
}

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
        Ok(i64::try_from(n).map_or_else(|_| number(n.to_string()), |i| Ordered(Value::Int(i))))
    }

    fn visit_f64<E>(self, n: f64) -> Result<Ordered, E> {
        Ok(number(
            serde_json::Number::from_f64(n).map_or_else(|| n.to_string(), |x| x.to_string()),
        ))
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
        while let Some(k) = map.next_key::<String>()? {
            let v = if entries.is_empty() && k == NUMBER_TOKEN {
                match map.next_value_seed(TokenValue)? {
                    Token::Number(text) => return Ok(number(text)),
                    Token::Value(v) => v,
                }
            } else {
                map.next_value::<Ordered>()?.0
            };
            entries.push((k, v));
        }
        let entries = entries
            .into_iter()
            .map(|(k, v)| Value::List(vec![Value::String(k), v]))
            .collect();
        Ok(Ordered(Value::record([("entries", Value::List(entries))])))
    }
}

/// The value of a [`NUMBER_TOKEN`] key that opens a map: a number's text when
/// serde_json hands it over as an owned `String`, as only its number map does,
/// and otherwise the value as [`Ordered`] reads it.
struct TokenValue;

enum Token {
    Number(String),
    Value(Value),
}

impl From<Ordered> for Token {
    fn from(Ordered(v): Ordered) -> Token {
        Token::Value(v)
    }
}

impl<'de> serde::de::DeserializeSeed<'de> for TokenValue {
    type Value = Token;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Token, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for TokenValue {
    type Value = Token;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_string<E: serde::de::Error>(self, text: String) -> Result<Token, E> {
        Ok(Token::Number(text))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Token, E> {
        OrderedVisitor.visit_unit().map(Token::from)
    }

    fn visit_bool<E: serde::de::Error>(self, b: bool) -> Result<Token, E> {
        OrderedVisitor.visit_bool(b).map(Token::from)
    }

    fn visit_i64<E: serde::de::Error>(self, n: i64) -> Result<Token, E> {
        OrderedVisitor.visit_i64(n).map(Token::from)
    }

    fn visit_u64<E: serde::de::Error>(self, n: u64) -> Result<Token, E> {
        OrderedVisitor.visit_u64(n).map(Token::from)
    }

    fn visit_f64<E: serde::de::Error>(self, n: f64) -> Result<Token, E> {
        OrderedVisitor.visit_f64(n).map(Token::from)
    }

    fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<Token, E> {
        OrderedVisitor.visit_str(s).map(Token::from)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Token, A::Error> {
        OrderedVisitor.visit_seq(seq).map(Token::from)
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Token, A::Error> {
        OrderedVisitor.visit_map(map).map(Token::from)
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

    fn num(text: &str) -> Value {
        Value::record([("number", Value::String(text.into()))])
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
                    Value::List(vec![Value::Bool(true), Value::None, num("1.5")])
                ),
                ("b", object(vec![("c", Value::String("x".into()))])),
                ("B", num("18446744073709551615")),
            ]))
        );
        assert_eq!(strict("{}").get("value"), Some(&object(vec![])));
    }

    #[test]
    fn json_document_reads_other_numbers_as_records_of_their_text() {
        let v = strict(
            r#"{"f": 1.5, "l": [2.5, {"e": 1e2}], "u": 18446744073709551616, "n": -9223372036854775809, "z": -0.0, "i": -9223372036854775808, "s": "1.5"}"#,
        );
        assert_eq!(v.get("error"), Some(&Value::String(String::new())));
        assert_eq!(
            v.get("value"),
            Some(&object(vec![
                ("f", num("1.5")),
                (
                    "l",
                    Value::List(vec![num("2.5"), object(vec![("e", num("1e2"))])])
                ),
                ("u", num("18446744073709551616")),
                ("n", num("-9223372036854775809")),
                ("z", num("-0.0")),
                ("i", Value::Int(i64::MIN)),
                ("s", Value::String("1.5".into())),
            ]))
        );
        let token = strict(r#"{"$serde_json::private::Number": {}}"#);
        assert_eq!(
            token.get("value"),
            Some(&object(vec![(NUMBER_TOKEN, object(vec![]))]))
        );
    }

    #[test]
    fn json_document_reads_an_object_of_the_number_token_key_as_an_object() {
        let v = strict(
            r#"{"n": 1.5, "s": {"$serde_json::private::Number": "x"}, "e": {"$serde_json::private::Number": "1\n5"}, "f": {"$serde_json::private::Number": 2.5}, "t": {"$serde_json::private::Number": "1.5", "a": 1}}"#,
        );
        assert_eq!(v.get("error"), Some(&Value::String(String::new())));
        assert_eq!(
            v.get("value"),
            Some(&object(vec![
                ("n", num("1.5")),
                ("s", object(vec![(NUMBER_TOKEN, Value::String("x".into()))])),
                (
                    "e",
                    object(vec![(NUMBER_TOKEN, Value::String("1\n5".into()))])
                ),
                ("f", object(vec![(NUMBER_TOKEN, num("2.5"))])),
                (
                    "t",
                    object(vec![
                        (NUMBER_TOKEN, Value::String("1.5".into())),
                        ("a", Value::Int(1)),
                    ])
                ),
            ]))
        );
    }

    fn strict_bytes(b: &[u8]) -> Value {
        JsonDocument.run(&Source::new(b)).unwrap()
    }

    fn name(v: &Value) -> Option<&str> {
        match v.get("value")?.get("entries")? {
            Value::List(entries) => match entries.first()? {
                Value::List(pair) => pair.get(1)?.as_str(),
                _ => None,
            },
            _ => None,
        }
    }

    #[test]
    fn json_document_reads_unpaired_surrogates_as_go_does() {
        for (escaped, want) in [
            (r"\ud800", "\u{fffd}"),
            (r"\udc00", "\u{fffd}"),
            (r"\ud800\udc00", "\u{10000}"),
            (r"\uDBFF\uDFFF", "\u{10ffff}"),
            (r"\udc00\ud800", "\u{fffd}\u{fffd}"),
            (r"\ud800\u0041", "\u{fffd}A"),
            (r"\ud800x", "\u{fffd}x"),
            (r"\ud800\ud800\udc00", "\u{fffd}\u{10000}"),
            (r"\ud800\\", "\u{fffd}\\"),
            (r"\\ud800", "\\ud800"),
            (r"a\u00e9\n", "a\u{e9}\n"),
        ] {
            let v = strict(&format!("{{\"name\": \"{escaped}\"}}"));
            assert_eq!(name(&v), Some(want), "{escaped}");
        }
    }

    #[test]
    fn json_document_reads_each_invalid_utf8_byte_as_go_does() {
        let v =
            strict_bytes(b"{\"name\": \"a\xe2\x82b\xffc\xed\xa0\x80d\xc0\xaf\xf0\x9f\x98\x80\"}");
        assert_eq!(
            name(&v),
            Some("a\u{fffd}\u{fffd}b\u{fffd}c\u{fffd}\u{fffd}\u{fffd}d\u{fffd}\u{fffd}\u{1f600}")
        );
        for bad in [
            &b"{\"name\": 1}\xff"[..],
            b"{\"name\": \xff}",
            b"\xef\xbb\xbf{}",
        ] {
            let v = strict_bytes(bad);
            assert_eq!(v.get("value"), Some(&Value::None), "{bad:?}");
        }
        for bad in [r#"{"name": "\ud800\uZZZZ"}"#, r#"{"name": "\q"}"#] {
            assert_eq!(strict(bad).get("value"), Some(&Value::None), "{bad}");
        }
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
