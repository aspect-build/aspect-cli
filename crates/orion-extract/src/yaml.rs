//! `yaml_document`: the first document of a YAML file, untyped.
//!
//! Scalars keep their text, whatever type a schema would resolve them to:
//! the file is read the way Go's `yaml.v2` decodes it into string fields,
//! where `1.10` stays `"1.10"` and `yes` stays `"yes"`. A plain scalar that
//! is empty, `~` or `null` in any of YAML 1.1's spellings is None. Aliases
//! repeat their anchor's value. Mapping keys are their scalar's text, and a
//! repeated key keeps its last value; a key that is not a scalar is left out.
//!
//! The result, schema version 1, is a record:
//!
//! | field | value |
//! | --- | --- |
//! | `value` | the document: mappings are dicts in file order, sequences lists, scalars strings or None; None for an empty file or one that does not parse |
//! | `error` | why it does not parse, or `""` |

use std::collections::BTreeMap;
use std::sync::Arc;

use yaml_rust::parser::{Event, EventReceiver, Parser};
use yaml_rust::scanner::TScalarStyle;

use crate::grammar::Source;
use crate::registry::{Kind, Run};
use crate::value::Value;

/// `generate.extract.yaml_document`.
pub struct YamlDocument;

impl Kind for YamlDocument {
    fn id(&self) -> &'static str {
        "yaml_document"
    }

    fn version(&self) -> u32 {
        1
    }

    fn arity(&self) -> usize {
        0
    }

    fn compile(&self, _args: &[String]) -> Result<Arc<dyn Run>, String> {
        Ok(Arc::new(YamlDocument))
    }
}

impl Run for YamlDocument {
    fn run(&self, source: &Source) -> Result<Value, String> {
        let text = String::from_utf8_lossy(source.content());
        let (value, error) = match documents(&text, false) {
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

/// A container being built: a sequence, or a mapping with the key whose value
/// comes next.
enum Open {
    Seq(usize, Vec<Value>),
    Map(usize, Vec<(String, Value)>, Option<Option<String>>),
}

#[derive(Default)]
struct Builder {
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
            Event::Scalar(text, style, anchor, _) => {
                let v = if is_null(&text, style) {
                    Value::None
                } else {
                    Value::String(text.clone())
                };
                self.place(v, anchor, Some(text));
            }
            Event::Alias(id) => {
                let v = self.anchors.get(&id).cloned().unwrap_or(Value::None);
                let text = v.as_str().map(str::to_owned);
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

    fn run(src: &str) -> Value {
        YamlDocument
            .compile(&[])
            .unwrap()
            .run(&Source::new(src.as_bytes()))
            .unwrap()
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
