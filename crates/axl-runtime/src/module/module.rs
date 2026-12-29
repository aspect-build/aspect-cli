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
    /// declaration order, which is the order their tasks load in.
    pub deps: Vec<Dep>,
    /// The `use_task` and `use_feature` declarations, in declaration order
    /// ([`Mod::declare`]).
    pub uses: Vec<Use>,
}

/// What a `use_*` declaration of a MODULE.aspect makes available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UseKind {
    /// Tasks (and task groups), from `use_task`.
    Task,
    /// A feature, from `use_feature`.
    Feature,
}

impl UseKind {
    pub const ALL: [UseKind; 2] = [UseKind::Task, UseKind::Feature];

    /// What the declarations make available, in the plural, as messages
    /// name it.
    pub fn noun(self) -> &'static str {
        match self {
            UseKind::Task => "tasks",
            UseKind::Feature => "features",
        }
    }
}

/// A `use_task` or `use_feature` declaration: a file of the module and the
/// symbols of it to use.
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
}

impl Mod {
    pub fn new(root_dir: PathBuf, name: String, root: PathBuf) -> Self {
        Self {
            root_dir,
            name,
            root,
            deps: Vec::new(),
            uses: Vec::new(),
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
    /// names, relative to the module's root, after the declarations so far.
    /// The one path every `use_*` function of a MODULE.aspect takes. Fails
    /// when `label` leaves the module root. `use_task` lines naming one file
    /// add their symbols to its first declaration.
    pub fn declare(&mut self, kind: UseKind, label: String, symbols: Vec<String>) -> Result<()> {
        let path = join_confined(&self.root, Path::new(&label))?;
        if kind == UseKind::Task
            && let Some(u) = self
                .uses
                .iter_mut()
                .find(|u| u.kind == kind && u.path == path)
        {
            u.symbols.extend(symbols);
            return Ok(());
        }
        self.uses.push(Use {
            kind,
            label,
            path,
            symbols,
        });
        Ok(())
    }

    /// The module's declarations of `kind`, in declaration order.
    pub fn uses(&self, kind: UseKind) -> impl Iterator<Item = &Use> {
        self.uses.iter().filter(move |u| u.kind == kind)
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
}

/// Which declarations in a dependency's own `MODULE.aspect` the workspace
/// takes, set by `auto_use_tasks` and `auto_use_features` on its
/// `axl_local_dep` or `axl_archive_dep`. `tasks` registers the tasks its
/// `use_task` calls name, and `features` the features its `use_feature`
/// calls name. With neither, the dependency is only a module to `load()`
/// from. The builtins take both.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Allocative)]
pub struct AutoUse {
    pub tasks: bool,
    pub features: bool,
}

impl AutoUse {
    pub const ALL: AutoUse = AutoUse {
        tasks: true,
        features: true,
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
        }
    }

    /// The `axl_local_dep` and `axl_archive_dep` flag that takes a
    /// dependency's declarations of `kind`.
    pub fn flag(kind: UseKind) -> &'static str {
        match kind {
            UseKind::Task => "auto_use_tasks",
            UseKind::Feature => "auto_use_features",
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

    fn module(name: &str) -> Mod {
        Mod::new(
            PathBuf::from("/ws"),
            name.to_owned(),
            PathBuf::from("/").join(name),
        )
    }

    fn dep(name: &str) -> Dep {
        Dep::Local(AxlLocalDep {
            name: name.to_owned(),
            path: PathBuf::from(name),
            auto_use: AutoUse::ALL,
        })
    }

    /// A dependency is refused when one of its name is declared already,
    /// whatever its other fields or kind.
    #[test]
    fn add_dep_refuses_a_second_dependency_of_one_name() {
        let mut root = module(AXL_ROOT_MODULE_NAME);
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
