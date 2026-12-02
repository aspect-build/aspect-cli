//! The `orion` engine: runs orion-core in-process on a case, with the AXL
//! languages the case names, its Gazelle-style arguments translated into
//! [`orion_core::Options`].
//!
//! Languages come from `orion/extensions/<lang>/` and, for Gazelle's own test
//! languages, `orion/parity/languages/`. A case language with no extension
//! yet is left out, so the case runs with the languages that exist and its
//! core behaviour still shows. Cases settled by Gazelle v2 also run with
//! `visibility`, which v2's `gazelle_binary` always includes, first, and
//! load every other language of the reference `gazelle` binary Orion has,
//! disabled as the reference's `-lang` disables it: Gazelle's load fixer and
//! kind table cover every language a binary has, whichever `-lang` enables.
//! A case with a recorded reference skew keeps to its own languages, as the
//! test binary that wrote its expected output had no others.
//!
//! A case that enables `orion`, aspect-gazelle's host for extensions loaded
//! from `ORION_EXTENSIONS_DIR`, runs after its other languages the ones its
//! `MODULE.aspect` declares with `use_orion_language`, files relative to that
//! directory, as a repository's root module declares them for `aspect configure`.
//!
//! Arguments are read as Gazelle's flag parser reads them: an optional
//! leading `fix` or `update` subcommand, then flags (`-name`, `--name`,
//! `-name=value` or `-name value`, booleans needing `=` for a value) up to
//! the first argument that is not one, then directories. Flags of the core
//! map to options; a language's flag that sets the root value of a
//! directive (`-proto`, `-go_prefix`; see [`LANGUAGE_FLAGS`]) becomes a flag
//! directive, and `-bzlmod` also does; flags of reference languages Orion
//! does not have yet are dropped with their values; any other flag fails
//! the case as Gazelle fails it.
//!
//! A `generated_rules` case runs [`orion_core::run::generate_rules`], which
//! renders each `BUILD.want` directory's generated rules alone, as
//! Gazelle's `TestGenerateRules` does; a `tree` case runs the pipeline. Cases settled by a Gazelle v1 core (`gazelle-v1`,
//! `aspect-gazelle`) recurse and index everything by default, as v1 does,
//! and aspect-gazelle's cases format as the buildtools commit it vendors.
//!
//! The harness runs each case on one worker thread with a fresh in-memory
//! extraction cache, as it runs many cases at once;
//! [`OrionEngine::parallel`] (the `orion-parallel` engine) runs each on
//! every core, and [`OrionEngine::standalone`] runs them as `aspect configure` runs a
//! repository, on every core through a persistent cache, for the
//! performance comparison (`tier2 bench`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bazel_starlark::{Buildtools, IntoProfile};
use orion_axl::ExtensionRef;
use orion_core::{Index, Loaded, Mode, Options, Recursive};

use crate::corpus::Oracle;
use crate::engine::{Engine, EngineInput, EngineOutput};

/// Where each Orion language's extension lives, relative to `orion/`: the
/// module directory, the file and the exported symbol.
const LANGUAGES: &[(&str, &str, &str, &str)] = &[
    (
        "visibility",
        "extensions/visibility",
        "visibility.axl",
        "visibility",
    ),
    ("proto", "extensions/proto", "proto.axl", "proto"),
    ("go", "extensions/go", "go.axl", "go"),
    ("js", "extensions/js", "js.axl", "js"),
    ("bzl", "extensions/bzl", "bzl.axl", "bzl"),
    ("python", "extensions/python", "python.axl", "python"),
    ("kotlin", "extensions/kotlin", "kotlin.axl", "kotlin"),
    ("cc", "extensions/cc", "cc.axl", "cc"),
    (
        "test_filegroup",
        "parity/languages",
        "test_filegroup.axl",
        "test_filegroup",
    ),
    (
        "test_load_for_packed_rules",
        "parity/languages",
        "test_load_for_packed_rules.axl",
        "test_load_for_packed_rules",
    ),
    (
        "test_same_kind_1",
        "parity/languages",
        "test_same_kind.axl",
        "test_same_kind_1",
    ),
    (
        "test_same_kind_2",
        "parity/languages",
        "test_same_kind.axl",
        "test_same_kind_2",
    ),
];

