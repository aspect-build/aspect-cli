use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use anyhow::Result;
use starlark::environment::Globals;
use starlark::environment::GlobalsBuilder;
use starlark::environment::LibraryExtension;
use starlark::environment::Module;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::syntax::AstModule;
use starlark::syntax::Dialect;
use starlark::syntax::DialectTypes;
use starlark::values;
use starlark::values::list::UnpackList;
use starlark::values::list_or_tuple::UnpackListOrTuple;

use crate::module::AxlLocalDep;
use crate::module::Dep;

use super::super::eval::{EvalError, join_confined, validate_module_name};

use super::module::{AxlArchiveDep, Mod, OrionLanguages};

#[starlark_module]
pub fn register_globals(globals: &mut GlobalsBuilder) {
    fn axl_dep<'v>(
        #[allow(unused)]
        #[starlark(require = named)]
        name: String,
        #[allow(unused)]
        #[starlark(require = named)]
        integrity: String,
        #[allow(unused)]
        #[starlark(require = named)]
        urls: UnpackList<String>,
        #[allow(unused)]
        #[starlark(require = named)]
        dev: bool,
        #[allow(unused)]
        #[starlark(require = named, default = false)]
        auto_use_tasks: bool,
        #[allow(unused)]
        #[starlark(require = named, default = String::new())]
        strip_prefix: String,
    ) -> anyhow::Result<values::none::NoneType> {
        Err(anyhow::anyhow!(
            "axl_dep has been renamed to axl_archive_dep"
        ))
    }

    fn local_path_override<'v>(
        #[allow(unused)]
        #[starlark(require = named)]
        name: String,
        #[allow(unused)]
        #[starlark(require = named)]
        path: String,
    ) -> anyhow::Result<values::none::NoneType> {
        Err(anyhow::anyhow!(
            "local_path_override has been renamed to axl_local_dep"
        ))
    }

    fn axl_archive_dep<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(require = named, default = String::new())] integrity: String, // allow unset integrity; it is required but we'll error out later with a more helpful error message
        #[starlark(require = named)] urls: UnpackList<String>,
        #[starlark(require = named)] dev: bool,
        #[starlark(require = named, default = false)] auto_use_tasks: bool,
        #[starlark(require = named, default = String::new())] strip_prefix: String,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::none::NoneType> {
        refuse_reserved_dep_name("axl_archive_dep", &name)?;
        validate_module_name(&name)?;

        if !dev {
            anyhow::bail!("axl_archive_dep does not support transitive dependencies yet.");
        }

        for url in &urls.items {
            if !url.ends_with(".tar.gz") {
                anyhow::bail!("only .tar.gz archives are supported at the moment.")
            }
        }

        let store = Mod::from_eval(eval)?;

        let integrity = if integrity.is_empty() {
            None
        } else {
            Some(integrity.parse()?)
        };

        let success = store.add_dep(Dep::Remote(AxlArchiveDep {
            name: name.to_owned(),
            strip_prefix,
            integrity,
            auto_use_tasks,
            urls: urls.items,
            dev: true,
        }));

        if !success {
            anyhow::bail!("duplicate axl dep `{}` was declared previously.", name)
        }

        Ok(values::none::NoneType)
    }

    fn axl_local_dep<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(require = named)] path: String,
        #[starlark(require = named, default = false)] auto_use_tasks: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::none::NoneType> {
        refuse_reserved_dep_name("axl_local_dep", &name)?;
        validate_module_name(&name)?;

        let store = Mod::from_eval(eval)?;

        let mut abs_path = PathBuf::from(path);
        if !abs_path.is_absolute() {
            abs_path = store.root_dir.join(&abs_path).canonicalize()?;
        }

        let metadata = abs_path
            .metadata()
            .context(format!("failed to stat the path {:?}", abs_path))?;

        if !metadata.is_dir() {
            anyhow::bail!("path `{:?}` is not a directory", abs_path);
        }

        let success = store.add_dep(Dep::Local(AxlLocalDep {
            name: name.to_owned(),
            path: abs_path,
            auto_use_tasks,
        }));

        if !success {
            anyhow::bail!("duplicate axl dep `{}` was declared previously.", name)
        }

        Ok(values::none::NoneType)
    }

    fn use_task<'v>(
        #[starlark(require = pos)] label: String,
        #[starlark(args)] symbols: UnpackListOrTuple<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::none::NoneType> {
        let store = Mod::from_eval(eval)?;
        let absolute_path = join_confined(&store.root, Path::new(&label))?;

        let entry = store.tasks.entry(absolute_path).or_insert((label, vec![]));
        entry.1.extend(symbols);

        Ok(values::none::NoneType)
    }

    /// Declares a feature to load and make globally available.
    ///
    /// The feature's `implementation` function will run after all config.axl files
    /// have been evaluated, injecting behavior into fragment hook lists.
    ///
    /// Example:
    /// ```
    /// use_feature("@aspect//feature/artifacts.axl", "ArtifactUpload")
    /// ```
    fn use_feature<'v>(
        #[starlark(require = pos)] label: String,
        #[starlark(require = pos)] symbol: String,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::none::NoneType> {
        let r#mod = Mod::from_eval(eval)?;
        let absolute_path = join_confined(&r#mod.root, Path::new(&label))?;
        r#mod.features.push((absolute_path, symbol));
        Ok(values::none::NoneType)
    }

    /// Declares Orion languages for `aspect configure`: `label` is a `.axl` file
    /// of this module, relative to its root, and each symbol names an
    /// `orion.language(...)` value it exports.
    ///
    /// Example:
    /// ```
    /// use_orion_language("orion/go.axl", "go", "proto")
    /// ```
    fn use_orion_language<'v>(
        #[starlark(require = pos)] label: String,
        #[starlark(args)] symbols: UnpackListOrTuple<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::none::NoneType> {
        if symbols.items.is_empty() {
            anyhow::bail!("use_orion_language({label:?}) names no language to use");
        }
        if !label.ends_with(".axl") {
            anyhow::bail!("use_orion_language: {label:?} must name a .axl file");
        }
        let r#mod = Mod::from_eval(eval)?;
        join_confined(&r#mod.root, Path::new(&label))?;
        let after_deps = r#mod.deps.len();
        r#mod.orion_languages.push(OrionLanguages {
            file: PathBuf::from(label),
            symbols: symbols.items,
            after_deps,
        });
        Ok(values::none::NoneType)
    }

    /// Sets the order Orion languages run in for `aspect configure`: every
    /// language the modules declare with `use_orion_language`, the root's
    /// and its dependencies', by language name, each exactly once. Without
    /// it, languages run in declaration order. Only the root `MODULE.aspect`
    /// may call it, at most once.
    ///
    /// Example:
    /// ```
    /// orion_language_order(["proto", "go", "js"])
    /// ```
    fn orion_language_order<'v>(
        #[starlark(require = pos)] names: UnpackList<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::none::NoneType> {
        let r#mod = Mod::from_eval(eval)?;
        if !r#mod.is_root() {
            anyhow::bail!(
                "orion_language_order: only the root MODULE.aspect sets the order Orion languages run in; remove the call from the MODULE.aspect of module `{}`",
                r#mod.name
            );
        }
        if r#mod.orion_language_order.is_some() {
            anyhow::bail!(
                "orion_language_order is called more than once in the root MODULE.aspect; keep one call"
            );
        }
        r#mod.orion_language_order = Some(names.items);
        Ok(values::none::NoneType)
    }
}

