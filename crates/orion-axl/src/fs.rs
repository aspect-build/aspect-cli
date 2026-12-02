//! The ctx methods that read the file system for a callback, shared by the
//! `configure` and `generate` ctx: `ctx.list_dir` and `ctx.read_build_file`
//! (see [`crate::host`]).

use starlark::values::structs::AllocStruct;
use starlark::values::{Heap, Value};

use crate::host::HostRef;

pub(crate) fn list_dir<'v>(host: &HostRef, rel: &str, heap: Heap<'v>) -> anyhow::Result<Value<'v>> {
    Ok(match host.0.list_dir(rel).map_err(anyhow::Error::msg)? {
        Some(l) => heap.alloc(AllocStruct([
            (
                "files",
                heap.alloc(l.files.iter().map(String::as_str).collect::<Vec<_>>()),
            ),
            (
                "dirs",
                heap.alloc(l.dirs.iter().map(String::as_str).collect::<Vec<_>>()),
            ),
        ])),
        None => Value::new_none(),
    })
}

pub(crate) fn read_build_file<'v>(
    host: &HostRef,
    path: &str,
    heap: Heap<'v>,
) -> anyhow::Result<Value<'v>> {
    Ok(
        match host.0.read_build_file(path).map_err(anyhow::Error::msg)? {
            Some(view) => crate::generate::alloc_build_file(heap, &Some(view)),
            None => Value::new_none(),
        },
    )
}