/// How a flag takes its value.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Arity {
    /// A boolean: alone it means true; a value needs `=`.
    Bool,
    /// A value, after `=` or as the next argument.
    Value,
}

/// Flags of reference languages Orion has no extension for yet; the engine
/// drops them with their values.
const FOREIGN_FLAGS: &[(&str, Arity)] =
    &[("custom-load", Arity::Value), ("gitignore", Arity::Bool)];

/// Flags of reference languages that set the root value of a directive, for
/// the languages that declare it: the flag, how it takes its value, the
/// directive, and for a flag that may repeat, what joins its values into
/// the directive's one value. Most set the directive of the same name; Go's
/// `-go_proto_compiler` and `-go_grpc_compiler` repeat into the
/// comma-separated `go_proto_compilers` and `go_grpc_compilers`.
const LANGUAGE_FLAGS: &[(&str, Arity, &str, Option<&str>)] = &[
    ("proto", Arity::Value, "proto", None),
    ("proto_group", Arity::Value, "proto_group", None),
    (
        "proto_import_prefix",
        Arity::Value,
        "proto_import_prefix",
        None,
    ),
    ("build_tags", Arity::Value, "build_tags", None),
    ("go_prefix", Arity::Value, "go_prefix", None),
    ("external", Arity::Value, "external", None),
    (
        "go_naming_convention",
        Arity::Value,
        "go_naming_convention",
        None,
    ),
    (
        "go_naming_convention_external",
        Arity::Value,
        "go_naming_convention_external",
        None,
    ),
    (
        "go_proto_compiler",
        Arity::Value,
        "go_proto_compilers",
        Some(","),
    ),
    (
        "go_grpc_compiler",
        Arity::Value,
        "go_grpc_compilers",
        Some(","),
    ),
    (
        "go_repository_mode",
        Arity::Bool,
        "go_repository_mode",
        None,
    ),
    (
        "go_repository_module_mode",
        Arity::Bool,
        "go_repository_module_mode",
        None,
    ),
];

/// Flags of the core: Gazelle's `fix`/`update` flags.
const CORE_FLAGS: &[(&str, Arity)] = &[
    ("repo_root", Arity::Value),
    ("index", Arity::Bool),
    ("strict", Arity::Bool),
    ("lang", Arity::Value),
    ("bzlmod", Arity::Bool),
    ("mode", Arity::Value),
    ("fix", Arity::Bool),
    ("r", Arity::Bool),
    ("patch", Arity::Value),
    ("print0", Arity::Bool),
    ("cpuprofile", Arity::Value),
    ("memprofile", Arity::Value),
    ("known_import", Arity::Value),
    ("repo_config", Arity::Value),
    ("remove_noop_keep_comments", Arity::Bool),
    ("exclude", Arity::Value),
    ("build_file_name", Arity::Value),
];

/// The engine; it caches loaded languages by language set.
pub struct OrionEngine {
    orion_dir: PathBuf,
    loaded: Mutex<BTreeMap<Vec<String>, Arc<Loaded>>>,
    jobs: usize,
    extract_cache: Option<Arc<orion_extract::Cache>>,
    name: &'static str,
}

impl OrionEngine {
    /// The engine for the `orion/parity` directory `parity_dir`. Each run
    /// uses one worker thread, as the harness runs many cases at once, and
    /// a fresh in-memory extraction cache.
    pub fn new(parity_dir: &Path) -> OrionEngine {
        OrionEngine {
            orion_dir: parity_dir.join(".."),
            loaded: Mutex::new(BTreeMap::new()),
            jobs: 1,
            extract_cache: None,
            name: "orion",
        }
    }

