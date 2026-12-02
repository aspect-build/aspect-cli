//! A language's `ctx.data` in one directory, as callbacks get it.
//!
//! Data flows top-down: a directory's `configure` starts from its parent's
//! data and may set, replace or delete keys; every other callback only reads
//! it. So each directory's data is an immutable layer over its parent's:
//! after `configure` the core freezes the resulting dict once, and every
//! later callback of the directory, on any worker thread, gets that frozen
//! dict by reference ([`Data::frozen`]), as do the finders `ctx.find` calls.
//!
//! A layer keeps every value its `configure` did not replace as the very
//! frozen value of its parent's layer, so a large value set once at the root,
//! such as a table derived from the repository configuration, exists once
//! for the whole run however many directories inherit it. Only values a
//! `configure` call set are converted, once, into the new layer.
//!
//! `configure` gets a fresh mutable dict whose values are the parent's
//! frozen values ([`Data::thaw`]): it may set and delete keys freely, and
//! mutate the values it creates, but a value it inherited is frozen, so
//! changing one in place (`ctx.data["k"].append(x)`) fails at that line;
//! assign a new value instead (`ctx.data["k"] = ctx.data["k"] + [x]`). Every
//! other callback gets the frozen dict itself, so a write there fails too,
//! instead of being dropped.

use std::fmt;

use starlark::environment::Module;
use starlark::values::dict::{AllocDict, DictRef};
use starlark::values::{Heap, OwnedFrozenValue, Value};

use crate::generate::AttrValue;
use crate::view::alloc_value;

/// A language's `ctx.data` in one directory: a frozen dict shared by every
/// callback of the directory and, for the values it did not replace, by
/// every directory below it. Cloning is cheap.
#[derive(Clone, Default)]
pub struct Data {
    /// The frozen dict; None for the empty dict.
    dict: Option<OwnedFrozenValue>,
}

impl Data {
    /// A layer holding `entries`, in order, with no parent.
    pub fn from_entries(entries: &[(String, AttrValue)]) -> Data {
        if entries.is_empty() {
            return Data::default();
        }
        Data {
            dict: Some(freeze(|heap| {
                entries
                    .iter()
                    .map(|(k, v)| (heap.alloc(k.as_str()), alloc_value(heap, v)))
                    .collect()
            })),
        }
    }

    /// The entries as plain values, in order.
    pub fn entries(&self) -> anyhow::Result<Vec<(String, AttrValue)>> {
        let Some(dict) = &self.dict else {
            return Ok(Vec::new());
        };
        crate::generate::dict_entries(dict.value())
    }

    /// Whether the dict is empty.
    pub fn is_empty(&self) -> bool {
        self.dict.is_none()
    }

