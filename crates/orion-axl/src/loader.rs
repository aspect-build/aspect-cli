//! Evaluating extension modules into [`LanguageSpec`]s.
//!
//! Extensions do not run through the task runtime's loader. Each file is
//! evaluated here, once, on one thread, with the Starlark standard library,
//! AXL's dialect and value types (`record`, `enum`, `struct`, `namespace`,
//! typing, `json`), and nothing that reaches outside the process: no `ctx`, no
//! `std`, no tasks or traits. Its loads resolve to:
//!
//! - `@orion//orion.axl`, a module whose one export is the `orion` namespace;
//! - `./x.axl` and `../x.axl`, against the loading file;
//! - `x/y.axl`, against the root of the extension's own module.
//!
//! Nothing may leave the module root. The frozen modules are then shared by
//! every worker thread that calls a callback (see [`crate::generate`]), which is
//! why extension code can hold no state of its own: what a module computes at
//! load time is frozen, and a callback that tries to change it fails.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

use starlark::PrintHandler;
use starlark::environment::{FrozenModule, Globals, GlobalsBuilder, LibraryExtension, Module};
use starlark::eval::{Evaluator, FileLoader};
use starlark::syntax::{AstModule, Dialect, DialectTypes};

use crate::language::LanguageSpec;

/// The load path of the module that exports the `orion` namespace.
pub const ORION_MODULE: &str = "@orion//orion.axl";

/// One file of an extension module and the languages it exports, as a
/// module's `MODULE.aspect` declares them with `use_orion_language`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionRef {
    /// The name of the AXL module the file belongs to.
    pub module: String,
    /// The module's root directory, which loads may not leave.
    pub root: PathBuf,
    /// The file, relative to `root`.
    pub file: PathBuf,
    /// The names of the `orion.language(...)` values the file exports.
    pub symbols: Vec<String>,
}

/// A language and the file that declared it.
#[derive(Debug, Clone)]
pub struct LoadedLanguage {
    pub spec: LanguageSpec,
    pub module: String,
    pub file: PathBuf,
}

/// The languages of every configured extension, and what their modules
/// printed while loading.
#[derive(Debug, Clone, Default)]
pub struct Extensions {
    pub languages: Vec<LoadedLanguage>,
    pub prints: Vec<String>,
}

/// The Starlark dialect of extension files: AXL's.
pub fn dialect() -> Dialect {
    Dialect {
        enable_def: true,
        enable_lambda: true,
        enable_load: true,
        enable_load_reexport: false,
        enable_keyword_only_arguments: true,
        enable_positional_only_arguments: true,
        enable_types: DialectTypes::Enable,
        enable_f_strings: true,
        enable_top_level_stmt: true,
        ..Default::default()
    }
}

/// The globals of extension files: the standard library and AXL's value
/// types. The `orion` namespace is not among them; a file loads it.
pub fn globals() -> Globals {
    GlobalsBuilder::extended_by(&[
        LibraryExtension::EnumType,
        LibraryExtension::Filter,
        LibraryExtension::Json,
        LibraryExtension::Map,
        LibraryExtension::NamespaceType,
        LibraryExtension::Partial,
        LibraryExtension::Print,
        LibraryExtension::RecordType,
        LibraryExtension::SetType,
        LibraryExtension::StructType,
        LibraryExtension::Typing,
    ])
    .build()
}

/// The module `@orion//orion.axl` resolves to.
fn orion_module() -> anyhow::Result<FrozenModule> {
    let globals = GlobalsBuilder::new()
        .with(crate::namespace::register)
        .build();
    FrozenModule::from_globals(&globals).map_err(|e| anyhow::anyhow!("{e:?}"))
}

/// Evaluate every file `refs` names and return the languages they export, in
/// the order of `refs` and then of each entry's `symbols`. Fails on the first
/// file that does not load, an exported name that is missing or is not an
/// `orion.language(...)`, and two languages with one name.
pub fn load(refs: &[ExtensionRef]) -> anyhow::Result<Extensions> {
    let loader = Loader {
        dialect: dialect(),
        globals: globals(),
        orion: orion_module()?,
        modules: RefCell::new(HashMap::new()),
        stack: RefCell::new(Vec::new()),
        prints: Prints::default(),
    };
    let mut languages: Vec<LoadedLanguage> = Vec::new();
    let mut names = BTreeSet::new();
    for r in refs {
        let path = confine(&r.root, &r.file)
            .map_err(|e| anyhow::anyhow!("module `{}`: {}: {e}", r.module, r.file.display()))?;
        let module = loader.eval(&r.root, &path)?;
        for symbol in &r.symbols {
            let value = module.get(symbol).map_err(|_| {
                anyhow::anyhow!(
                    "{}: no public `{symbol}` to use as an Orion language",
                    path.display()
                )
            })?;
            let spec = LanguageSpec::from_value(&value)
                .map_err(|e| anyhow::anyhow!("{}: `{symbol}`: {e}", path.display()))?;
            if !names.insert(spec.name.clone()) {
                let first = languages.iter().find(|l| l.spec.name == spec.name).unwrap();
                anyhow::bail!(
                    "two Orion languages are named `{}`: one in {} and one in {}",
                    spec.name,
                    first.file.display(),
                    path.display()
                );
            }
            languages.push(LoadedLanguage {
                spec,
                module: r.module.clone(),
                file: r.file.clone(),
            });
        }
    }
    Ok(Extensions {
        languages,
        prints: loader.prints.0.into_inner(),
    })
}

