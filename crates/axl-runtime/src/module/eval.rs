use std::fs;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use starlark::environment::Globals;
use starlark::environment::GlobalsBuilder;
use starlark::environment::Module;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::syntax::AstModule;
use starlark::syntax::Dialect;
use starlark::values;
use starlark::values::list::UnpackList;
use starlark::values::list_or_tuple::UnpackListOrTuple;

use crate::module::AutoUse;
use crate::module::AxlLocalDep;
use crate::module::Dep;

use super::super::eval::{EvalError, validate_module_name};

use super::module::{AxlArchiveDep, Mod, UseKind};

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

    /// Declares a dependency on an AXL module fetched as a `.tar.gz` archive
    /// from `urls`, checked against `integrity` and unpacked with its
    /// leading `strip_prefix` directory removed. Files load from it as
    /// `@<name>//path.axl`. `dev` must be `True`: only the workspace's own
    /// dependencies are supported, and in a dependency's own `MODULE.aspect`
    /// the declaration is ignored, as Bazel ignores the dev dependencies of a
    /// module that is not the root.
    ///
    /// The dependency's own `MODULE.aspect` takes effect only as far as the
    /// workspace opts in: `auto_use_tasks = True` registers the tasks its
    /// `use_task` calls name, `auto_use_features = True` the features its
    /// `use_feature` calls name, and `auto_use_generate_languages = True`
    /// adds the languages its `use_generate_language` calls name to those
    /// `aspect generate` runs, at the place the dependency is declared. All
    /// three default to `False`.
    ///
    /// Example:
    /// ```
    /// axl_archive_dep(
    ///     name = "my_tasks",
    ///     urls = ["https://github.com/owner/my-tasks/archive/refs/tags/v1.0.0.tar.gz"],
    ///     integrity = "sha512-...",
    ///     strip_prefix = "my-tasks-1.0.0",
    ///     auto_use_tasks = True,
    ///     auto_use_features = True,
    ///     dev = True,
    /// )
    /// ```
    fn axl_archive_dep<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(require = named, default = String::new())] integrity: String, // allow unset integrity; it is required but we'll error out later with a more helpful error message
        #[starlark(require = named)] urls: UnpackList<String>,
        #[starlark(require = named)] dev: bool,
        #[starlark(require = named, default = false)] auto_use_tasks: bool,
        #[starlark(require = named, default = false)] auto_use_features: bool,
        #[starlark(require = named, default = false)] auto_use_generate_languages: bool,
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

        let integrity = if integrity.is_empty() {
            None
        } else {
            Some(integrity.parse()?)
        };

        let store = Mod::from_eval(eval)?;
        if ignored_in_dep(store, "axl_archive_dep", &name) {
            return Ok(values::none::NoneType);
        }

        let success = store.add_dep(Dep::Remote(AxlArchiveDep {
            name: name.to_owned(),
            strip_prefix,
            integrity,
            auto_use: AutoUse {
                tasks: auto_use_tasks,
                features: auto_use_features,
                generate_languages: auto_use_generate_languages,
            },
            urls: urls.items,
            dev: true,
        }));

        if !success {
            anyhow::bail!("duplicate axl dep `{}` was declared previously.", name)
        }

        Ok(values::none::NoneType)
    }

    /// Declares a dependency on an AXL module in a directory on disk, such as
    /// a checkout under development. A relative `path` resolves against the
    /// workspace root, the directory holding the workspace's `MODULE.aspect`.
    /// Files load from it as `@<name>//path.axl`.
    ///
    /// In a dependency's own `MODULE.aspect` the declaration is ignored and
    /// its `path` never read, as Bazel ignores a `local_path_override` in a
    /// module that is not the root.
    ///
    /// `auto_use_tasks`, `auto_use_features` and `auto_use_generate_languages`
    /// opt in to the dependency's `use_task`, `use_feature` and
    /// `use_generate_language` declarations, as for `axl_archive_dep`.
    ///
    /// Example:
    /// ```
    /// axl_local_dep(
    ///     name = "my_tasks",
    ///     path = "../my-tasks",
    ///     auto_use_tasks = True,
    /// )
    /// ```
    fn axl_local_dep<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(require = named)] path: String,
        #[starlark(require = named, default = false)] auto_use_tasks: bool,
        #[starlark(require = named, default = false)] auto_use_features: bool,
        #[starlark(require = named, default = false)] auto_use_generate_languages: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::none::NoneType> {
        refuse_reserved_dep_name("axl_local_dep", &name)?;
        validate_module_name(&name)?;

        let store = Mod::from_eval(eval)?;
        if ignored_in_dep(store, "axl_local_dep", &name) {
            return Ok(values::none::NoneType);
        }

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
            auto_use: AutoUse {
                tasks: auto_use_tasks,
                features: auto_use_features,
                generate_languages: auto_use_generate_languages,
            },
        }));

        if !success {
            anyhow::bail!("duplicate axl dep `{}` was declared previously.", name)
        }

        Ok(values::none::NoneType)
    }

    /// Declares tasks to load: `label` is a `.axl` file of this module,
    /// relative to its root, and each symbol names a task or task group it
    /// exports.
    ///
    /// Example:
    /// ```
    /// use_task("tools/deploy.axl", "deploy")
    /// ```
    fn use_task<'v>(
        #[starlark(require = pos)] label: String,
        #[starlark(args)] symbols: UnpackListOrTuple<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::none::NoneType> {
        Mod::from_eval(eval)?.declare(UseKind::Task, label, symbols.items)?;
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
        Mod::from_eval(eval)?.declare(UseKind::Feature, label, vec![symbol])?;
        Ok(values::none::NoneType)
    }

    /// Declares languages for `aspect generate`: `label` is a `.axl` file of
    /// this module, relative to its root, and each symbol names a
    /// `generate.language(...)` value it exports.
    ///
    /// Example:
    /// ```
    /// use_generate_language("tools/go.axl", "go", "proto")
    /// ```
    fn use_generate_language<'v>(
        #[starlark(require = pos)] label: String,
        #[starlark(args)] symbols: UnpackListOrTuple<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::none::NoneType> {
        Mod::from_eval(eval)?.declare(UseKind::GenerateLanguage, label, symbols.items)?;
        Ok(values::none::NoneType)
    }

    /// Sets the order the languages of `aspect generate` run in: every
    /// language the modules declare with `use_generate_language`, the root's
    /// and its dependencies', by language name, each exactly once. Without
    /// it, languages run in declaration order. Only the root `MODULE.aspect`
    /// may call it, at most once.
    ///
    /// Example:
    /// ```
    /// generate_language_order(["proto", "go", "js"])
    /// ```
    fn generate_language_order<'v>(
        #[starlark(require = pos)] names: UnpackList<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::none::NoneType> {
        let r#mod = Mod::from_eval(eval)?;
        if !r#mod.is_root() {
            anyhow::bail!(
                "generate_language_order: only the root MODULE.aspect sets the order generate languages run in; remove the call from the MODULE.aspect of module `{}`",
                r#mod.name
            );
        }
        if r#mod.generate_language_order.is_some() {
            anyhow::bail!(
                "generate_language_order is called more than once in the root MODULE.aspect; keep one call"
            );
        }
        r#mod.generate_language_order = Some(names.items);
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

