//! The generate engine's AXL library: the files under `@aspect//generate/`
//! besides `api.axl`, compiled into the CLI and loaded by languages and
//! drivers alike. Their sources live in the CLI's builtin `@aspect//` tree,
//! `crates/aspect-cli/src/builtins/aspect/generate/`, so they sit at the path
//! a language loads them by; the task runtime refuses to load them.
//!
//! | file | exports |
//! | --- | --- |
//! | `@aspect//generate/paths.axl` | `paths`: Go's `path` and `filepath.Rel` semantics and the import-path mapping |
//! | `@aspect//generate/labels.axl` | `labels`: Gazelle's label parsing and printing |
//! | `@aspect//generate/naming.axl` | `naming`: identifiers and Gazelle's rule names |
//! | `@aspect//generate/resolve.axl` | `resolution`: the default resolution chain, step by step |
//! | `@aspect//generate/driver.axl` | `fix_update`: the pipeline `aspect generate` runs |
//!
//! Each file is evaluated once per process, with the globals of extension
//! files, and frozen; its loads reach only `@aspect//generate/`. Policy lives here
//! rather than in Rust builtins so a language can read it, call it, or
//! replace any piece of it.

use std::sync::OnceLock;

use starlark::environment::{FrozenModule, Module};
use starlark::eval::{Evaluator, FileLoader};
use starlark::syntax::AstModule;
use starlark::values::OwnedFrozenValue;

use crate::language::Callback;
use crate::loader::{LIBRARY_PREFIX, Target, dialect, globals, library_target};

/// The library's files: the name after `@aspect//generate/`, and the source.
pub const FILES: &[(&str, &str)] = &[
    (
        "paths.axl",
        include_str!("../../aspect-cli/src/builtins/aspect/generate/paths.axl"),
    ),
    (
        "labels.axl",
        include_str!("../../aspect-cli/src/builtins/aspect/generate/labels.axl"),
    ),
    (
        "naming.axl",
        include_str!("../../aspect-cli/src/builtins/aspect/generate/naming.axl"),
    ),
    (
        "resolve.axl",
        include_str!("../../aspect-cli/src/builtins/aspect/generate/resolve.axl"),
    ),
    (
        "driver.axl",
        include_str!("../../aspect-cli/src/builtins/aspect/generate/driver.axl"),
    ),
];

/// The library file a load path names, as its index in [`FILES`].
pub(crate) fn find(load: &str) -> Option<usize> {
    let name = load.strip_prefix(LIBRARY_PREFIX)?;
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
    let ast = AstModule::parse(
        &format!("{LIBRARY_PREFIX}{name}"),
        source.to_owned(),
        &dialect(),
    )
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

/// Serves the loads of library files, which reach only `@aspect//generate/`.
struct LibraryLoader;

impl FileLoader for LibraryLoader {
    fn load(&self, path: &str) -> starlark::Result<FrozenModule> {
        match library_target(path).map_err(starlark::Error::new_other)? {
            Some(Target::Api) => crate::loader::api_module(),
            Some(Target::Library(i)) => module(i),
            _ => Err(anyhow::anyhow!(
                "a file of `{LIBRARY_PREFIX}` loads only other `{LIBRARY_PREFIX}` files, not {path:?}"
            )),
        }
        .map_err(starlark::Error::new_other)
    }
}

/// The value `file` exports as `symbol`, or member `member` of it when
/// given.
pub fn export(file: &str, symbol: &str, member: Option<&str>) -> anyhow::Result<OwnedFrozenValue> {
    let i = find(&format!("{LIBRARY_PREFIX}{file}"))
        .ok_or_else(|| anyhow::anyhow!("no @aspect//generate/{file}"))?;
    let value = module(i)?
        .get(symbol)
        .map_err(|_| anyhow::anyhow!("@aspect//generate/{file} exports no `{symbol}`"))?;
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
    .ok_or_else(|| {
        anyhow::anyhow!("@aspect//generate/{file}: `{symbol}` has no frozen member `{member}`")
    })?;
    Ok(value.map(|_| frozen))
}

/// A function of the library as a callback: `symbol.member` of `file`.
/// Panics when the library does not have it, since the library is part of
/// the CLI.
pub(crate) fn callback(file: &str, symbol: &str, member: &str) -> Callback {
    let function = export(file, symbol, Some(member)).unwrap_or_else(|e| {
        panic!("the @aspect//generate/ library is part of the CLI and must load: {e:#}")
    });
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
    fn library_files_load_only_the_api_and_the_library() {
        assert!(LibraryLoader.load("@aspect//generate/api.axl").is_ok());
        assert!(LibraryLoader.load("@aspect//generate/paths.axl").is_ok());
        let err = |path: &str| format!("{:#}", LibraryLoader.load(path).unwrap_err());
        assert!(err("@aspect//bazel.axl").contains("`@aspect//bazel.axl` is task code"));
        assert!(
            err("./paths.axl").contains(
                "a file of `@aspect//generate/` loads only other `@aspect//generate/` files, not \"./paths.axl\""
            )
        );
    }

    #[test]
    fn exports_reach_namespace_members() {
        export("resolve.axl", "resolution", Some("resolve_rule")).unwrap();
        export("driver.axl", "fix_update", None).unwrap();
        assert!(export("resolve.axl", "resolution", Some("nope")).is_err());
        assert!(export("nope.axl", "x", None).is_err());
    }
}
