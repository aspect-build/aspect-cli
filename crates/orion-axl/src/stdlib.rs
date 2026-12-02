//! Orion's AXL standard library: the files under `@orion//` besides
//! `orion.axl`, compiled into the CLI and loaded by extensions and drivers
//! alike.
//!
//! | file | exports |
//! | --- | --- |
//! | `@orion//paths.axl` | `paths`: Go's `path` and `filepath.Rel` semantics and the import-path mapping |
//! | `@orion//labels.axl` | `labels`: Gazelle's label parsing and printing |
//! | `@orion//naming.axl` | `naming`: identifiers and Gazelle's rule names |
//! | `@orion//resolve.axl` | `resolution`: the default resolution chain, step by step |
//! | `@orion//driver.axl` | `fix_update`: the pipeline `aspect configure` runs |
//!
//! Each file is evaluated once per process, with the globals of extension
//! files, and frozen; its loads reach only `@orion//`. Policy lives here
//! rather than in Rust builtins so a language can read it, call it, or
//! replace any piece of it.

use std::sync::OnceLock;

use starlark::environment::{FrozenModule, Module};
use starlark::eval::{Evaluator, FileLoader};
use starlark::syntax::AstModule;
use starlark::values::OwnedFrozenValue;

use crate::language::Callback;
use crate::loader::{ORION_MODULE, dialect, globals, orion_module};

/// The library's files: the name after `@orion//`, and the source.
pub const FILES: &[(&str, &str)] = &[
    ("paths.axl", include_str!("../axl/paths.axl")),
    ("labels.axl", include_str!("../axl/labels.axl")),
    ("naming.axl", include_str!("../axl/naming.axl")),
    ("resolve.axl", include_str!("../axl/resolve.axl")),
    ("driver.axl", include_str!("../axl/driver.axl")),
];

const PREFIX: &str = "@orion//";

/// The library file a load path names, as its index in [`FILES`].
pub(crate) fn find(load: &str) -> Option<usize> {
    let name = load.strip_prefix(PREFIX)?;
    FILES.iter().position(|(n, _)| *n == name)
}

/// The frozen module of library file `i` of [`FILES`].
pub(crate) fn module(i: usize) -> anyhow::Result<FrozenModule> {
    static MODULES: [OnceLock<Result<FrozenModule, String>>; FILES.len()] =
        [const { OnceLock::new() }; FILES.len()];
    MODULES[i]
        .get_or_init(|| eval(i).map_err(|e| format!("{e:#}")))
        .clone()
        .map_err(anyhow::Error::msg)
}

fn eval(i: usize) -> anyhow::Result<FrozenModule> {
    let (name, source) = FILES[i];
    let ast = AstModule::parse(&format!("{PREFIX}{name}"), source.to_owned(), &dialect())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let globals = globals();
    Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.set_loader(&LibraryLoader);
        eval.eval_module(ast, &globals)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        drop(eval);
        module.freeze().map_err(|e| anyhow::anyhow!("{e:?}"))
    })
}

/// Serves the loads of library files, which reach only `@orion//`.
struct LibraryLoader;

impl FileLoader for LibraryLoader {
    fn load(&self, path: &str) -> starlark::Result<FrozenModule> {
        if path == ORION_MODULE {
            return orion_module().map_err(starlark::Error::new_other);
        }
        match find(path) {
            Some(i) => module(i).map_err(starlark::Error::new_other),
            None => Err(starlark::Error::new_other(anyhow::anyhow!(
                "an @orion// library file may load only other @orion// files, not {path:?}"
            ))),
        }
    }
}

/// The value `file` exports as `symbol`, or member `member` of it when
/// given.
pub fn export(file: &str, symbol: &str, member: Option<&str>) -> anyhow::Result<OwnedFrozenValue> {
    let i = find(&format!("{PREFIX}{file}")).ok_or_else(|| anyhow::anyhow!("no @orion//{file}"))?;
    let value = module(i)?
        .get(symbol)
        .map_err(|_| anyhow::anyhow!("@orion//{file} exports no `{symbol}`"))?;
    let Some(member) = member else {
        return Ok(value);
    };
    let frozen = Module::with_temp_heap(|m| {
        m.heap()
            .access_owned_frozen_value(&value)
            .get_attr(member, m.heap())
            .ok()
            .flatten()
            .and_then(|v| v.unpack_frozen())
    })
    .ok_or_else(|| anyhow::anyhow!("@orion//{file}: `{symbol}` has no frozen member `{member}`"))?;
    Ok(value.map(|_| frozen))
}

/// A function of the library as a callback: `symbol.member` of `file`.
/// Panics when the library does not have it, since the library is part of
/// the CLI.
pub(crate) fn callback(file: &str, symbol: &str, member: &str) -> Callback {
    let function = export(file, symbol, Some(member))
        .unwrap_or_else(|e| panic!("the @orion// library is part of the CLI and must load: {e:#}"));
    Callback { function }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_library_file_loads() {
        for (i, (name, _)) in FILES.iter().enumerate() {
            module(i).unwrap_or_else(|e| panic!("{name}: {e:#}"));
        }
    }

    #[test]
    fn exports_reach_namespace_members() {
        export("resolve.axl", "resolution", Some("resolve_rule")).unwrap();
        export("driver.axl", "fix_update", None).unwrap();
        assert!(export("resolve.axl", "resolution", Some("nope")).is_err());
        assert!(export("nope.axl", "x", None).is_err());
    }
}
