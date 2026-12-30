//! `yaml_document`: the first document of a YAML file, its scalars strings or
//! typed.
//!
//! The kind takes one argument, `strings` or `typed`. With `strings`,
//! scalars keep their text, whatever type a schema would resolve them to:
//! the file is read the way Go's `yaml.v2` decodes it into string fields,
//! where `1.10` stays `"1.10"` and `yes` stays `"yes"`. A plain scalar that
//! is empty, `~` or `null` in any of YAML 1.1's spellings is None.
//!
//! With `typed`, scalars take the YAML 1.2 core types as aspect-gazelle's
//! `YamlQuery` gives them (yq over `go.yaml.in/yaml/v4`): a plain scalar
//! resolves as that library resolves it, to None (empty, `~`, `null`, `Null`,
//! `NULL`), a bool (`true`, `True`, `TRUE` and the `false` spellings), an
//! int or a float, else a string, and yq then reads the int or float from the
//! scalar's text: an int is base 10, or hex after `0x`, octal after `0o`,
//! with `_` ignored, and a float is its text as Go parses one, a text it
//! cannot read staying a string (`0b11`, `1_0.5`, `.inf`). A quoted or block
//! scalar is a string; a core tag (`!!str`, `!!int`, `!!float`, `!!bool`,
//! `!!null`) reads the scalar as that type, `!!bool` true for `y`, `yes`,
//! `on` or `true` in any case; a tag of the document's own resolves the
//! scalar as a plain one. A mapping key is the text of its value as Go's
//! `fmt.Sprint` prints it (`1.5`, `true`, `<nil>`).
//!
//! Either way aliases repeat their anchor's value, a repeated key keeps its
//! last value and a key that is not a scalar is left out.
//!
//! The result, schema version 2, is a record:
//!
//! | field | value |
//! | --- | --- |
//! | `value` | the document: mappings are dicts in file order, sequences lists, scalars strings or None, or with `typed` also bools, ints and floats; None for an empty file or one that does not parse |
//! | `error` | why it does not parse, or `""` |

use std::collections::BTreeMap;
use std::sync::Arc;

use yaml_rust::parser::{Event, EventReceiver, Parser};
use yaml_rust::scanner::{TScalarStyle, TokenType};

use crate::grammar::Source;
use crate::registry::{Kind, Run};
use crate::value::{Float, Value, go_float};

/// `generate.extract.yaml_document`.
pub struct YamlDocument;

impl Kind for YamlDocument {
    fn id(&self) -> &'static str {
        "yaml_document"
    }

    fn version(&self) -> u32 {
        2
    }

    fn arity(&self) -> usize {
        1
    }

    fn compile(&self, args: &[String]) -> Result<Arc<dyn Run>, String> {
        match args[0].as_str() {
            "strings" => Ok(Arc::new(Document { typed: false })),
            "typed" => Ok(Arc::new(Document { typed: true })),
            other => Err(format!("{other:?} is neither `strings` nor `typed`")),
        }
    }
}

/// A compiled `yaml_document`.
struct Document {
    typed: bool,
}

impl Run for Document {
    fn run(&self, source: &Source) -> Result<Value, String> {
        let text = String::from_utf8_lossy(source.content());
        let read = if self.typed {
            typed_documents(&text)
        } else {
            documents(&text, false)
        };
        let (value, error) = match read {
            Ok(docs) => (
                docs.into_iter().next().unwrap_or(Value::None),
                String::new(),
            ),
            Err(e) => (Value::None, e),
        };
        Ok(Value::record([
            ("value", value),
            ("error", Value::String(error)),
        ]))
    }
}

/// The documents of `text`, read as `yaml_document` reads one: every
/// document when `all`, else the first. The YAML reading `pnpm_lock` shares.
pub(crate) fn documents(text: &str, all: bool) -> Result<Vec<Value>, String> {
    let mut b = Builder::default();
    Parser::new(text.chars())
        .load(&mut b, all)
        .map_err(|e| e.to_string())?;
    Ok(b.docs)
}

/// The first document of `text` with typed scalars.
fn typed_documents(text: &str) -> Result<Vec<Value>, String> {
    let mut b = Builder {
        typed: true,
        ..Builder::default()
    };
    Parser::new(text.chars())
        .load(&mut b, false)
        .map_err(|e| e.to_string())?;
    Ok(b.docs)
}

/// What a scalar's tag asks for.
enum Tag<'a> {
    /// No tag.
    None,
    /// `!!<name>`, or its verbatim `!<tag:yaml.org,2002:<name>>`.
    Core(&'a str),
    /// `!`, which makes the scalar a string.
    NonSpecific,
    /// A tag of the document's own.
    Local,
}