    /// The frozen dict, for every callback but `configure`.
    pub(crate) fn frozen<'v>(&self, heap: Heap<'v>) -> Value<'v> {
        match &self.dict {
            Some(dict) => heap.access_owned_frozen_value(dict),
            None => heap.access_owned_frozen_value(empty()),
        }
    }

    /// A mutable dict holding the frozen values, for `configure`.
    pub(crate) fn thaw<'v>(&self, heap: Heap<'v>) -> Value<'v> {
        let entries: Vec<(Value<'v>, Value<'v>)> = match &self.dict {
            Some(dict) => {
                let frozen = heap.access_owned_frozen_value(dict);
                DictRef::from_value(frozen)
                    .expect("a layer is a dict")
                    .iter()
                    .collect()
            }
            None => Vec::new(),
        };
        heap.alloc(AllocDict(entries))
    }

    /// The layer `configure` left in `value`, the dict [`Data::thaw`] gave it,
    /// over this one: this layer itself when no key changed, else a new one
    /// sharing every value that is still this layer's.
    pub(crate) fn after_configure(&self, value: Value) -> anyhow::Result<Data> {
        let dict = DictRef::from_value(value)
            .ok_or_else(|| anyhow::anyhow!("ctx.data must stay a dict"))?;
        let parent: Vec<(&str, Value)> = match &self.dict {
            Some(d) => DictRef::from_value(d.value())
                .expect("a layer is a dict")
                .iter()
                .map(|(k, v)| (k.unpack_str().expect("layer keys are strings"), v))
                .collect(),
            None => Vec::new(),
        };
        let mut entries: Vec<(String, Entry)> = Vec::with_capacity(dict.len());
        for (k, v) in dict.iter() {
            let key = k.unpack_str().ok_or_else(|| {
                anyhow::anyhow!("ctx.data keys must be strings, got `{}`", k.get_type())
            })?;
            let kept = parent.iter().any(|(pk, pv)| *pk == key && pv.ptr_eq(v));
            let entry = if kept {
                Entry::Kept
            } else {
                Entry::Set(
                    crate::generate::attr_value(v)
                        .map_err(|e| anyhow::anyhow!("ctx.data[{key:?}]: {e}"))?,
                )
            };
            entries.push((key.to_owned(), entry));
        }
        let unchanged = entries.len() == parent.len()
            && entries
                .iter()
                .zip(&parent)
                .all(|((k, e), (pk, _))| matches!(e, Entry::Kept) && k == pk);
        drop(parent);
        if unchanged {
            return Ok(self.clone());
        }
        if entries.is_empty() {
            return Ok(Data::default());
        }
        let parent_dict = self.dict.clone();
        Ok(Data {
            dict: Some(freeze(|heap| {
                let kept: Vec<(Value, Value)> = match &parent_dict {
                    Some(d) => DictRef::from_value(heap.access_owned_frozen_value(d))
                        .expect("a layer is a dict")
                        .iter()
                        .collect(),
                    None => Vec::new(),
                };
                entries
                    .iter()
                    .map(|(k, e)| {
                        let value = match e {
                            Entry::Kept => kept
                                .iter()
                                .find(|(pk, _)| pk.unpack_str() == Some(k.as_str()))
                                .map(|(_, v)| *v)
                                .expect("a kept key is the parent's"),
                            Entry::Set(v) => alloc_value(heap, v),
                        };
                        (heap.alloc(k.as_str()), value)
                    })
                    .collect()
            })),
        })
    }
}

/// A key of a new layer: the parent's value, or one `configure` set.
enum Entry {
    Kept,
    Set(AttrValue),
}

/// The dict `entries` builds on a fresh heap, frozen; values it takes from
/// other frozen heaps keep those heaps alive.
fn freeze(
    entries: impl for<'v> FnOnce(Heap<'v>) -> Vec<(Value<'v>, Value<'v>)>,
) -> OwnedFrozenValue {
    Module::with_temp_heap(|m| {
        let dict = m.heap().alloc(AllocDict(entries(m.heap())));
        m.set("data", dict);
        m.freeze()
            .map_err(|e| anyhow::anyhow!("{e:?}"))
            .and_then(|f| f.get("data"))
            .expect("a dict of plain values freezes")
    })
}

fn empty() -> &'static OwnedFrozenValue {
    static EMPTY: std::sync::OnceLock<OwnedFrozenValue> = std::sync::OnceLock::new();
    EMPTY.get_or_init(|| freeze(|_| Vec::new()))
}

impl PartialEq for Data {
    /// The same layer: data is compared by identity, as a layer never
    /// changes once built.
    fn eq(&self, other: &Self) -> bool {
        match (&self.dict, &other.dict) {
            (None, None) => true,
            (Some(a), Some(b)) => a.value().ptr_eq(b.value()),
            _ => false,
        }
    }
}

impl Eq for Data {}

