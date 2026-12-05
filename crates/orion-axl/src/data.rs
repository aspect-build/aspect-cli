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
//! `configure` call set are converted, once, into the new layer, and within
//! one, every part still the parent's value at the same place stays that
//! value, so a list a directory extends or a dict it copies and changes adds
//! only what it changed, however deep the directory.
//!
//! `configure` gets a fresh mutable dict whose values are the parent's
//! frozen values ([`Data::thaw`]): it may set and delete keys freely, and
//! mutate the values it creates, but a value it inherited is frozen, so
//! changing one in place (`ctx.data["k"].append(x)`) fails at that line;
//! assign a new value instead (`ctx.data["k"] = ctx.data["k"] + [x]`). Every
//! other callback gets the frozen dict itself, so a write there fails too,
//! instead of being dropped.

use std::collections::HashMap;
use std::fmt;

use starlark::environment::Module;
use starlark::values::dict::{AllocDict, DictRef};
use starlark::values::list::ListRef;
use starlark::values::tuple::TupleRef;
use starlark::values::{FrozenValue, Heap, OwnedFrozenValue, Value, ValueIdentity};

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
            dict: Some(
                freeze(|heap| {
                    Ok(entries
                        .iter()
                        .map(|(k, v)| (heap.alloc(k.as_str()), alloc_value(heap, v)))
                        .collect())
                })
                .expect("a dict of plain values freezes"),
            ),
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
    /// sharing every value, and every part of a value, that is still this
    /// layer's ([`copy`]).
    pub(crate) fn after_configure(&self, value: Value) -> anyhow::Result<Data> {
        let dict = DictRef::from_value(value)
            .ok_or_else(|| anyhow::anyhow!("ctx.data must stay a dict"))?;
        let parent: Vec<(&str, FrozenValue, FrozenValue)> = match &self.dict {
            Some(d) => DictRef::from_value(d.value())
                .expect("a layer is a dict")
                .iter()
                .map(|(k, v)| {
                    let frozen = "a layer is frozen";
                    let key = k.unpack_str().expect("layer keys are strings");
                    (
                        key,
                        k.unpack_frozen().expect(frozen),
                        v.unpack_frozen().expect(frozen),
                    )
                })
                .collect(),
            None => Vec::new(),
        };
        let mut entries = Vec::with_capacity(dict.len());
        for (k, v) in dict.iter() {
            let key = k.unpack_str().ok_or_else(|| {
                anyhow::anyhow!("ctx.data keys must be strings, got `{}`", k.get_type())
            })?;
            let was = parent.iter().find(|(pk, ..)| *pk == key);
            entries.push((key, v, was.map(|&(_, k, v)| (k, v))));
        }
        let unchanged = entries.len() == parent.len()
            && entries
                .iter()
                .zip(&parent)
                .all(|((k, v, _), (pk, _, pv))| k == pk && v.ptr_eq(pv.to_value()));
        if unchanged {
            return Ok(self.clone());
        }
        if entries.is_empty() {
            return Ok(Data::default());
        }
        let parent_dict = &self.dict;
        Ok(Data {
            dict: Some(freeze(|heap| {
                // The new layer's heap keeps the parent's, and so every value
                // `copy` shares, alive.
                if let Some(d) = parent_dict {
                    heap.access_owned_frozen_value(d);
                }
                let mut copied = HashMap::new();
                entries
                    .iter()
                    .map(|&(k, v, was)| {
                        let value = copy(heap, v, was.map(|(_, w)| w), &mut copied)
                            .map_err(|e| anyhow::anyhow!("ctx.data[{k:?}]: {e}"))?;
                        let key = match was {
                            Some((key, _)) => key.to_value(),
                            None => heap.alloc(k),
                        };
                        Ok((key, value))
                    })
                    .collect()
            })?),
        })
    }
}

