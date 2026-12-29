//! The `orion` engine: runs orion-core in-process on a case, with the AXL
//! languages the case names, its Gazelle-style arguments translated into
//! [`orion_core::Options`].
//!
//! Languages come from `orion/extensions/<lang>/` and, for Gazelle's own test
//! languages, `orion/parity/languages/`. A case language with no extension
//! yet is left out, so the case runs with the languages that exist and its
//! core behaviour still shows. Cases settled by Gazelle v2 also run with
//! `visibility`, which v2's `gazelle_binary` always includes, and load every
//! other language of the reference `gazelle` binary Orion has, disabled as
//! the reference's `-lang` disables it: Gazelle's load fixer and kind table
//! cover every language a binary has, whichever `-lang` enables. Their
//! languages run in the binary's order ([`LANGUAGES`] lists them so), which
//! `-lang` does not change, whatever order the case names them in: a
//! language sees only the rules of those before it, so a repository whose
//! own binary runs `go` before `proto` gets no `go_proto_library` from it,
//! but does from the reference. A case with a recorded reference skew keeps
//! to its own languages, in its own order, as the test binary that wrote its
//! expected output had no others.
//!
//! A case that enables `orion`, aspect-gazelle's host for extensions loaded
//! from `ORION_EXTENSIONS_DIR`, runs after its other languages the ones its
//! `MODULE.aspect` declares with `use_generate_language`, files relative to that
//! directory, as a repository's root module declares them for `aspect generate`.
//!
//! Arguments are read as Gazelle's flag parser reads them: an optional
//! leading `fix` or `update` subcommand, then flags (`-name`, `--name`,
//! `-name=value` or `-name value`, booleans needing `=` for a value) up to
//! the first argument that is not one, then directories. Flags of the core
//! map to options; a language's flag that sets the root value of a
//! directive (`-proto`, `-go_prefix`; see [`orion_core::gazelle::FLAGS`])
//! becomes a flag directive; flags of reference languages Orion does not have yet are
//! dropped with their values; any other flag fails the case as Gazelle fails
//! it. Where Orion derives a setting from the repository and Gazelle has a
//! default instead, the case gets Gazelle's: Bzlmod only with `-bzlmod` (or
//! for aspect-gazelle, whose runner always passes it), and the WORKSPACE file
//! as the repository configuration without `-repo_config`.
//!
//! A `generated_rules` case runs [`orion_core::run::generate_rules`], which
//! renders each `BUILD.want` directory's generated rules alone, as
//! Gazelle's `TestGenerateRules` does; a `tree` case runs the pipeline. Cases settled by a Gazelle v1 core (`gazelle-v1`,
//! `aspect-gazelle`) recurse and index everything by default, as v1 does,
//! and aspect-gazelle's cases format as the buildtools commit it vendors,
//! fail on a walk error and honour `.gitignore` files (unless
//! `-gitignore=false`), as its runner does.
//!
//! The harness runs each case on one worker thread with a fresh in-memory
//! extraction cache, as it runs many cases at once;
//! [`OrionEngine::parallel`] (the `orion-parallel` engine) runs each on
//! every core, and [`OrionEngine::standalone`] runs them as `aspect generate` runs a
//! repository, on every core through a persistent cache, for the
//! performance comparison (`tier2 bench`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bazel_starlark::{Buildtools, IntoProfile};
use orion_axl::ExtensionRef;
use orion_core::failure;
use orion_core::gazelle::{self, Arity, Flag};
use orion_core::{Index, Loaded, Mode, Options, Recursive};

use crate::corpus::Oracle;
use crate::engine::{Engine, EngineInput, EngineOutput};