    /// The `orion-parallel` engine: each case on every core, with a fresh
    /// in-memory extraction cache, to check that a parallel run writes what
    /// a serial one does.
    pub fn parallel(parity_dir: &Path) -> OrionEngine {
        OrionEngine {
            jobs: 0,
            name: "orion-parallel",
            ..OrionEngine::new(parity_dir)
        }
    }

    /// The engine running each case as `aspect configure` runs a repository:
    /// with `jobs` worker threads (0 for the available parallelism) and
    /// the extraction cache `cache`.
    pub fn standalone(
        parity_dir: &Path,
        jobs: usize,
        cache: Arc<orion_extract::Cache>,
    ) -> OrionEngine {
        OrionEngine {
            jobs,
            extract_cache: Some(cache),
            ..OrionEngine::new(parity_dir)
        }
    }

    /// The extension files of the languages Orion has of `names`, in that order.
    fn refs(&self, names: &[String]) -> Vec<ExtensionRef> {
        names
            .iter()
            .filter_map(|n| LANGUAGES.iter().find(|(l, ..)| l == n))
            .map(|(_, root, file, symbol)| ExtensionRef {
                module: root.rsplit('/').next().unwrap_or(root).to_owned(),
                root: self.orion_dir.join(root),
                file: PathBuf::from(file),
                symbols: vec![(*symbol).to_owned()],
            })
            .collect()
    }

    /// The languages Orion has of `names`, in that order, then those `module`
    /// declares. Languages of `names` alone are loaded once; a case's own
    /// module is loaded with them on every run, so a language it declares
    /// under a name another one has fails the case.
    fn languages(
        &self,
        names: &[String],
        module: Option<&CaseModule>,
    ) -> anyhow::Result<Arc<Loaded>> {
        let load = |refs: &[ExtensionRef]| -> anyhow::Result<Arc<Loaded>> {
            let extensions = orion_axl::load(refs)?;
            Ok(Arc::new(Loaded {
                specs: extensions.languages.into_iter().map(|l| l.spec).collect(),
                files: extensions.files,
            }))
        };
        if let Some(module) = module {
            let mut refs = self.refs(names);
            refs.extend(module.refs.iter().cloned());
            return load(&refs);
        }
        if let Some(l) = self.loaded.lock().unwrap().get(names) {
            return Ok(l.clone());
        }
        let loaded = load(&self.refs(names))?;
        self.loaded
            .lock()
            .unwrap()
            .insert(names.to_vec(), loaded.clone());
        Ok(loaded)
    }
}

/// The case language that stands for the extensions a case carries in its own
/// tree, as aspect-gazelle's `orion` language loads them from
/// `ORION_EXTENSIONS_DIR`.
const CASE_EXTENSIONS: &str = "orion";

/// The extensions a case carries: the `use_orion_language` declarations of its
/// `MODULE.aspect` (see [`crate::fixture::MODULE`]), files relative to the
/// directory its `ORION_EXTENSIONS_DIR` names, as a repository's root module
/// declares its languages.
struct CaseModule {
    refs: Vec<ExtensionRef>,
}

/// The module of the case `input`, or None when the case does not enable
/// [`CASE_EXTENSIONS`] or has no `MODULE.aspect`.
fn case_module(input: &EngineInput<'_>) -> anyhow::Result<Option<CaseModule>> {
    if !input.languages.iter().any(|l| l == CASE_EXTENSIONS) {
        return Ok(None);
    }
    let Some(text) = input.module else {
        return Ok(None);
    };
    let dir = input.root.join(
        input
            .env
            .get("ORION_EXTENSIONS_DIR")
            .map_or(".", String::as_str),
    );
    let parsed = bazel_starlark::parse("MODULE.aspect", text)
        .map_err(|e| anyhow::anyhow!("MODULE.aspect: {e}"))?;
    let mut refs = Vec::new();
    for call in parsed.file.calls() {
        if call.function_name().as_deref() != Some("use_orion_language") {
            continue;
        }
        let args: Vec<String> = call
            .positional()
            .map(|e| {
                e.as_str().map(str::to_owned).ok_or_else(|| {
                    anyhow::anyhow!("MODULE.aspect: use_orion_language takes string arguments")
                })
            })
            .collect::<anyhow::Result<_>>()?;
        let Some((file, symbols)) = args.split_first().filter(|(_, s)| !s.is_empty()) else {
            anyhow::bail!(
                "MODULE.aspect: use_orion_language names a file and at least one language"
            );
        };
        refs.push(ExtensionRef {
            module: "root".to_owned(),
            root: dir.clone(),
            file: PathBuf::from(file),
            symbols: symbols.to_vec(),
        });
    }
    Ok(Some(CaseModule { refs }))
}

