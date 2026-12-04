//! What an extraction returns: plain data that the cache stores and the AXL
//! bindings turn into Starlark values.

use serde::{Deserialize, Serialize};

/// An extraction result. A [`Value::Record`] has a fixed set of fields that
/// the extractor's schema names, and is a `struct` in AXL; a [`Value::Map`]
/// has keys that come from the content, and is a `dict`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Value {
    None,
    Bool(bool),
    Int(i64),
    String(String),
    List(Vec<Value>),
    /// Fields in schema order.
    Record(Vec<(String, Value)>),
    /// Entries in the order the content gave them.
    Map(Vec<(String, Value)>),
}

impl Value {
    /// A record of `fields`.
    pub fn record<const N: usize>(fields: [(&str, Value); N]) -> Value {
        Value::Record(fields.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
    }

    /// A list of strings.
    pub fn strings<S: Into<String>>(items: impl IntoIterator<Item = S>) -> Value {
        Value::List(items.into_iter().map(|s| Value::String(s.into())).collect())
    }

    /// The field or key `name` of a record or map.
    pub fn get(&self, name: &str) -> Option<&Value> {
        match self {
            Value::Record(fields) | Value::Map(fields) => {
                fields.iter().find(|(k, _)| k == name).map(|(_, v)| v)
            }
            _ => None,
        }
    }

    /// The string, when this is one.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }
}