fn tag(token: &Option<TokenType>) -> Tag<'_> {
    match token {
        Some(TokenType::Tag(handle, suffix)) => match (handle.as_str(), suffix.as_str()) {
            ("!!", name) => Tag::Core(name),
            ("", "!") => Tag::NonSpecific,
            ("", verbatim) => verbatim
                .strip_prefix("tag:yaml.org,2002:")
                .map_or(Tag::Local, Tag::Core),
            _ => Tag::Local,
        },
        _ => Tag::None,
    }
}

/// A typed scalar, as aspect-gazelle's `YamlQuery` gives it.
fn typed_scalar(text: &str, style: TScalarStyle, tag: Tag) -> Value {
    let string = || Value::String(text.to_owned());
    match tag {
        Tag::Core("str") | Tag::NonSpecific => string(),
        Tag::Core("int") => yq_int(text).map_or_else(string, Value::Int),
        Tag::Core("float") => go_parse_float(text).map_or_else(string, Value::Float),
        Tag::Core("bool") => Value::Bool(
            ["y", "yes", "on", "true"]
                .iter()
                .any(|t| text.eq_ignore_ascii_case(t)),
        ),
        Tag::Core("null") => Value::None,
        Tag::Core(_) => string(),
        Tag::Local if text.is_empty() => string(),
        Tag::Local => resolve(text),
        Tag::None if style != TScalarStyle::Plain => string(),
        Tag::None => resolve(text),
    }
}

/// A plain scalar resolved as `go.yaml.in/yaml/v4` resolves it, then read as
/// yq reads the type it resolved to.
fn resolve(text: &str) -> Value {
    let string = || Value::String(text.to_owned());
    match text {
        "" | "~" | "null" | "Null" | "NULL" => return Value::None,
        "true" | "True" | "TRUE" => return Value::Bool(true),
        "false" | "False" | "FALSE" => return Value::Bool(false),
        // yaml/v4 resolves these to floats, which Go's ParseFloat cannot
        // read back, so yq keeps their text.
        ".nan" | ".NaN" | ".NAN" | ".inf" | ".Inf" | ".INF" | "+.inf" | "+.Inf" | "+.INF"
        | "-.inf" | "-.Inf" | "-.INF" => return string(),
        "-0" | "-0.0" => return Value::Float(Float::new(-0.0).expect("finite")),
        _ => {}
    }
    match text.as_bytes()[0] {
        b'.' => go_parse_float(text).map_or_else(string, Value::Float),
        b'+' | b'-' | b'0'..=b'9' => {
            let plain = text.replace('_', "");
            if go_int_base0(&plain) {
                yq_int(text).map_or_else(string, Value::Int)
            } else if is_yaml_float(&plain) && go_parse_float(&plain).is_some() {
                go_parse_float(text).map_or_else(string, Value::Float)
            } else {
                string()
            }
        }
        _ => string(),
    }
}

/// Whether Go's `strconv.ParseInt(s, 0, 64)` or `ParseUint(s, 0, 64)` reads
/// `s`: an optional sign (`ParseInt` only), then `0x`, `0o` or `0b` and
/// digits of that base, `0` and octal digits, or decimal digits.
fn go_int_base0(s: &str) -> bool {
    let (negative, signed, rest) = match s.as_bytes().first() {
        Some(b'-') => (true, true, &s[1..]),
        Some(b'+') => (false, true, &s[1..]),
        _ => (false, false, s),
    };
    let lower = rest.to_ascii_lowercase();
    let (radix, digits) = if let Some(d) = lower.strip_prefix("0x") {
        (16, d)
    } else if let Some(d) = lower.strip_prefix("0o") {
        (8, d)
    } else if let Some(d) = lower.strip_prefix("0b") {
        (2, d)
    } else if lower.len() > 1 && lower.starts_with('0') {
        (8, &lower[1..])
    } else {
        (10, lower.as_str())
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return false;
    }
    let Ok(n) = u128::from_str_radix(digits, radix) else {
        return false;
    };
    match (signed, negative) {
        (_, true) => n <= 1 << 63,
        (true, false) => n < 1 << 63,
        (false, false) => n <= u64::MAX as u128,
    }
}

/// yq's `parseInt64`: `_` dropped, then hex after `0x` or `0X`, octal after
/// `0o`, else base 10, each with an optional sign.
fn yq_int(text: &str) -> Option<i64> {
    let s = text.replace('_', "");
    if let Some(d) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        i64::from_str_radix(d, 16).ok()
    } else if let Some(d) = s.strip_prefix("0o") {
        i64::from_str_radix(d, 8).ok()
    } else {
        s.parse().ok()
    }
}