/// Where each Orion language's extension lives, relative to `orion/`: the
/// module directory, the file and the exported symbol. The languages of the
/// reference `gazelle` binary come in its order; `buf`, which only
/// aspect-gazelle's runner builds in, follows them.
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
    ("buf", "extensions/buf", "buf.axl", "buf"),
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
    (
        "test_glob",
        "parity/languages",
        "test_glob.axl",
        "test_glob",
    ),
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

    /// The engine running each case as `aspect generate` runs a repository:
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
            let extensions = orion_axl::Declarations {
                refs,
                order: module.order.clone(),
                unused_deps: Vec::new(),
            }
            .load()?;
            return Ok(Arc::new(Loaded {
                specs: extensions.languages.into_iter().map(|l| l.spec).collect(),
                files: extensions.files,
            }));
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

/// The extensions a case carries: the `use_generate_language` declarations of its
/// `MODULE.aspect` (see [`crate::fixture::MODULE`]), files relative to the
/// directory its `ORION_EXTENSIONS_DIR` names, and the order its
/// `generate_language_order` gives, as a repository's root module declares its
/// languages and the order they run in.
struct CaseModule {
    refs: Vec<ExtensionRef>,
    order: Option<Vec<String>>,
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
    let mut order = None;
    for call in parsed.file.calls() {
        if call.function_name().as_deref() == Some("generate_language_order") {
            if order.is_some() {
                anyhow::bail!("MODULE.aspect: generate_language_order is called more than once");
            }
            order = Some(language_order(call.positional().next())?);
            continue;
        }
        if call.function_name().as_deref() != Some("use_generate_language") {
            continue;
        }
        let args: Vec<String> = call
            .positional()
            .map(|e| {
                e.as_str().map(str::to_owned).ok_or_else(|| {
                    anyhow::anyhow!("MODULE.aspect: use_generate_language takes string arguments")
                })
            })
            .collect::<anyhow::Result<_>>()?;
        let Some((file, symbols)) = args.split_first().filter(|(_, s)| !s.is_empty()) else {
            anyhow::bail!(
                "MODULE.aspect: use_generate_language names a file and at least one language"
            );
        };
        refs.push(ExtensionRef {
            module: "root".to_owned(),
            root: dir.clone(),
            file: PathBuf::from(file),
            symbols: symbols.to_vec(),
        });
    }
    Ok(Some(CaseModule { refs, order }))
}

/// The language names of `generate_language_order`'s argument `list`, a list
/// of string literals.
fn language_order(
    list: Option<&bazel_starlark::starlark_cst::Expr>,
) -> anyhow::Result<Vec<String>> {
    let names = match list {
        Some(bazel_starlark::starlark_cst::Expr::List(l)) => l
            .list
            .iter()
            .map(|e| e.as_str().map(str::to_owned))
            .collect::<Option<Vec<_>>>(),
        _ => None,
    };
    names.ok_or_else(|| {
        anyhow::anyhow!("MODULE.aspect: generate_language_order takes a list of language names")
    })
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
        aspect_gazelle: input.reference == "aspect-gazelle",
        gitignore: input.reference == "aspect-gazelle",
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
        let (arity, kind) = gazelle::flag(name)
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
        let boolean = || {
            orion_core::config::parse_bool(&value).ok_or_else(|| {
                ArgError(format!(
                    "invalid boolean value {value:?} for -{name}: parse error"
                ))
            })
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
            "bzlmod" => o.bzlmod = Some(boolean()?),
            "gitignore" => o.gitignore = boolean()?,
            _ => {
                if let Flag::Directive { directive, join } = kind {
                    if arity == Arity::Bool {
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
                        None => o.flag_directives.push((directive.to_owned(), value)),
                    }
                }
            }
        }
    }
    o.dirs = args[i..].to_vec();
    // Gazelle's defaults, where Orion would derive them from the repository:
    // no Bzlmod (aspect-gazelle's runner always passes `-bzlmod`), and the
    // WORKSPACE file as the repository configuration.
    o.bzlmod = Some(o.bzlmod.unwrap_or(input.reference == "aspect-gazelle"));
    if o.repo_config.is_none() {
        let root = o
            .repo_root
            .clone()
            .unwrap_or_else(|| input.root.to_path_buf());
        o.repo_config = Some(orion_core::config::workspace_file(&root));
    }
    Ok(o)
}

