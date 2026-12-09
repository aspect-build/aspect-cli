use anyhow::Result;
use ssri::Integrity;
use std::path::{Path, PathBuf};

use allocative::Allocative;
use derive_more::Display;
use starlark::eval::Evaluator;
use starlark::starlark_simple_value;
use starlark::values::NoSerialize;
use starlark::values::ProvidesStaticType;
use starlark::values::StarlarkValue;
use starlark::values::starlark_value;

use crate::eval::join_confined;
use crate::module::{AXL_ROOT_MODULE_NAME, AXL_USER_MODULE_NAME};

#[derive(Debug, ProvidesStaticType, Default, PartialEq, Eq)]
pub struct Mod {
    pub root_dir: PathBuf,
    pub name: String,
    pub root: PathBuf,
    /// The `axl_archive_dep` and `axl_local_dep` declarations, in
    /// declaration order, which is the order their tasks load in (and their
    /// generate languages' place in declaration order; see
    /// [`Mod::generate_languages`]).
    pub deps: Vec<Dep>,
    /// The `use_task`, `use_feature` and `use_generate_language`
    /// declarations, in declaration order ([`Mod::declare`]).
    pub uses: Vec<Use>,
    /// The names a `generate_language_order` call lists, which only the root
    /// module may make.
    pub generate_language_order: Option<Vec<String>>,
}

/// What a `use_*` declaration of a MODULE.aspect makes available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UseKind {
    /// Tasks (and task groups), from `use_task`.
    Task,
    /// A feature, from `use_feature`.
    Feature,
    /// Languages `aspect generate` runs, from `use_generate_language`.
    GenerateLanguage,
}

impl UseKind {
    pub const ALL: [UseKind; 3] = [UseKind::Task, UseKind::Feature, UseKind::GenerateLanguage];

    /// What the declarations make available, in the plural, as messages
    /// name it.
    pub fn noun(self) -> &'static str {
        match self {
            UseKind::Task => "tasks",
            UseKind::Feature => "features",
            UseKind::GenerateLanguage => "generate languages",
        }
    }

    /// The MODULE.aspect function that makes the declaration.
    pub fn function(self) -> &'static str {
        match self {
            UseKind::Task => "use_task",
            UseKind::Feature => "use_feature",
            UseKind::GenerateLanguage => "use_generate_language",
        }
    }
}

/// A `use_task`, `use_feature` or `use_generate_language` declaration: a
/// file of the module and the symbols of it to use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Use {
    pub kind: UseKind,
    /// The file as the declaration names it, relative to the module's
    /// `root`.
    pub label: String,
    /// The file, absolute: `label` joined onto the module's `root`.
    pub path: PathBuf,
    /// The symbols of the file it uses.
    pub symbols: Vec<String>,
    /// How many of the module's `deps` were declared before it, which places
    /// it among them in declaration order.
    pub after_deps: usize,
}

impl Mod {
    pub fn new(root_dir: PathBuf, name: String, root: PathBuf) -> Self {
        Self {
            root_dir,
            name,
            root,
            deps: Vec::new(),
            uses: Vec::new(),
            generate_language_order: None,
        }
    }