/// yaml/v4's `yamlStyleFloat`:
/// `^[-+]?(?:\.[0-9]+|[0-9]+(?:\.[0-9]*)?)(?:[eE][-+]?[0-9]+)?$`.
fn is_yaml_float(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = usize::from(matches!(b.first(), Some(b'-' | b'+')));
    let digits = |i: &mut usize| {
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        *i - start
    };
    if b.get(i) == Some(&b'.') {
        i += 1;
        if digits(&mut i) == 0 {
            return false;
        }
    } else {
        if digits(&mut i) == 0 {
            return false;
        }
        if b.get(i) == Some(&b'.') {
            i += 1;
            digits(&mut i);
        }
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(b.get(i), Some(b'-' | b'+')) {
            i += 1;
        }
        if digits(&mut i) == 0 {
            return false;
        }
    }
    i == b.len()
}

/// A finite float as Go's `strconv.ParseFloat(s, 64)` reads a decimal one:
/// no `_`, and a value too large for a float is no float.
fn go_parse_float(s: &str) -> Option<Float> {
    if s.contains('_')
        || s.chars()
            .any(|c| c.is_ascii_alphabetic() && !matches!(c, 'e' | 'E'))
    {
        return None;
    }
    s.parse::<f64>().ok().and_then(Float::new)
}

/// A typed value's text as Go's `fmt.Sprint` prints it, for a mapping key.
fn key_text(v: &Value, text: &str) -> Option<String> {
    Some(match v {
        Value::None => "<nil>".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => go_float(f.get()),
        Value::String(_) => text.to_owned(),
        Value::List(_) | Value::Record(_) | Value::Map(_) => return None,
    })
}

/// A container being built: a sequence, or a mapping with the key whose value
/// comes next.
enum Open {
    Seq(usize, Vec<Value>),
    Map(usize, Vec<(String, Value)>, Option<Option<String>>),
}

#[derive(Default)]
struct Builder {
    typed: bool,
    stack: Vec<Open>,
    anchors: BTreeMap<usize, Value>,
    root: Option<Value>,
    docs: Vec<Value>,
}

fn is_null(text: &str, style: TScalarStyle) -> bool {
    style == TScalarStyle::Plain && matches!(text, "" | "~" | "null" | "Null" | "NULL")
}

impl Builder {
    /// Places a finished node in its container, `text` being its scalar text
    /// when it is one, for use as a mapping key.
    fn place(&mut self, v: Value, anchor: usize, text: Option<String>) {
        if anchor > 0 {
            self.anchors.insert(anchor, v.clone());
        }
        match self.stack.last_mut() {
            None => {
                if self.root.is_none() {
                    self.root = Some(v);
                }
            }
            Some(Open::Seq(_, items)) => items.push(v),
            Some(Open::Map(_, entries, key)) => match key.take() {
                None => *key = Some(text),
                Some(None) => {}
                Some(Some(k)) => {
                    entries.retain(|(e, _)| *e != k);
                    entries.push((k, v));
                }
            },
        }
    }
}