impl OrionEngine {
    /// The languages and options the case `input` runs with, or the output
    /// of a case that cannot run.
    pub fn prepare(&self, input: &EngineInput<'_>) -> Result<(Arc<Loaded>, Options), EngineOutput> {
        let failure = |code: &str, message: String| EngineOutput {
            exit_code: 1,
            stderr: format!("gazelle: {message}\n"),
            failure_codes: vec![code.to_owned()],
            diagnostics: Some(vec![orion_core::failure::Diagnostic {
                level: orion_core::failure::Level::Error,
                code: code.to_owned(),
                subject: None,
            }]),
            ..EngineOutput::default()
        };
        let options = match options(input) {
            Ok(o) => o,
            Err(ArgError(e)) => {
                return Err(failure(
                    failure::INVALID_FLAG,
                    format!("{e}\nTry -help for more information."),
                ));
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
        if input.reference == "gazelle-v2" && input.reference_skew.is_none() {
            names.sort_by_key(|n| LANGUAGES.iter().position(|(l, ..)| l == n));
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
            Err(e) => return Err(failure(failure::LOAD, format!("{e:#}"))),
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
            failure_codes: out.failure_codes.into_iter().collect(),
            diagnostics: Some(out.diagnostics),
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
            orion_only: None,
            oracle: Oracle::Tree,
        })
    }

    #[test]
    fn a_case_module_reads_the_order_its_languages_run_in() {
        let module = |text: &str| {
            let env = BTreeMap::new();
            let languages = vec![CASE_EXTENSIONS.to_owned()];
            case_module(&EngineInput {
                root: Path::new("/ws"),
                arguments: &[],
                env: &env,
                languages: &languages,
                module: Some(text),
                reference: "aspect-gazelle",
                reference_skew: None,
                orion_only: None,
                oracle: Oracle::Tree,
            })
            .map(|m| m.map(|m| m.order))
        };
        let declared =
            "use_generate_language(\"a.axl\", \"a\")\nuse_generate_language(\"b.axl\", \"b\")\n";
        assert_eq!(module(declared).unwrap(), Some(None));
        assert_eq!(
            module(&format!(
                "{declared}generate_language_order([\"b\", \"a\"])\n"
            ))
            .unwrap(),
            Some(Some(vec!["b".to_owned(), "a".to_owned()]))
        );
        for bad in [
            "generate_language_order(\"b\")\n",
            "generate_language_order([b])\n",
            "generate_language_order([\"a\"])\ngenerate_language_order([\"a\"])\n",
        ] {
            assert!(module(bad).is_err(), "{bad}");
        }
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
                ("go_repository_mode".into(), "true".into()),
            ]
        );
        assert_eq!(o.bzlmod, Some(true));
        assert_eq!(o.repo_config, Some(PathBuf::from("/ws/c")));
        let o = opts("gazelle-v2", &[]).unwrap();
        assert_eq!(o.bzlmod, Some(false));
        assert_eq!(o.repo_config, Some(PathBuf::from("/ws/WORKSPACE")));
    }

    #[test]
    fn v1_cores_recurse_and_index_everything() {
        let o = opts("aspect-gazelle", &[]).unwrap();
        assert_eq!(o.index, Index::All);
        assert_eq!(o.recursive, Recursive::True);
        assert_eq!(o.profile.name, "buildtools_eaa4d125b423");
        assert_eq!(o.bzlmod, Some(true));
        assert!(o.aspect_gazelle && o.gitignore);
        assert!(
            !opts("aspect-gazelle", &["-gitignore=false"])
                .unwrap()
                .gitignore
        );
        let v2 = opts("gazelle-v2", &[]).unwrap();
        assert!(!v2.aspect_gazelle && !v2.gitignore);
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