    /// Adds `dep` after the deps declared so far; false, adding nothing,
    /// when a dep of its name is declared already.
    pub fn add_dep(&mut self, dep: Dep) -> bool {
        if self.deps.iter().any(|d| d.name() == dep.name()) {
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

    /// Records a `use_*` declaration of `kind`: `symbols` of the file `label`
    /// names, relative to the module's root, after the deps declared so far.
    /// The one path every `use_*` function of a MODULE.aspect takes. Fails
    /// when `label` leaves the module root, and for a generate language when
    /// it names no symbol or no `.axl` file. `use_task` lines naming one file
    /// add their symbols to its first declaration.
    pub fn declare(&mut self, kind: UseKind, label: String, symbols: Vec<String>) -> Result<()> {
        let function = kind.function();
        if kind == UseKind::GenerateLanguage {
            if symbols.is_empty() {
                anyhow::bail!("{function}({label:?}) names no language to use");
            }
            if !label.ends_with(".axl") {
                anyhow::bail!("{function}: {label:?} must name a .axl file");
            }
        }
        let path = join_confined(&self.root, Path::new(&label))?;
        if kind == UseKind::Task {
            if let Some(u) = self
                .uses
                .iter_mut()
                .find(|u| u.kind == kind && u.path == path)
            {
                u.symbols.extend(symbols);
                return Ok(());
            }
        }
        self.uses.push(Use {
            kind,
            label,
            path,
            symbols,
            after_deps: self.deps.len(),
        });
        Ok(())
    }

    /// The module's declarations of `kind`, in declaration order.
    pub fn uses(&self, kind: UseKind) -> impl Iterator<Item = &Use> {
        self.uses.iter().filter(move |u| u.kind == kind)
    }

    /// The generate languages of the root module `root` and the dependency
    /// modules `modules`, as [`orion_axl::Declarations`]: the files in
    /// declaration order, and the root's `generate_language_order`, which
    /// replaces that order when present.
    ///
    /// Declaration order follows the root `MODULE.aspect` from top to
    /// bottom: each of its `use_generate_language` lines takes its place
    /// among its `axl_local_dep` and `axl_archive_dep` lines, and each
    /// dependency contributes its own `use_generate_language` lines, in its
    /// order, where it is declared. A dependency's own dependencies are not
    /// loaded, so they contribute nothing. Modules the root does not declare,
    /// the builtins, come first; a declared dependency missing from
    /// `modules`, or one whose languages the root does not take
    /// (`auto_use_generate_languages`, [`AutoUse::takes`]), contributes
    /// nothing. Each dependency of the second kind in `modules` is named in
    /// [`orion_axl::Declarations::unused_deps`], with the place its
    /// languages would take, so an error about a language no used module
    /// declares can say which flag would use it, and `aspect setup generate`
    /// can use it.
    pub fn generate_languages(root: &Mod, modules: &[Mod]) -> orion_axl::Declarations {
        /// Adds to `refs` the languages `m` declares, those after `slot` of
        /// its deps alone when given.
        fn push(refs: &mut Vec<orion_axl::ExtensionRef>, m: &Mod, slot: Option<usize>) {
            refs.extend(
                m.uses(UseKind::GenerateLanguage)
                    .filter(|u| slot.is_none_or(|s| u.after_deps == s))
                    .map(|u| orion_axl::ExtensionRef {
                        module: m.name.clone(),
                        root: m.root.clone(),
                        file: PathBuf::from(&u.label),
                        symbols: u.symbols.clone(),
                    }),
            );
        }
        let mut refs = Vec::new();
        for m in modules
            .iter()
            .filter(|m| !root.deps.iter().any(|d| d.name() == &m.name))
        {
            push(&mut refs, m, None);
        }
        let mut unused_deps = Vec::new();
        for slot in 0..=root.deps.len() {
            push(&mut refs, root, Some(slot));
            let Some(dep) = root.deps.get(slot) else {
                continue;
            };
            let Some(m) = modules.iter().find(|m| &m.name == dep.name()) else {
                continue;
            };
            if dep.auto_use().takes(UseKind::GenerateLanguage) {
                push(&mut refs, m, None);
            } else {
                unused_deps.push(orion_axl::UnusedDep {
                    module: m.name.clone(),
                    root: m.root.clone(),
                    refs_before: refs.len(),
                });
            }
        }
        orion_axl::Declarations {
            refs,
            order: root.generate_language_order.clone(),
            unused_deps,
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

#[derive(Clone, Debug, ProvidesStaticType, Allocative, PartialEq, Eq)]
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

    pub fn auto_use(&self) -> AutoUse {
        match self {
            Dep::Local(local) => local.auto_use,
            Dep::Remote(remote) => remote.auto_use,
        }
    }

    pub fn auto_use_mut(&mut self) -> &mut AutoUse {
        match self {
            Dep::Local(local) => &mut local.auto_use,
            Dep::Remote(remote) => &mut remote.auto_use,
        }
    }
}

/// Which declarations in a dependency's own `MODULE.aspect` the workspace
/// takes, set by `auto_use_tasks`, `auto_use_features` and
/// `auto_use_generate_languages` on its `axl_local_dep` or
/// `axl_archive_dep`. `tasks` registers the tasks its `use_task` calls
/// name, `features` the features its `use_feature` calls name, and
/// `generate_languages` adds the languages its `use_generate_language`
/// calls name to those `aspect generate` runs. With none, the dependency is
/// only a module to `load()` from. The builtins take everything.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Allocative)]
pub struct AutoUse {
    pub tasks: bool,
    pub features: bool,
    pub generate_languages: bool,
}

impl AutoUse {
    pub const ALL: AutoUse = AutoUse {
        tasks: true,
        features: true,
        generate_languages: true,
    };

    /// Whether the workspace takes anything from the dependency's
    /// `MODULE.aspect`, and so has to read it.
    pub fn any(self) -> bool {
        UseKind::ALL.into_iter().any(|kind| self.takes(kind))
    }

    /// Whether the workspace takes the dependency's declarations of `kind`.
    pub fn takes(self, kind: UseKind) -> bool {
        match kind {
            UseKind::Task => self.tasks,
            UseKind::Feature => self.features,
            UseKind::GenerateLanguage => self.generate_languages,
        }
    }

    /// The `axl_local_dep` and `axl_archive_dep` flag that takes a
    /// dependency's declarations of `kind`.
    pub fn flag(kind: UseKind) -> &'static str {
        match kind {
            UseKind::Task => "auto_use_tasks",
            UseKind::Feature => "auto_use_features",
            UseKind::GenerateLanguage => "auto_use_generate_languages",
        }
    }
}

#[derive(Clone, Debug, ProvidesStaticType, NoSerialize, Allocative, Display, PartialEq, Eq)]
#[display("AxlLocalDep")]
pub struct AxlLocalDep {
    pub name: String,
    pub path: PathBuf,
    pub auto_use: AutoUse,
}

#[starlark_value(type = "AxlLocalDep")]
impl<'v> StarlarkValue<'v> for AxlLocalDep {}

starlark_simple_value!(AxlLocalDep);

#[derive(Clone, Debug, ProvidesStaticType, NoSerialize, Allocative, Display, PartialEq, Eq)]
#[display("AxlArchiveDep")]
pub struct AxlArchiveDep {
    pub urls: Vec<String>,
    #[allocative(skip)]
    pub integrity: Option<Integrity>,
    pub dev: bool,
    pub name: String,
    pub strip_prefix: String,
    pub auto_use: AutoUse,
}

#[starlark_value(type = "AxlArchiveDep")]
impl<'v> StarlarkValue<'v> for AxlArchiveDep {}

starlark_simple_value!(AxlArchiveDep);

#[cfg(test)]
mod tests {
    use super::*;

    /// Module `name`, rooted at `/<name>`, declaring language `<l>` of
    /// `<l>.axl` after `after_deps` deps for each `(l, after_deps)`.
    fn module(name: &str, languages: &[(&str, usize)]) -> Mod {
        let mut m = Mod::new(
            PathBuf::from("/ws"),
            name.to_owned(),
            PathBuf::from("/").join(name),
        );
        m.uses = languages
            .iter()
            .map(|(lang, after_deps)| Use {
                kind: UseKind::GenerateLanguage,
                label: format!("{lang}.axl"),
                path: m.root.join(format!("{lang}.axl")),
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
            auto_use: AutoUse::ALL,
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
        let declarations = Mod::generate_languages(&root, &modules);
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

    /// The root's dependencies that do not use their generate languages are
    /// named, with their roots and the places their languages would take
    /// among the files, in declaration order; one that does, and one that
    /// was not loaded, are not.
    #[test]
    fn the_dependencies_whose_languages_are_unused_are_named() {
        let mut root = module(AXL_ROOT_MODULE_NAME, &[("r", 2)]);
        root.add_dep(dep("used"));
        for name in ["off", "unloaded", "also_off"] {
            root.add_dep(Dep::Local(AxlLocalDep {
                name: name.to_owned(),
                path: PathBuf::from(name),
                auto_use: AutoUse {
                    tasks: true,
                    ..AutoUse::default()
                },
            }));
        }
        let modules = [
            module("also_off", &[]),
            module("used", &[("u", 0)]),
            module("off", &[]),
        ];
        let declarations = Mod::generate_languages(&root, &modules);
        assert_eq!(order(&declarations), ["used:u", "root:r"]);
        assert_eq!(
            declarations.unused_deps,
            [
                orion_axl::UnusedDep {
                    module: "off".to_owned(),
                    root: PathBuf::from("/off"),
                    refs_before: 1,
                },
                orion_axl::UnusedDep {
                    module: "also_off".to_owned(),
                    root: PathBuf::from("/also_off"),
                    refs_before: 2,
                },
            ]
        );
    }

    #[test]
    fn the_root_order_goes_with_the_declarations() {
        let mut root = module(AXL_ROOT_MODULE_NAME, &[("a", 0)]);
        root.generate_language_order = Some(vec!["a".to_owned()]);
        assert_eq!(
            Mod::generate_languages(&root, &[]).order,
            Some(vec!["a".to_owned()])
        );
    }

    /// A dependency is refused when one of its name is declared already,
    /// whatever its other fields or kind.
    #[test]
    fn add_dep_refuses_a_second_dependency_of_one_name() {
        let mut root = module(AXL_ROOT_MODULE_NAME, &[]);
        assert!(root.add_dep(dep("go")));
        assert!(!root.add_dep(dep("go")));
        assert!(!root.add_dep(Dep::Remote(AxlArchiveDep {
            urls: vec!["https://example.com/go.tar.gz".to_owned()],
            integrity: None,
            dev: true,
            name: "go".to_owned(),
            strip_prefix: String::new(),
            auto_use: AutoUse::default(),
        })));
        assert!(root.add_dep(dep("py")));
        assert_eq!(root.deps, [dep("go"), dep("py")]);
    }
}
