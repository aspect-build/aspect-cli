//! The ctx methods that read the file system for a callback, shared by the
//! ctx types that have them: `ctx.list_dir` and `ctx.read_build_file`, of the
//! `configure` and `generate_rules` ctx, and `ctx.glob`, of the `generate_rules` ctx and
//! a rule's (see [`crate::host`]).

use orion_extract::bazel_glob::{Glob, validate_exclude, validate_include};
use starlark::values::list::UnpackList;
use starlark::values::structs::AllocStruct;
use starlark::values::{Heap, Value};

use crate::host::HostRef;

/// `ctx.glob(include, exclude = [])`: the files Bazel's `glob()` with these
/// patterns expands to in the calling callback's package, by path from it,
/// sorted; None when a pattern is one Bazel rejects, which fails the package.
pub(crate) fn glob<'v>(
    host: &HostRef,
    include: UnpackList<String>,
    exclude: UnpackList<String>,
    heap: Heap<'v>,
) -> anyhow::Result<Value<'v>> {
    if include.items.iter().any(|p| validate_include(p).is_err())
        || exclude.items.iter().any(|p| validate_exclude(p).is_err())
    {
        return Ok(Value::new_none());
    }
    let g = Glob {
        include: include.items,
        exclude: exclude.items,
        exclude_directories: true,
        allow_empty: None,
    };
    let files = host.0.glob(&g).map_err(anyhow::Error::msg)?;
    Ok(heap.alloc(files))
}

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