/// The globals of MODULE.aspect files: AXL's base globals
/// ([`axl_types::base::globals`]) and the declarations a MODULE.aspect makes.
pub fn get_globals() -> Globals {
    axl_types::base::globals().with(register_globals).build()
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

/// Whether `r#mod` is a dependency rather than the workspace, so that its
/// `rule` declaring the dependency `name` is ignored: dependencies of
/// dependencies are not fetched or loaded. Names the ignored dependency in a
/// debug line.
fn ignored_in_dep(r#mod: &Mod, rule: &str, name: &str) -> bool {
    if r#mod.is_root() {
        return false;
    }
    crate::trace!(
        "module @{}: ignoring its {rule} `{name}`: only the workspace's own dependencies are used",
        r#mod.name
    );
    true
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

    /// The dialect of MODULE.aspect files: AXL's, without `def`, `lambda`
    /// or `load`, so a MODULE.aspect is a flat list of declarations.
    fn dialect() -> Dialect {
        Dialect {
            enable_def: false,
            enable_lambda: false,
            enable_load: false,
            ..axl_types::base::dialect()
        }
    }

    pub fn evaluate(&self, name: String, root: PathBuf) -> Result<Mod, EvalError> {
        let module_boundary_path = &root.join(AXL_MODULE_FILE);
        if !module_boundary_path.exists() {
            return Ok(Mod::new(self.root_dir.to_path_buf(), name, root));
        }
        // One flat message, as in `AxlLoader::eval_module_inner`: a
        // `.with_context()` would reach the user as a separate "Caused
        // by:" paragraph, `UnknownError` being transparent and anyhow's
        // Debug rendering what the CLI prints.
        let contents = fs::read_to_string(module_boundary_path)
            .map_err(|e| anyhow::anyhow!("{}: {}", module_boundary_path.display(), e))?;
        self.evaluate_source(name, root, contents)
    }

    /// Evaluate `contents` as the `MODULE.aspect` of the module `name` at
    /// `root`, as [`ModEvaluator::evaluate`] evaluates the file there, such
    /// as a root `MODULE.aspect` that `aspect setup generate` is about to
    /// write.
    pub fn evaluate_source(
        &self,
        name: String,
        root: PathBuf,
        contents: String,
    ) -> Result<Mod, EvalError> {
        let axl_filename = if name == AXL_ROOT_MODULE_NAME {
            AXL_MODULE_FILE.to_string()
        } else {
            format!("{}/{}", root.to_str().unwrap(), AXL_MODULE_FILE)
        };
        let mut r#mod = Mod::new(self.root_dir.to_path_buf(), name, root);
        let ast = AstModule::parse(&axl_filename, contents, &self.dialect)?;
        Module::with_temp_heap(|module| {
            let mut eval = Evaluator::new(&module);
            eval.set_print_handler(&crate::out::TOLERANT_PRINT_HANDLER);
            eval.extra_mut = Some(&mut r#mod);
            eval.eval_module(ast, &self.globals)?;
            Ok::<_, starlark::Error>(())
        })?;
        Ok(r#mod)
    }

    /// Evaluate the dependency `name` at `root`. Of its `MODULE.aspect`, it
    /// keeps the declarations of each [`UseKind`] only when `auto_use` takes
    /// that kind ([`AutoUse::takes`]). A dependency that takes nothing is
    /// only a module to `load()` from, so its `MODULE.aspect` is not read.
    /// The declarations it reads but leaves out are named in a debug line
    /// per kind, as are the dependency's own `axl_local_dep` and
    /// `axl_archive_dep` declarations, which are ignored.
    pub fn evaluate_dep(
        &self,
        name: String,
        root: PathBuf,
        auto_use: AutoUse,
    ) -> Result<Mod, EvalError> {
        if !auto_use.any() {
            return Ok(Mod::new(self.root_dir.to_path_buf(), name, root));
        }
        let mut r#mod = self.evaluate(name, root)?;
        for kind in UseKind::ALL {
            if auto_use.takes(kind) {
                continue;
            }
            let mut symbols: Vec<&str> = r#mod
                .uses(kind)
                .flat_map(|u| u.symbols.iter().map(String::as_str))
                .collect();
            symbols.sort_unstable();
            trace_unused(&r#mod.name, kind, &symbols);
        }
        r#mod.uses.retain(|u| auto_use.takes(u.kind));
        Ok(r#mod)
    }
}

/// Name in a debug line the `symbols` of `kind` that the dependency `name`
/// declares but the workspace leaves out, and the flag that takes them;
/// nothing when there are none.
fn trace_unused(name: &str, kind: UseKind, symbols: &[&str]) {
    if !symbols.is_empty() {
        crate::trace!(
            "module @{name}: not using its {} {} (set {} = True to use them)",
            kind.noun(),
            symbols.join(", "),
            AutoUse::flag(kind)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::UseKind;

    /// Evaluate `module_aspect` as a workspace's MODULE.aspect.
    fn evaluate(module_aspect: &str) -> Result<Mod, EvalError> {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir(dir.path().join("dep")).expect("dep dir");
        std::fs::write(dir.path().join(AXL_MODULE_FILE), module_aspect).expect("MODULE.aspect");
        ModEvaluator::new(dir.path().to_path_buf())
            .evaluate(AXL_ROOT_MODULE_NAME.to_string(), dir.path().to_path_buf())
    }

    /// `use_task`, `use_feature` and `use_generate_language` take one path:
    /// each is recorded in declaration order, kinds interleaved, with the
    /// file joined onto the module root and the deps declared before it, and
    /// `use_task` lines naming one file share its first declaration.
    #[test]
    fn every_use_is_one_declaration_in_order() {
        let m = evaluate(
            r#"
use_feature("f.axl", "F")
use_task("t.axl", "a")
axl_local_dep(name = "mine", path = "dep")
use_feature("g.axl", "G")
use_generate_language("l.axl", "g", "h")
use_task("./t.axl", "b")
"#,
        )
        .unwrap();
        let uses: Vec<_> = m
            .uses
            .iter()
            .map(|u| {
                (
                    u.kind,
                    u.label.as_str(),
                    u.path.strip_prefix(&m.root).unwrap().to_owned(),
                    u.symbols.join(","),
                    u.after_deps,
                )
            })
            .collect();
        assert_eq!(
            uses,
            [
                (
                    UseKind::Feature,
                    "f.axl",
                    PathBuf::from("f.axl"),
                    "F".to_owned(),
                    0
                ),
                (
                    UseKind::Task,
                    "t.axl",
                    PathBuf::from("t.axl"),
                    "a,b".to_owned(),
                    0
                ),
                (
                    UseKind::Feature,
                    "g.axl",
                    PathBuf::from("g.axl"),
                    "G".to_owned(),
                    1
                ),
                (
                    UseKind::GenerateLanguage,
                    "l.axl",
                    PathBuf::from("l.axl"),
                    "g,h".to_owned(),
                    1
                ),
            ]
        );
    }

    /// No declaration may name a file outside its module, and a generate
    /// language must name a `.axl` file and at least one language.
    #[test]
    fn a_use_outside_the_module_is_refused_for_every_kind() {
        for call in [
            "use_task(\"../x.axl\", \"a\")",
            "use_feature(\"../x.axl\", \"F\")",
            "use_generate_language(\"../x.axl\", \"g\")",
        ] {
            let err = format!("{:?}", evaluate(call).unwrap_err());
            assert!(err.contains("is outside of"), "{call}: {err}");
        }
        let err = format!(
            "{:?}",
            evaluate("use_generate_language(\"g.axl\")").unwrap_err()
        );
        assert!(
            err.contains("use_generate_language(\"g.axl\") names no language to use"),
            "{err}"
        );
        let err = format!(
            "{:?}",
            evaluate("use_generate_language(\"g.star\", \"g\")").unwrap_err()
        );
        assert!(
            err.contains("use_generate_language: \"g.star\" must name a .axl file"),
            "{err}"
        );
    }

    /// Only the root sets the run order of the generate languages, once.
    #[test]
    fn the_generate_language_order_is_the_roots_and_set_once() {
        let m = evaluate("generate_language_order([\"b\", \"a\"])\n").unwrap();
        assert_eq!(
            m.generate_language_order,
            Some(vec!["b".to_owned(), "a".to_owned()])
        );
        let err = format!(
            "{:?}",
            evaluate("generate_language_order([\"a\"])\ngenerate_language_order([\"a\"])\n")
                .unwrap_err()
        );
        assert!(
            err.contains("generate_language_order is called more than once"),
            "{err}"
        );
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

    /// A MODULE.aspect sees exactly AXL's base globals and its own
    /// declarations, and its dialect is AXL's without `def`, `lambda` or
    /// `load`.
    #[test]
    fn module_globals_are_the_base_globals_and_the_declarations() {
        let names = |globals: Globals| {
            let mut names: Vec<String> = globals.names().map(|n| n.to_string()).collect();
            names.sort();
            names.dedup();
            names
        };
        let mut expected = names(axl_types::base::globals().build());
        expected.extend(names(GlobalsBuilder::new().with(register_globals).build()));
        expected.sort();
        expected.dedup();
        assert_eq!(names(get_globals()), expected);

        let dialect = ModEvaluator::dialect();
        assert!(!dialect.enable_def && !dialect.enable_lambda && !dialect.enable_load);
        assert_eq!(
            Dialect {
                enable_def: true,
                enable_lambda: true,
                enable_load: true,
                ..dialect
            },
            axl_types::base::dialect(),
        );
    }

    /// A second dependency of a name declared already is refused, whichever
    /// kinds the two are.
    #[test]
    fn a_duplicate_dep_name_is_refused() {
        let local = r#"axl_local_dep(name = "x", path = "dep")"#;
        let archive = r#"axl_archive_dep(name = "x", urls = ["https://x/a.tar.gz"], dev = True)"#;
        for (first, second) in [
            (local, local),
            (local, archive),
            (archive, local),
            (archive, archive),
        ] {
            let module_aspect = format!("{first}\n{second}\n");
            let err = evaluate(&module_aspect).expect_err("a duplicate dep is refused");
            assert!(
                format!("{err:?}").contains("duplicate axl dep `x` was declared previously."),
                "{module_aspect}: {err:?}"
            );
        }
    }

    /// `auto_use_tasks`, `auto_use_features` and
    /// `auto_use_generate_languages` each set their own part of a
    /// dependency's [`AutoUse`], on both kinds of dependency, and all
    /// default to off.
    #[test]
    fn auto_use_flags_set_what_a_dep_takes() {
        let flags = [
            "auto_use_tasks",
            "auto_use_features",
            "auto_use_generate_languages",
        ];
        for set in 0..8u8 {
            let on = |i: usize| set & (1 << i) != 0;
            let args: String = (0..flags.len())
                .filter(|&i| on(i))
                .map(|i| format!(", {} = True", flags[i]))
                .collect();
            let want = AutoUse {
                tasks: on(0),
                features: on(1),
                generate_languages: on(2),
            };
            for rule in [
                format!(r#"axl_local_dep(name = "dep", path = "dep"{args})"#),
                format!(
                    r#"axl_archive_dep(name = "dep", urls = ["https://x/a.tar.gz"], dev = True{args})"#
                ),
            ] {
                let r#mod = evaluate(&rule).unwrap_or_else(|e| panic!("{rule}: {e:?}"));
                let dep = r#mod.deps.first().expect("one dep");
                assert_eq!(dep.auto_use(), want, "{rule}");
            }
        }
    }

    /// A dependency's module keeps the declarations of each kind only when
    /// its [`AutoUse`] takes that kind; one that takes nothing is not read,
    /// so a `MODULE.aspect` that would not even parse costs nothing.
    #[test]
    fn evaluate_dep_keeps_only_what_it_auto_uses() {
        let dir = tempfile::tempdir().expect("temp dir");
        let dep = dir.path().join("dep");
        std::fs::create_dir(&dep).expect("dep dir");
        std::fs::write(
            dep.join(AXL_MODULE_FILE),
            "use_task(\"tasks.axl\", \"t\")\nuse_feature(\"feature.axl\", \"F\")\nuse_generate_language(\"go.axl\", \"go\")\n",
        )
        .expect("MODULE.aspect");
        let evaluator = ModEvaluator::new(dir.path().to_path_buf());
        for set in 1..8u8 {
            let auto_use = AutoUse {
                tasks: set & 1 != 0,
                features: set & 2 != 0,
                generate_languages: set & 4 != 0,
            };
            let r#mod = evaluator
                .evaluate_dep("dep".to_string(), dep.clone(), auto_use)
                .expect("evaluates");
            let kept: Vec<_> = r#mod
                .uses
                .iter()
                .map(|u| (u.kind, u.symbols[0].as_str()))
                .collect();
            let want: Vec<_> = [
                (auto_use.tasks, (UseKind::Task, "t")),
                (auto_use.features, (UseKind::Feature, "F")),
                (
                    auto_use.generate_languages,
                    (UseKind::GenerateLanguage, "go"),
                ),
            ]
            .into_iter()
            .filter_map(|(on, kept)| on.then_some(kept))
            .collect();
            assert_eq!(kept, want, "{auto_use:?}");
        }

        std::fs::write(dep.join(AXL_MODULE_FILE), "use_task(").expect("MODULE.aspect");
        let r#mod = evaluator
            .evaluate_dep("dep".to_string(), dep.clone(), AutoUse::default())
            .expect("not read");
        assert_eq!((r#mod.name.as_str(), &r#mod.root), ("dep", &dep));
        assert!(r#mod.uses.is_empty());
        assert!(
            evaluator
                .evaluate_dep("dep".to_string(), dep, AutoUse::ALL)
                .is_err(),
            "a dependency that is used is read"
        );
    }

    /// A dependency's own `axl_local_dep` and `axl_archive_dep` are ignored:
    /// its `MODULE.aspect` evaluates with its `use_task` entries and no
    /// deps, and no `path` is read, whether it would resolve inside the
    /// dependency, outside it or nowhere. The workspace's own still fails on
    /// a missing path, and a dependency's `axl_archive_dep(dev = False)`
    /// still fails, as it does in the workspace.
    #[test]
    fn a_dependencys_own_deps_are_ignored() {
        let dir = tempfile::tempdir().expect("temp dir");
        let dep = dir.path().join("dep");
        std::fs::create_dir_all(dep.join(".aspect/modules/demo")).expect("dep dirs");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&outside).expect("outside dir");
        let declarations = format!(
            r#"
axl_local_dep(name = "demo", path = ".aspect/modules/demo", auto_use_tasks = True)
axl_local_dep(name = "up", path = "../outside")
axl_local_dep(name = "abs", path = {outside:?})
axl_local_dep(name = "gone", path = "missing")
axl_archive_dep(name = "remote", urls = ["https://x/a.tar.gz"], dev = True)
"#
        );
        std::fs::write(
            dep.join(AXL_MODULE_FILE),
            format!("{declarations}use_task(\"tasks.axl\", \"t\")\n"),
        )
        .expect("MODULE.aspect");
        let evaluator = ModEvaluator::new(dir.path().to_path_buf());
        let r#mod = evaluator
            .evaluate_dep("dep".to_string(), dep.clone(), AutoUse::ALL)
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(r#mod.deps.is_empty(), "{:?}", r#mod.deps);
        let task_labels: Vec<_> = r#mod
            .uses(UseKind::Task)
            .map(|u| u.label.as_str())
            .collect();
        assert_eq!(task_labels, ["tasks.axl"]);

        std::fs::write(
            dep.join(AXL_MODULE_FILE),
            r#"axl_archive_dep(name = "remote", urls = ["https://x/a.tar.gz"], dev = False)"#,
        )
        .expect("MODULE.aspect");
        let err = evaluator
            .evaluate_dep("dep".to_string(), dep, AutoUse::ALL)
            .expect_err("a dependency's non-dev dependency fails");
        assert!(
            format!("{err:?}").contains("does not support transitive dependencies"),
            "{err:?}"
        );

        let err = evaluate(r#"axl_local_dep(name = "gone", path = "missing")"#)
            .expect_err("the workspace's own missing path fails");
        assert!(format!("{err:?}").contains("No such file"), "{err:?}");
    }
}