/// Why a case's arguments cannot run.
#[derive(Debug, PartialEq, Eq)]
struct ArgError(String);

/// `input`'s arguments as options, for a case rooted at `root`.
fn options(input: &EngineInput<'_>) -> Result<Options, ArgError> {
    let v1 = input.reference != "gazelle-v2";
    let mut o = Options {
        work_dir: input.root.to_path_buf(),
        repo_root: Some(input.root.to_path_buf()),
        log_prefix: "gazelle: ".to_owned(),
        index: if v1 { Index::All } else { Index::Lazy },
        recursive: if v1 { Recursive::True } else { Recursive::Auto },
        profile: if input.reference == "aspect-gazelle" {
            Buildtools::AtEaa4d125.into_profile()
        } else {
            Buildtools::default().into_profile()
        },
        ..Options::default()
    };
    let mut args = input.arguments;
    if let Some(cmd) = args.first() {
        match cmd.as_str() {
            "fix" => {
                o.fix = true;
                args = &args[1..];
            }
            "update" => args = &args[1..],
            _ => {}
        }
    }
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        let Some(flag) = a.strip_prefix("--").or_else(|| a.strip_prefix('-')) else {
            break;
        };
        if flag.is_empty() {
            break;
        }
        i += 1;
        let (name, inline) = match flag.split_once('=') {
            Some((n, v)) => (n, Some(v.to_owned())),
            None => (flag, None),
        };
        let arity = CORE_FLAGS
            .iter()
            .chain(FOREIGN_FLAGS)
            .find(|(n, _)| *n == name)
            .map(|(_, a)| *a)
            .or_else(|| LANGUAGE_FLAGS.iter().find(|f| f.0 == name).map(|f| f.1))
            .ok_or_else(|| ArgError(format!("flag provided but not defined: -{name}")))?;
        let value = match (arity, inline) {
            (_, Some(v)) => v,
            (Arity::Bool, None) => "true".to_owned(),
            (Arity::Value, None) => {
                let v = args
                    .get(i)
                    .cloned()
                    .ok_or_else(|| ArgError(format!("flag needs an argument: -{name}")))?;
                i += 1;
                v
            }
        };
        let bad =
            |e: anyhow::Error| ArgError(format!("invalid value {value:?} for flag -{name}: {e}"));
        let boolean = || match value.as_str() {
            "1" | "t" | "T" | "TRUE" | "true" | "True" => Ok(true),
            "0" | "f" | "F" | "FALSE" | "false" | "False" => Ok(false),
            _ => Err(ArgError(format!(
                "invalid boolean value {value:?} for -{name}: parse error"
            ))),
        };
        match name {
            "repo_root" => o.repo_root = Some(input.root.join(&value)),
            "index" => o.index = Index::parse(&value).map_err(bad)?,
            "strict" => o.strict = boolean()?,
            "lang" => {
                o.langs = value
                    .split(',')
                    .map(str::to_owned)
                    .filter(|s| !s.is_empty())
                    .collect()
            }
            "mode" => o.mode = Mode::parse(&value).map_err(bad)?,
            "fix" => o.fix = o.fix || boolean()?,
            "r" => o.recursive = Recursive::parse(&value).map_err(bad)?,
            "patch" => o.patch = Some(PathBuf::from(&value)),
            "print0" => o.print0 = boolean()?,
            "remove_noop_keep_comments" => o.remove_noop_keep_comments = boolean()?,
            "exclude" => o.excludes.push(value),
            "build_file_name" => o.build_file_names = value.split(',').map(str::to_owned).collect(),
            "repo_config" => o.repo_config = Some(input.root.join(&value)),
            "bzlmod" => {
                boolean()?;
                o.flag_directives.push(("bzlmod".to_owned(), value));
            }
            _ => {
                if let Some((_, arity, directive, join)) =
                    LANGUAGE_FLAGS.iter().find(|f| f.0 == name)
                {
                    if *arity == Arity::Bool {
                        boolean()?;
                    }
                    let existing = join.and_then(|sep| {
                        o.flag_directives
                            .iter_mut()
                            .find(|(d, _)| d == directive)
                            .map(|e| (e, sep))
                    });
                    match existing {
                        Some((e, sep)) => {
                            e.1.push_str(sep);
                            e.1.push_str(&value);
                        }
                        None => o.flag_directives.push(((*directive).to_owned(), value)),
                    }
                }
            }
        }
    }
    o.dirs = args[i..].to_vec();
    Ok(o)
}