pub const AXL_MODULE_FILE: &str = "MODULE.aspect";

pub const AXL_ROOT_MODULE_NAME: &str = "root";

/// The module the CLI's builtins load as (`@aspect//…`).
pub const AXL_BUILTIN_MODULE_NAME: &str = "aspect";

pub const AXL_USER_MODULE_NAME: &str = "user";

pub const AXL_SCRIPT_EXTENSION: &str = "axl";

pub const AXL_CONFIG_EXTENSION: &str = "config.axl";

pub const AXL_VERSION_EXTENSION: &str = "version.axl";

/// Returns a GlobalsBuilder for MODULE.aspect specific AXL globals, extending
/// various Starlark library extensions with custom top-level functions.
pub fn get_globals() -> Globals {
    let globals = GlobalsBuilder::extended_by(&[
        LibraryExtension::Breakpoint,
        LibraryExtension::CallStack,
        LibraryExtension::Debug,
        LibraryExtension::EnumType,
        LibraryExtension::Filter,
        // NB: `LibraryExtension::Json` is intentionally skipped — we
        // register a custom `json` namespace below that adds `try_decode`
        // alongside `encode`/`decode`. See engine::builtins::register_json.
        LibraryExtension::Map,
        LibraryExtension::NamespaceType,
        LibraryExtension::Partial,
        LibraryExtension::Pprint,
        LibraryExtension::Prepr,
        LibraryExtension::Print,
        LibraryExtension::Pstr,
        LibraryExtension::RecordType,
        LibraryExtension::SetType,
        LibraryExtension::StructType,
        LibraryExtension::Typing,
    ]);
    globals
        .with(crate::engine::builtins::register_json)
        .with(register_globals)
        .build()
}