impl fmt::Debug for Data {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.entries() {
            Ok(entries) => f
                .debug_map()
                .entries(entries.iter().map(|(k, v)| (k, v)))
                .finish(),
            Err(e) => write!(f, "Data(<{e}>)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use starlark::environment::{Globals, Module};
    use starlark::eval::Evaluator;
    use starlark::syntax::{AstModule, Dialect};

    use super::*;

    fn s(v: &str) -> AttrValue {
        AttrValue::String(v.into())
    }

    /// Runs `code` with `d` bound to `data` thawed, as `configure` would,
    /// and returns the layer it leaves, or the error.
    fn configure(data: &Data, code: &str) -> anyhow::Result<Data> {
        Module::with_temp_heap(|m| {
            let d = data.thaw(m.heap());
            m.set("d", d);
            let ast = AstModule::parse("t.axl", code.to_owned(), &Dialect::Extended)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            Evaluator::new(&m)
                .eval_module(ast, &Globals::standard())
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            data.after_configure(d)
        })
    }

    /// The frozen value of `key` in `data`, by identity.
    fn value_of<'a>(data: &'a Data, key: &str) -> Value<'a> {
        DictRef::from_value(data.dict.as_ref().unwrap().value())
            .unwrap()
            .get_str(key)
            .unwrap()
    }

    #[test]
    fn a_layer_shares_what_configure_did_not_set() {
        let root = configure(&Data::default(), "d['big'] = {'a': [1, 2]}\nd['n'] = 1").unwrap();
        assert_eq!(
            root.entries().unwrap(),
            vec![
                (
                    "big".into(),
                    AttrValue::Dict(vec![(
                        "a".into(),
                        AttrValue::List(vec![AttrValue::Int(1), AttrValue::Int(2)])
                    )])
                ),
                ("n".into(), AttrValue::Int(1)),
            ]
        );
        let same = configure(&root, "x = d['big']\nd['n'] = d['n']").unwrap();
        assert_eq!(same, root, "a layer that changes nothing is its parent's");
        let child = configure(&root, "d['n'] = 2\nd['m'] = 'x'").unwrap();
        assert_ne!(child, root);
        assert!(value_of(&child, "big").ptr_eq(value_of(&root, "big")));
        assert_eq!(
            child.entries().unwrap()[1..],
            [("n".into(), AttrValue::Int(2)), ("m".into(), s("x"))]
        );
        let shrunk = configure(&child, "d.pop('big')").unwrap();
        assert_eq!(
            shrunk.entries().unwrap(),
            vec![("n".into(), AttrValue::Int(2)), ("m".into(), s("x"))]
        );
        assert_eq!(configure(&shrunk, "d.clear()").unwrap(), Data::default());
        // The parent's layers are unchanged.
        assert_eq!(root.entries().unwrap().len(), 2);
        assert_eq!(child.entries().unwrap().len(), 3);
    }

    #[test]
    fn inherited_values_are_frozen_and_new_ones_are_not() {
        let root = Data::from_entries(&[("l".into(), AttrValue::List(vec![s("a")]))]);
        let err = configure(&root, "d['l'].append('b')").unwrap_err();
        assert!(err.to_string().contains("Immutable"), "{err}");
        let child = configure(&root, "d['l'] = d['l'] + ['b']\nd['l'].append('c')").unwrap();
        assert_eq!(
            child.entries().unwrap(),
            vec![("l".into(), AttrValue::List(vec![s("a"), s("b"), s("c")]))]
        );
    }

    #[test]
    fn other_callbacks_get_the_frozen_layer() {
        let root = Data::from_entries(&[("k".into(), s("v"))]);
        Module::with_temp_heap(|m| {
            let a = root.frozen(m.heap());
            let b = root.frozen(m.heap());
            assert!(a.ptr_eq(b));
            assert!(a.unpack_frozen().is_some());
            assert!(Data::default().frozen(m.heap()).unpack_frozen().is_some());
        });
    }

    #[test]
    fn data_must_stay_a_dict_of_plain_values_with_string_keys() {
        let root = Data::default();
        Module::with_temp_heap(|m| {
            let err = root.after_configure(m.heap().alloc(1)).unwrap_err();
            assert!(err.to_string().contains("must stay a dict"), "{err}");
        });
        let err = configure(&root, "d[1] = 'x'").unwrap_err();
        assert!(err.to_string().contains("keys must be strings"), "{err}");
        let err = configure(&root, "d['f'] = len").unwrap_err();
        assert!(err.to_string().contains("ctx.data[\"f\"]"), "{err}");
    }
}