/// `value`, which `configure` left in its data, allocated on `heap` as
/// [`alloc_value`] allocates its [`crate::generate::attr_value`], except that
/// each part of it that is the parent layer's value at the same place, `was`,
/// stays that frozen value, as does a dict key the parent's dict there has,
/// and a list or dict met twice is copied once.
///
/// So a layer holds what its `configure` made, not copies of what it took
/// from the parent's: `ctx.data["cfgs"] = ctx.data["cfgs"] + [cfg]` adds one
/// element however long the list, and a `dict(parent_cfg)` with one key set
/// adds one value. `heap` must keep the parent layer's heap alive.
fn copy<'v, 'a>(
    heap: Heap<'v>,
    value: Value<'a>,
    was: Option<FrozenValue>,
    copied: &mut HashMap<ValueIdentity<'a>, Value<'v>>,
) -> anyhow::Result<Value<'v>> {
    if let Some(was) = was
        && value.ptr_eq(was.to_value())
    {
        return Ok(was.to_value());
    }
    if let Some(&done) = copied.get(&value.identity()) {
        return Ok(done);
    }
    let items = ListRef::from_value(value)
        .map(|l| l.content())
        .or_else(|| TupleRef::from_value(value).map(|t| t.content()));
    let out = if let Some(items) = items {
        let was_items = was.and_then(|w| ListRef::from_value(w.to_value()).map(|l| l.content()));
        let items = items
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let was = was_items.and_then(|w| w.get(i)?.unpack_frozen());
                copy(heap, *v, was, copied)
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        heap.alloc(items)
    } else if let Some(dict) = DictRef::from_value(value) {
        let was_entries: HashMap<&str, (FrozenValue, FrozenValue)> = was
            .and_then(|w| DictRef::from_value(w.to_value()))
            .map(|w| {
                w.iter()
                    .filter_map(|(k, v)| {
                        let entry = (k.unpack_frozen()?, v.unpack_frozen()?);
                        Some((k.unpack_str()?, entry))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let entries = dict
            .iter()
            .map(|(k, v)| {
                let key = k.unpack_str().ok_or_else(|| {
                    anyhow::anyhow!("dict keys must be strings, got `{}`", k.get_type())
                })?;
                Ok(match was_entries.get(key) {
                    Some(&(was_key, was)) => {
                        (was_key.to_value(), copy(heap, v, Some(was), copied)?)
                    }
                    None => (heap.alloc(key), copy(heap, v, None, copied)?),
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        heap.alloc(AllocDict(entries))
    } else {
        return Ok(alloc_value(heap, &crate::generate::attr_value(value)?));
    };
    copied.insert(value.identity(), out);
    Ok(out)
}

/// The dict `entries` builds on a fresh heap, frozen; values it takes from
/// other frozen heaps keep those heaps alive.
fn freeze(
    entries: impl for<'v> FnOnce(Heap<'v>) -> anyhow::Result<Vec<(Value<'v>, Value<'v>)>>,
) -> anyhow::Result<OwnedFrozenValue> {
    Module::with_temp_heap(|m| {
        let dict = m.heap().alloc(AllocDict(entries(m.heap())?));
        m.set("data", dict);
        m.freeze()
            .map_err(|e| anyhow::anyhow!("{e:?}"))
            .and_then(|f| f.get("data"))
    })
}

fn empty() -> &'static OwnedFrozenValue {
    static EMPTY: std::sync::OnceLock<OwnedFrozenValue> = std::sync::OnceLock::new();
    EMPTY.get_or_init(|| freeze(|_| Ok(Vec::new())).expect("an empty dict freezes"))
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

    /// Runs `code` as [`configure`] does and returns the layer it leaves with
    /// its entries and, to check them against, the whole-value conversion of
    /// the dict `code` left.
    fn configure_and_convert(
        data: &Data,
        code: &str,
    ) -> (Data, Vec<(String, AttrValue)>, Vec<(String, AttrValue)>) {
        Module::with_temp_heap(|m| {
            let d = data.thaw(m.heap());
            m.set("d", d);
            let ast = AstModule::parse("t.axl", code.to_owned(), &Dialect::Extended).unwrap();
            Evaluator::new(&m)
                .eval_module(ast, &Globals::standard())
                .unwrap();
            let want = crate::generate::dict_entries(d).unwrap();
            let layer = data.after_configure(d).unwrap();
            let got = layer.entries().unwrap();
            (layer, got, want)
        })
    }

    /// Each layer of a chain of `configure` calls holds what converting its
    /// whole dict gives, however its values share parts with its ancestors',
    /// and building a layer, or a sibling of one, off a layer changes no
    /// ancestor.
    #[test]
    fn a_layer_holds_what_converting_its_whole_dict_gives() {
        let chain = [
            // Nested dicts, a list of a dict, and a tuple.
            "d['cfg'] = {'rel': '', 'srcs': ['a', 'b'], 'n': {'x': (1, 2), 'y': None}}\n\
             d['cfgs'] = [d['cfg']]\n\
             d['t'] = (1, 'a', [2])",
            // A nested dict overridden in a copy; one value used twice.
            "c = dict(d['cfg'])\n\
             c['rel'] = 'x'\n\
             c['n'] = dict(c['n'])\n\
             c['n']['x'] = c['n']['x'] + [3]\n\
             d['cfg'] = c\n\
             d['cfgs'] = d['cfgs'] + [c, c]",
            // A prepended list, a value moved to another key, and a pop.
            "d['cfgs'] = [d['cfg']] + d['cfgs']\n\
             d['moved'] = d['cfg']['n']\n\
             d.pop('t')",
            // A key popped and set again, and a dict's values swapped.
            "c = dict(d['cfg'])\n\
             c.pop('srcs')\n\
             c['srcs'] = ['z'] + d['cfg']['srcs']\n\
             d['cfg'] = c\n\
             d['moved'] = {'x': d['moved']['y'], 'y': d['moved']['x']}",
            // A slice, and one list used twice under another key.
            "d['cfgs'] = d['cfgs'][1:]\n\
             d['t'] = d['cfgs']\n\
             d['l'] = [d['t'], d['t'], d['cfg']['n']]",
            // Values moved between keys, and a rebuilt list.
            "d['cfg'] = {'rel': d['cfg']['rel'], 'srcs': 1, 'n': d['cfg']['srcs']}\n\
             d['cfgs'] = [x for x in d['cfgs']]",
            "d.clear()\nd['a'] = 1",
        ];
        let mut layers = Vec::new();
        let mut data = Data::default();
        for code in chain {
            let (layer, got, want) = configure_and_convert(&data, code);
            assert_eq!(got, want, "{code}");
            layers.push((layer.clone(), want));
            data = layer;
        }
        drop(data);
        for (layer, want) in &layers {
            assert_eq!(&layer.entries().unwrap(), want);
        }
        let sibling = "for k in list(d.keys()):\n  v = d[k]\n  d[k] = [v, v]\n";
        for (i, (layer, _)) in layers.iter().enumerate() {
            let (_, got, want) = configure_and_convert(layer, sibling);
            assert_eq!(got, want, "a sibling of layer {i}");
            for (ancestor, want) in &layers[..=i] {
                assert_eq!(&ancestor.entries().unwrap(), want);
            }
        }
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
    fn a_layer_shares_the_parts_of_new_values_that_are_its_parents() {
        let root = configure(
            &Data::default(),
            "cfg = {'rel': '', 'srcs': ['a', 'b']}\nd['cfg'] = cfg\nd['cfgs'] = [cfg]",
        )
        .unwrap();
        let child = configure(
            &root,
            "cfg = dict(d['cfg'])\ncfg['rel'] = 'x'\nd['cfg'] = cfg\nd['cfgs'] = d['cfgs'] + [cfg]",
        )
        .unwrap();
        fn get<'v>(v: Value<'v>, k: &str) -> Value<'v> {
            DictRef::from_value(v).unwrap().get_str(k).unwrap()
        }
        fn at(v: Value<'_>, i: usize) -> Value<'_> {
            ListRef::from_value(v).unwrap().content()[i]
        }
        let (root_cfg, cfg) = (value_of(&root, "cfg"), value_of(&child, "cfg"));
        assert!(!cfg.ptr_eq(root_cfg));
        assert!(
            get(cfg, "srcs").ptr_eq(get(root_cfg, "srcs")),
            "an unchanged value"
        );
        assert_eq!(get(cfg, "rel").unpack_str(), Some("x"));
        let cfgs = value_of(&child, "cfgs");
        assert!(
            at(cfgs, 0).ptr_eq(at(value_of(&root, "cfgs"), 0)),
            "a kept element"
        );
        assert!(at(cfgs, 1).ptr_eq(cfg), "a value set twice is copied once");
        assert!(at(value_of(&root, "cfgs"), 0).ptr_eq(root_cfg));
        assert_eq!(
            child.entries().unwrap()[1].1,
            AttrValue::List(vec![
                AttrValue::Dict(vec![
                    ("rel".into(), s("")),
                    ("srcs".into(), AttrValue::List(vec![s("a"), s("b")])),
                ]),
                AttrValue::Dict(vec![
                    ("rel".into(), s("x")),
                    ("srcs".into(), AttrValue::List(vec![s("a"), s("b")])),
                ]),
            ])
        );
        drop(root);
        assert_eq!(
            get(value_of(&child, "cfg"), "srcs").to_repr(),
            "[\"a\", \"b\"]",
            "the parent's heap outlives it"
        );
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