/// Refuse a dependency named after a module the CLI itself provides: `root`,
/// the workspace, or `aspect`, the builtins, which a dependency would
/// otherwise replace whole.
fn refuse_reserved_dep_name(rule: &str, name: &str) -> anyhow::Result<()> {
    if name == AXL_ROOT_MODULE_NAME {
        anyhow::bail!("{rule} name {name:?} not allowed.");
    }
    if name == AXL_BUILTIN_MODULE_NAME {
        anyhow::bail!(
            "{rule} name {name:?} not allowed: it is reserved for the Aspect CLI's builtins (`@aspect//...`)."
        );
    }
    Ok(())
}

/// Evaluator for MODULE.aspect
#[derive(Debug)]
pub struct ModEvaluator {
    root_dir: PathBuf,
    dialect: Dialect,
    globals: Globals,
}

impl ModEvaluator {
    pub fn new(root_dir: PathBuf) -> Self {
        Self {
            root_dir,
            dialect: ModEvaluator::dialect(),
            globals: get_globals(),
        }
    }

    /// Returns the configured Starlark dialect for MODULE.aspect files.
    fn dialect() -> Dialect {
        Dialect {
            enable_def: false,
            enable_lambda: false,
            enable_load: false,
            enable_load_reexport: false,
            enable_keyword_only_arguments: true,
            enable_positional_only_arguments: true,
            enable_types: DialectTypes::Enable,
            enable_f_strings: true,
            enable_top_level_stmt: true,
            ..Default::default()
        }
    }

    pub fn evaluate(&self, name: String, root: PathBuf) -> Result<Mod, EvalError> {
        let is_root_module = name == AXL_ROOT_MODULE_NAME;
        let axl_filename = if is_root_module {
            AXL_MODULE_FILE.to_string()
        } else {
            format!("{}/{}", root.to_str().unwrap(), AXL_MODULE_FILE)
        };

        let module_boundary_path = &root.join(AXL_MODULE_FILE);

        let mut r#mod = Mod::new(self.root_dir.to_path_buf(), name, root);

        if module_boundary_path.exists() {
            // One flat message, as in `AxlLoader::eval_module_inner`: a
            // `.with_context()` would reach the user as a separate "Caused
            // by:" paragraph, `UnknownError` being transparent and anyhow's
            // Debug rendering what the CLI prints.
            let contents = fs::read_to_string(module_boundary_path)
                .map_err(|e| anyhow::anyhow!("{}: {}", module_boundary_path.display(), e))?;
            let ast = AstModule::parse(&axl_filename, contents, &self.dialect)?;
            Module::with_temp_heap(|module| {
                let mut eval = Evaluator::new(&module);
                eval.set_print_handler(&crate::out::TOLERANT_PRINT_HANDLER);
                eval.extra_mut = Some(&mut r#mod);
                eval.eval_module(ast, &self.globals)?;
                Ok::<_, starlark::Error>(())
            })?;
        }

        Ok(r#mod)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Evaluate `module_aspect` as a workspace's MODULE.aspect.
    fn evaluate(module_aspect: &str) -> Result<Mod, EvalError> {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir(dir.path().join("dep")).expect("dep dir");
        std::fs::write(dir.path().join(AXL_MODULE_FILE), module_aspect).expect("MODULE.aspect");
        ModEvaluator::new(dir.path().to_path_buf())
            .evaluate(AXL_ROOT_MODULE_NAME.to_string(), dir.path().to_path_buf())
    }

    /// A dependency cannot take the name of the workspace or the builtins.
    #[test]
    fn reserved_dep_names_are_refused() {
        for rule in [
            r#"axl_local_dep(name = "{name}", path = "dep")"#,
            r#"axl_archive_dep(name = "{name}", urls = ["https://x/a.tar.gz"], dev = True)"#,
        ] {
            for name in [AXL_ROOT_MODULE_NAME, AXL_BUILTIN_MODULE_NAME] {
                let err = evaluate(&rule.replace("{name}", name))
                    .expect_err("a reserved name is refused");
                assert!(
                    format!("{err:?}").contains("not allowed"),
                    "{rule} {name}: {err:?}"
                );
            }
        }
        let err = evaluate(r#"axl_local_dep(name = "aspect", path = "dep")"#).unwrap_err();
        assert!(
            format!("{err:?}").contains("reserved for the Aspect CLI's builtins"),
            "{err:?}"
        );
        assert!(evaluate(r#"axl_local_dep(name = "mine", path = "dep")"#).is_ok());
    }
}
