//! Attribute values that are expressions rather than literals:
//! `generate.Select(branches)`, a list or select concatenated with others with
//! `+` (both `generate.Select`), and `generate.Glob(include)` (`generate.Glob`), which
//! is only ever a whole attribute value.
//!
//! They are written to a BUILD file as Gazelle writes its platform-specific
//! values: a `select` with its keys sorted and `//conditions:default` last,
//! its dict and each non-empty list of a key other than the default one
//! a line per item; in a concatenation whose first part is a list, that
//! list a line per item.

use allocative::Allocative;
use derive_more::Display;
use starlark::starlark_simple_value;
use starlark::values::{
    Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Value, ValueLike, starlark_value,
};

use crate::generate::{AttrValue, attr_value};

/// `generate.Select`: an [`AttrValue::Select`] or an [`AttrValue::Concat`]
/// with a select in it.
#[derive(Debug, Clone, PartialEq, Eq, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.Select")]
pub struct SelectValue(#[allocative(skip)] pub AttrValue);

starlark_simple_value!(SelectValue);

/// The parts `value` contributes to a concatenation.
fn parts(value: AttrValue) -> Vec<AttrValue> {
    match value {
        AttrValue::Concat(parts) => parts,
        other => vec![other],
    }
}

fn concat<'v>(
    lhs: Value<'v>,
    rhs: Value<'v>,
    heap: Heap<'v>,
) -> Option<starlark::Result<Value<'v>>> {
    let side = |v: Value<'v>| -> Option<AttrValue> {
        if let Some(s) = v.downcast_ref::<SelectValue>() {
            return Some(s.0.clone());
        }
        match attr_value(v) {
            Ok(list @ AttrValue::List(_)) => Some(list),
            _ => None,
        }
    };
    let (l, r) = (side(lhs)?, side(rhs)?);
    let mut all = parts(l);
    all.extend(parts(r));
    Some(Ok(heap.alloc(SelectValue(AttrValue::Concat(all)))))
}

#[starlark_value(type = "generate.Select")]
impl<'v> StarlarkValue<'v> for SelectValue {
    fn add(&self, rhs: Value<'v>, heap: Heap<'v>) -> Option<starlark::Result<Value<'v>>> {
        concat(heap.alloc(self.clone()), rhs, heap)
    }

    fn radd(&self, lhs: Value<'v>, heap: Heap<'v>) -> Option<starlark::Result<Value<'v>>> {
        concat(lhs, heap.alloc(self.clone()), heap)
    }
}

/// `generate.Glob`: an [`AttrValue::Glob`].
#[derive(Debug, Clone, PartialEq, Eq, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.Glob")]
pub struct GlobValue(#[allocative(skip)] pub AttrValue);

starlark_simple_value!(GlobValue);

#[starlark_value(type = "generate.Glob")]
impl<'v> StarlarkValue<'v> for GlobValue {}