impl EventReceiver for Builder {
    fn on_event(&mut self, ev: Event) {
        match ev {
            Event::Scalar(text, style, anchor, token) => {
                if self.typed {
                    let v = typed_scalar(&text, style, tag(&token));
                    let key = key_text(&v, &text);
                    self.place(v, anchor, key);
                    return;
                }
                let v = if is_null(&text, style) {
                    Value::None
                } else {
                    Value::String(text.clone())
                };
                self.place(v, anchor, Some(text));
            }
            Event::Alias(id) => {
                let v = self.anchors.get(&id).cloned().unwrap_or(Value::None);
                let text = if self.typed {
                    v.as_str()
                        .map_or_else(|| key_text(&v, ""), |s| Some(s.to_owned()))
                } else {
                    v.as_str().map(str::to_owned)
                };
                self.place(v, 0, text);
            }
            Event::DocumentStart => {
                self.root = None;
                self.anchors.clear();
            }
            Event::DocumentEnd => self.docs.push(self.root.take().unwrap_or(Value::None)),
            Event::SequenceStart(anchor) => self.stack.push(Open::Seq(anchor, Vec::new())),
            Event::MappingStart(anchor) => self.stack.push(Open::Map(anchor, Vec::new(), None)),
            Event::SequenceEnd | Event::MappingEnd => match self.stack.pop() {
                Some(Open::Seq(anchor, items)) => self.place(Value::List(items), anchor, None),
                Some(Open::Map(anchor, entries, _)) => {
                    self.place(Value::Map(entries), anchor, None)
                }
                None => {}
            },
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_as(mode: &str, src: &str) -> Value {
        YamlDocument
            .compile(&[mode.to_owned()])
            .unwrap()
            .run(&Source::new(src.as_bytes()))
            .unwrap()
    }

    fn run(src: &str) -> Value {
        run_as("strings", src)
    }

    fn float(f: f64) -> Value {
        Value::Float(Float::new(f).unwrap())
    }

    #[test]
    fn typed_scalars_take_the_core_types_yq_gives_them() {
        let doc = run_as(
            "typed",
            "a: 8080\nb: 1.5\nc: 1000000.0\nd: true\ne: TRUE\nf: yes\ng: null\nh: \"42\"\n\
             i: 0x1F\nj: 0o17\nk: 017\nl: 0b101\nm: 1_000\nn: +5\no: 1.10\np: 2024-01-02\n\
             q: .inf\nr: !!str 12\ns: !!int \"12\"\nt: !!bool on\nu: 08\nv: 99999999999999999999\n\
             w: .5\nx: 1_0.5\ny: -0\nz: 'true'\naa: |\n  7\nab: 18446744073709551615\n",
        );
        let doc = doc.get("value").unwrap();
        let s = |v: &str| Value::String(v.into());
        for (key, want) in [
            ("a", Value::Int(8080)),
            ("b", float(1.5)),
            ("c", float(1e6)),
            ("d", Value::Bool(true)),
            ("e", Value::Bool(true)),
            ("f", s("yes")),
            ("g", Value::None),
            ("h", s("42")),
            ("i", Value::Int(31)),
            ("j", Value::Int(15)),
            ("k", Value::Int(17)),
            ("l", s("0b101")),
            ("m", Value::Int(1000)),
            ("n", Value::Int(5)),
            ("o", float(1.1)),
            ("p", s("2024-01-02")),
            ("q", s(".inf")),
            ("r", s("12")),
            ("s", Value::Int(12)),
            ("t", Value::Bool(true)),
            ("u", float(8.0)),
            ("v", float(1e20)),
            ("w", float(0.5)),
            ("x", s("1_0.5")),
            ("y", float(-0.0)),
            ("z", s("true")),
            ("aa", s("7\n")),
            ("ab", s("18446744073709551615")),
        ] {
            assert_eq!(doc.get(key), Some(&want), "{key}");
        }
    }

    #[test]
    fn typed_keys_are_their_values_as_go_prints_them() {
        let doc = run_as("typed", "1.50: a\n0x10: b\ntrue: c\n~: d\nx: e\n");
        let Some(Value::Map(entries)) = doc.get("value") else {
            panic!("{doc:?}");
        };
        let keys: Vec<_> = entries.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["1.5", "16", "true", "<nil>", "x"]);
    }

    #[test]
    fn modes_are_strings_or_typed() {
        assert!(YamlDocument.compile(&["ints".to_owned()]).is_err());
        assert_eq!(
            run_as("strings", "a: 1\n").get("value").unwrap().get("a"),
            Some(&Value::String("1".into()))
        );
    }

    #[test]
    fn scalars_keep_their_text() {
        let v = run(
            "manifest:\n  modules_mapping:\n    yaml: PyYAML\n    v: 1.10\n    on: yes\n  pip_repository:\n    name: pip\n  empty:\n  list: [a, ~, 'null']\n",
        );
        let doc = v.get("value").unwrap().get("manifest").unwrap();
        let mapping = doc.get("modules_mapping").unwrap();
        assert_eq!(mapping.get("yaml"), Some(&Value::String("PyYAML".into())));
        assert_eq!(mapping.get("v"), Some(&Value::String("1.10".into())));
        assert_eq!(mapping.get("on"), Some(&Value::String("yes".into())));
        assert_eq!(
            doc.get("pip_repository").unwrap().get("name"),
            Some(&Value::String("pip".into()))
        );
        assert_eq!(doc.get("empty"), Some(&Value::None));
        assert_eq!(
            doc.get("list"),
            Some(&Value::List(vec![
                Value::String("a".into()),
                Value::None,
                Value::String("null".into())
            ]))
        );
        assert_eq!(v.get("error"), Some(&Value::String(String::new())));
    }

    #[test]
    fn aliases_repeated_keys_and_errors() {
        let v = run("a: &x [1]\nb: *x\nc: 1\nc: 2\n");
        let doc = v.get("value").unwrap();
        assert_eq!(doc.get("b"), doc.get("a"));
        assert_eq!(doc.get("c"), Some(&Value::String("2".into())));
        let bad = run("a: [\n");
        assert_eq!(bad.get("value"), Some(&Value::None));
        assert!(!bad.get("error").unwrap().as_str().unwrap().is_empty());
        assert_eq!(run("").get("value"), Some(&Value::None));
    }
}
