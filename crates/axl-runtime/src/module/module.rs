use anyhow::Result;
use ssri::Integrity;
use std::collections::HashMap;
use std::hash::Hash;
use std::path::PathBuf;

use allocative::Allocative;
use derive_more::Display;
use starlark::eval::Evaluator;
use starlark::starlark_simple_value;
use starlark::values::NoSerialize;
use starlark::values::ProvidesStaticType;
use starlark::values::StarlarkValue;
use starlark::values::starlark_value;

use crate::module::{AXL_ROOT_MODULE_NAME, AXL_USER_MODULE_NAME};

#[derive(Debug, ProvidesStaticType, Default)]
pub struct Mod {
    pub root_dir: PathBuf,
    pub name: String,
    pub root: PathBuf,
    /// The `axl_archive_dep` and `axl_local_dep` declarations, in
    /// declaration order, which is the order their tasks load in (and their
    /// Orion languages' place in declaration order; see
    /// [`Mod::orion_declarations`]).
    pub deps: Vec<Dep>,
    pub tasks: HashMap<PathBuf, (String, Vec<String>)>,
    pub features: Vec<(PathBuf, String)>,
    /// `use_orion_language` declarations, in declaration order.
    pub orion_languages: Vec<OrionLanguages>,
    /// The names an `orion_language_order` call lists, which only the root
    /// module may make.
    pub orion_language_order: Option<Vec<String>>,
}

/// A `use_orion_language` declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrionLanguages {
    /// The file, relative to the module's `root`.
    pub file: PathBuf,
    /// The Orion languages it exports.
    pub symbols: Vec<String>,
    /// How many of the module's `deps` were declared before it, which places
    /// it among them in the run order.
    pub after_deps: usize,
}

impl Mod {
    pub fn new(root_dir: PathBuf, name: String, root: PathBuf) -> Self {
        Self {
            root_dir,
            name,
            root,
            deps: Vec::new(),
            tasks: HashMap::new(),
            features: Vec::new(),
            orion_languages: Vec::new(),
            orion_language_order: None,
        }
    }

    /// Adds `dep` after the deps declared so far; false, adding nothing,
    /// when a dep of its name is declared already.
    pub fn add_dep(&mut self, dep: Dep) -> bool {
        if self.deps.contains(&dep) {
            return false;
        }
        self.deps.push(dep);
        true
    }

    pub fn is_root(&self) -> bool {
        self.name == AXL_ROOT_MODULE_NAME
    }

    /// Module scope for the user-global config area (`~/.aspect`). Loads in
    /// the user `config.axl` — relative (`./x.axl`) or module-rooted
    /// (`x.axl`) — resolve within `dir` and are confined to it, independent
    /// of any project module.
    pub fn user_config_scope(dir: PathBuf) -> Self {
        Self::new(dir.clone(), AXL_USER_MODULE_NAME.to_string(), dir)
    }

    /// The Orion languages of the root module `root` and the dependency
    /// modules `modules`, as [`orion_axl::Declarations`]: the files in
    /// declaration order, and the root's `orion_language_order`, which
    /// replaces that order when present.
    ///
    /// Declaration order follows the root `MODULE.aspect` from top to
    /// bottom: each of its `use_orion_language` lines takes its place among
    /// its `axl_local_dep` and `axl_archive_dep` lines, and each dependency
    /// contributes its own `use_orion_language` lines, in its order, where it
    /// is declared. A dependency's own dependencies are not loaded, so they
    /// contribute nothing. Modules the root does not declare, the builtins,
    /// come first; a declared dependency missing from `modules`, one whose
    /// tasks are not used, contributes nothing.
    pub fn orion_declarations(root: &Mod, modules: &[Mod]) -> orion_axl::Declarations {
        let mut refs = Vec::new();
        let mut push = |m: &Mod, l: &OrionLanguages| {
            refs.push(orion_axl::ExtensionRef {
                module: m.name.clone(),
                root: m.root.clone(),
                file: l.file.clone(),
                symbols: l.symbols.clone(),
            })
        };
        for m in modules
            .iter()
            .filter(|m| !root.deps.iter().any(|d| d.name() == &m.name))
        {
            m.orion_languages.iter().for_each(|l| push(m, l));
        }
        for slot in 0..=root.deps.len() {
            for l in root.orion_languages.iter().filter(|l| l.after_deps == slot) {
                push(root, l);
            }
            let Some(dep) = root.deps.get(slot) else {
                continue;
            };
            if let Some(m) = modules.iter().find(|m| &m.name == dep.name()) {
                m.orion_languages.iter().for_each(|l| push(m, l));
            }
        }
        orion_axl::Declarations {
            refs,
            order: root.orion_language_order.clone(),
        }
    }