impl OrionEngine {
    /// The languages and options the case `input` runs with, or the output
    /// of a case that cannot run.
    pub fn prepare(&self, input: &EngineInput<'_>) -> Result<(Arc<Loaded>, Options), EngineOutput> {
        let failure = |message: String| EngineOutput {
            exit_code: 1,
            stderr: format!("gazelle: {message}\n"),
            ..EngineOutput::default()
        };
        let options = match options(input) {
            Ok(o) => o,
            Err(ArgError(e)) => {
                return Err(failure(format!("{e}\nTry -help for more information.")));
            }
        };
        let mut options = Options {
            jobs: self.jobs,
            extract_cache: self.extract_cache.clone(),
            ..options
        };
        if self.jobs != 1 {
            options.prefetch = Some(orion_core::Prefetch::start(&options));
        }
        let mut names: Vec<String> = Vec::new();
        if input.reference == "gazelle-v2" {
            names.push("visibility".to_owned());
        }
        for l in input.languages {
            if !names.contains(l) {
                names.push(l.clone());
            }
        }
        let enabled = names.clone();
        if input.reference == "gazelle-v2" && input.reference_skew.is_none() {
            for (name, ..) in LANGUAGES {
                if crate::reference::gazelle_language(name).is_some()
                    && !names.iter().any(|n| n == name)
                {
                    names.push((*name).to_owned());
                }
            }
        }
        let loading = orion_axl::timing::stage("load");
        let loaded = case_module(input).and_then(|m| self.languages(&names, m.as_ref()));
        drop(loading);
        let loaded = match loaded {
            Ok(s) => s,
            Err(e) => return Err(failure(format!("{e:#}"))),
        };
        if input.reference == "gazelle-v2" {
            let loaded: Vec<(&str, &str)> = names
                .iter()
                .filter(|n| LANGUAGES.iter().any(|(l, ..)| l == n))
                .zip(loaded.specs.iter())
                .map(|(n, spec)| (n.as_str(), spec.name.as_str()))
                .collect();
            options.langs = if options.langs.is_empty() {
                loaded
                    .iter()
                    .filter(|(n, _)| enabled.iter().any(|e| e == n))
                    .map(|(_, spec)| (*spec).to_owned())
                    .collect()
            } else {
                options
                    .langs
                    .iter()
                    .map(|l| {
                        loaded
                            .iter()
                            .find(|(n, _)| {
                                crate::reference::gazelle_language(n) == Some(l.as_str())
                            })
                            .map_or_else(|| l.clone(), |(_, spec)| (*spec).to_owned())
                    })
                    .collect()
            };
        }
        Ok((loaded, options))
    }
}