/// Collects what `print()` writes, in order.
#[derive(Default)]
pub(crate) struct Prints(pub(crate) RefCell<Vec<String>>);

impl Prints {
    /// What was printed since the last take.
    pub(crate) fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.0.borrow_mut())
    }
}

impl PrintHandler for Prints {
    fn println(&self, text: &str) -> starlark::Result<()> {
        self.0.borrow_mut().push(text.to_owned());
        Ok(())
    }
}

struct Loader {
    dialect: Dialect,
    globals: Globals,
    orion: FrozenModule,
    /// Every file evaluated so far, by absolute path.
    modules: RefCell<HashMap<PathBuf, FrozenModule>>,
    /// The module root and path of each file being evaluated, innermost last.
    stack: RefCell<Vec<(PathBuf, PathBuf)>>,
    prints: Prints,
}

impl Loader {
    fn eval(&self, root: &Path, path: &Path) -> anyhow::Result<FrozenModule> {
        if let Some(module) = self.modules.borrow().get(path) {
            return Ok(module.clone());
        }
        if self.stack.borrow().iter().any(|(_, p)| p == path) {
            let chain = self
                .stack
                .borrow()
                .iter()
                .map(|(_, p)| format!("- {}", p.display()))
                .collect::<Vec<_>>()
                .join("\n");
            anyhow::bail!("load cycle:\n{chain}\n(back to {})", path.display());
        }
        let source = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        let ast = AstModule::parse(&path.to_string_lossy(), source, &self.dialect)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        self.stack
            .borrow_mut()
            .push((root.to_path_buf(), path.to_path_buf()));
        let result = Module::with_temp_heap(|module| {
            let mut eval = Evaluator::new(&module);
            eval.set_loader(self);
            eval.set_print_handler(&self.prints);
            eval.eval_module(ast, &self.globals)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            drop(eval);
            module.freeze().map_err(|e| anyhow::anyhow!("{e:?}"))
        });
        self.stack.borrow_mut().pop();
        let module = result?;
        self.modules
            .borrow_mut()
            .insert(path.to_path_buf(), module.clone());
        Ok(module)
    }

    fn resolve(&self, load: &str) -> anyhow::Result<Option<(PathBuf, PathBuf)>> {
        if load == ORION_MODULE {
            return Ok(None);
        }
        if load.starts_with('@') {
            anyhow::bail!(
                "an Orion extension may load only {ORION_MODULE} and files of its own module, \
                 not {load:?}"
            );
        }
        if !load.ends_with(".axl") {
            anyhow::bail!("load path {load:?} must name a .axl file");
        }
        let stack = self.stack.borrow();
        let (root, parent) = stack
            .last()
            .ok_or_else(|| anyhow::anyhow!("load {load:?} outside an extension file"))?;
        let rel = if load.starts_with("./") || load.starts_with("../") {
            let dir = parent
                .parent()
                .and_then(|d| d.strip_prefix(root).ok())
                .unwrap_or(Path::new(""));
            dir.join(load)
        } else {
            PathBuf::from(load)
        };
        Ok(Some((root.clone(), confine(root, &rel)?)))
    }
}

impl FileLoader for Loader {
    fn load(&self, path: &str) -> starlark::Result<FrozenModule> {
        match self.resolve(path).map_err(starlark::Error::new_other)? {
            None => Ok(self.orion.clone()),
            Some((root, file)) => self.eval(&root, &file).map_err(starlark::Error::new_other),
        }
    }
}

/// `rel` joined onto `root`, refusing a path that leaves `root` or is absolute.
fn confine(root: &Path, rel: &Path) -> anyhow::Result<PathBuf> {
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for component in rel.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => parts.push(part),
            Component::ParentDir => {
                if parts.pop().is_none() {
                    anyhow::bail!("{} leaves the module root", rel.display());
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                anyhow::bail!("{} is absolute; name a file of the module", rel.display())
            }
        }
    }
    let mut path = root.to_path_buf();
    path.extend(parts);
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confine_keeps_paths_inside_the_root() {
        let root = Path::new("/m");
        assert_eq!(
            confine(root, Path::new("a/./b.axl")).unwrap(),
            Path::new("/m/a/b.axl")
        );
        assert_eq!(
            confine(root, Path::new("a/../b.axl")).unwrap(),
            Path::new("/m/b.axl")
        );
        assert!(confine(root, Path::new("../b.axl")).is_err());
        assert!(confine(root, Path::new("/etc/b.axl")).is_err());
    }
}