    pub fn from_eval<'v, 'a, 'e>(eval: &'e mut Evaluator<'v, 'a, '_>) -> Result<&'e mut Mod> {
        let extra = eval
            .extra_mut
            .as_deref_mut()
            .ok_or_else(|| anyhow::anyhow!("failed to get module store"))?;
        extra
            .downcast_mut::<Mod>()
            .ok_or_else(|| anyhow::anyhow!("failed to cast module store"))
    }
}

#[derive(Clone, Debug, ProvidesStaticType, Allocative)]
pub enum Dep {
    Local(AxlLocalDep),
    Remote(AxlArchiveDep),
}

impl Dep {
    pub fn name(&self) -> &String {
        match self {
            Dep::Local(local) => &local.name,
            Dep::Remote(remote) => &remote.name,
        }
    }
}

impl Eq for Dep {}

impl PartialEq for Dep {
    fn eq(&self, other: &Self) -> bool {
        self.name() == other.name()
    }
}

impl Hash for Dep {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name().hash(state);
    }
}

#[derive(Clone, Debug, ProvidesStaticType, NoSerialize, Allocative, Display)]
#[display("AxlLocalDep")]
pub struct AxlLocalDep {
    pub name: String,
    pub path: PathBuf,
    pub auto_use_tasks: bool,
}

#[starlark_value(type = "AxlLocalDep")]
impl<'v> StarlarkValue<'v> for AxlLocalDep {}

starlark_simple_value!(AxlLocalDep);

#[derive(Clone, Debug, ProvidesStaticType, NoSerialize, Allocative, Display)]
#[display("AxlArchiveDep")]
pub struct AxlArchiveDep {
    pub urls: Vec<String>,
    #[allocative(skip)]
    pub integrity: Option<Integrity>,
    pub dev: bool,
    pub name: String,
    pub strip_prefix: String,
    pub auto_use_tasks: bool,
}

#[starlark_value(type = "AxlArchiveDep")]
impl<'v> StarlarkValue<'v> for AxlArchiveDep {}

starlark_simple_value!(AxlArchiveDep);

#[cfg(test)]
mod tests {
    use super::*;

    fn module(name: &str, languages: &[(&str, usize)]) -> Mod {
        let mut m = Mod::new(PathBuf::from("/ws"), name.to_owned(), PathBuf::from(name));
        m.orion_languages = languages
            .iter()
            .map(|(lang, after_deps)| OrionLanguages {
                file: PathBuf::from(format!("{lang}.axl")),
                symbols: vec![lang.to_string()],
                after_deps: *after_deps,
            })
            .collect();
        m
    }

    fn dep(name: &str) -> Dep {
        Dep::Local(AxlLocalDep {
            name: name.to_owned(),
            path: PathBuf::from(name),
            auto_use_tasks: true,
        })
    }

    fn order(declarations: &orion_axl::Declarations) -> Vec<String> {
        declarations
            .refs
            .iter()
            .map(|r| format!("{}:{}", r.module, r.symbols.join(",")))
            .collect()
    }

    /// The root's languages take their places among its dependencies, each
    /// dependency's in its own order where it is declared; a module the root
    /// does not declare (the builtins) comes first, and a declared one that
    /// was not loaded contributes nothing.
    #[test]
    fn declaration_order_follows_the_root_module_from_top_to_bottom() {
        let mut root = module(AXL_ROOT_MODULE_NAME, &[("a", 0), ("c", 1), ("e", 3)]);
        for name in ["one", "unloaded", "two"] {
            root.add_dep(dep(name));
        }
        let modules = [
            module("aspect", &[("builtin", 0)]),
            module("two", &[("d", 0)]),
            module("one", &[("b1", 0), ("b2", 0)]),
        ];
        let declarations = Mod::orion_declarations(&root, &modules);
        assert_eq!(
            order(&declarations),
            [
                "aspect:builtin",
                "root:a",
                "one:b1",
                "one:b2",
                "root:c",
                "two:d",
                "root:e"
            ]
        );
        assert_eq!(declarations.order, None);
    }

    #[test]
    fn the_root_order_goes_with_the_declarations() {
        let mut root = module(AXL_ROOT_MODULE_NAME, &[("a", 0)]);
        root.orion_language_order = Some(vec!["a".to_owned()]);
        assert_eq!(
            Mod::orion_declarations(&root, &[]).order,
            Some(vec!["a".to_owned()])
        );
    }
}