impl Engine for OrionEngine {
    fn name(&self) -> &str {
        self.name
    }

    fn run(&self, input: &EngineInput<'_>) -> EngineOutput {
        let (loaded, options) = match self.prepare(input) {
            Ok(p) => p,
            Err(out) => return out,
        };
        let specs = &loaded.specs;
        let (generated, out) = match input.oracle {
            Oracle::Tree => (BTreeMap::new(), orion_core::run(specs, &options)),
            Oracle::GeneratedRules => {
                let (rendered, out) = orion_core::run::generate_rules(specs, &options);
                let rendered = rendered
                    .into_iter()
                    .map(|(dir, text)| (dir, String::from_utf8_lossy(&text).into_owned()))
                    .collect();
                (rendered, out)
            }
        };
        EngineOutput {
            exit_code: out.exit_code,
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: out.stderr,
            generated,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts(reference: &str, args: &[&str]) -> Result<Options, ArgError> {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let env = BTreeMap::new();
        options(&EngineInput {
            root: Path::new("/ws"),
            arguments: &args,
            env: &env,
            languages: &[],
            module: None,
            reference,
            reference_skew: None,
            oracle: Oracle::Tree,
        })
    }

    #[test]
    fn translates_gazelle_arguments() {
        let o = opts(
            "gazelle-v2",
            &[
                "fix",
                "-mode",
                "diff",
                "-r=false",
                "-index",
                "-go_prefix",
                "x",
                "-go_repository_mode",
                "a",
                "b",
            ],
        )
        .unwrap();
        assert!(o.fix);
        assert_eq!(o.mode, Mode::Diff);
        assert_eq!(o.recursive, Recursive::False);
        assert_eq!(o.index, Index::All);
        assert_eq!(o.dirs, vec!["a", "b"]);
        let o = opts(
            "gazelle-v2",
            &["-lang", "nolang", "-build_file_name=BUILD,BUILD.bazel"],
        )
        .unwrap();
        assert_eq!(o.langs, vec!["nolang"]);
        assert_eq!(o.build_file_names, vec!["BUILD", "BUILD.bazel"]);
        assert_eq!(o.index, Index::Lazy);
        assert_eq!(o.recursive, Recursive::Auto);
        let o = opts(
            "gazelle-v2",
            &["-proto", "package", "-proto_import_prefix=/bar", "d"],
        )
        .unwrap();
        assert_eq!(
            o.flag_directives,
            vec![
                ("proto".into(), "package".into()),
                ("proto_import_prefix".into(), "/bar".into())
            ]
        );
        assert_eq!(o.dirs, vec!["d"]);
        let o = opts(
            "gazelle-v2",
            &[
                "-go_proto_compiler",
                "//a",
                "-go_proto_compiler=//b",
                "-bzlmod",
                "-repo_config=c",
                "-go_repository_mode",
            ],
        )
        .unwrap();
        assert_eq!(
            o.flag_directives,
            vec![
                ("go_proto_compilers".into(), "//a,//b".into()),
                ("bzlmod".into(), "true".into()),
                ("go_repository_mode".into(), "true".into()),
            ]
        );
        assert_eq!(o.repo_config, Some(PathBuf::from("/ws/c")));
    }

    #[test]
    fn v1_cores_recurse_and_index_everything() {
        let o = opts("aspect-gazelle", &[]).unwrap();
        assert_eq!(o.index, Index::All);
        assert_eq!(o.recursive, Recursive::True);
        assert_eq!(o.profile.name, "buildtools_eaa4d125b423");
    }

    #[test]
    fn unknown_flags_fail_as_gazelle_fails() {
        assert_eq!(
            opts("gazelle-v2", &["-nope"]).unwrap_err(),
            ArgError("flag provided but not defined: -nope".into())
        );
        assert!(opts("gazelle-v2", &["-mode"]).is_err());
        assert!(opts("gazelle-v2", &["-mode=update"]).is_err());
    }
}
