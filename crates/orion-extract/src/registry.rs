//! The extractor registry: every kind of extraction the CLI can run, each with
//! a stable id and a schema version, and the compiled form of one extraction
//! an extension asks for.
//!
//! A [`Kind`] is either a native extractor (`go_file`, `c_preprocess`,
//! `proto_file`, `js_module`, `python_module`, `kotlin_file`, `jsonc`,
//! `json_document`, `toml_document`, `pnpm_lock`, `starlark_loads`, taking no arguments,
//! and `yaml_document`, taking `strings` or `typed`) or a
//! query kind (`regex`, `raw`, taking the query text, and `ast`, taking a
//! grammar and a tree-sitter query). Adding one is a [`Kind`] implementation
//! and a line in [`Registry::builtin`]: the engine, the cache and the AXL
//! bindings need no change. The JSON, YAML and TOML query kinds plug in that
//! way; a kind the registry does not have is refused when an extension
//! declares it, with a message naming it.
//!
//! A kind's `version` is part of the extension API: it changes whenever what
//! the kind returns for some content changes, which also invalidates every
//! cached result of the old version. A result depends on the content alone,
//! unless the kind's [`Run::path_key`] names what of the file's path it also
//! depends on (`js_module` parses `.tsx` and `.ts` differently); that part
//! then joins the cache key, and so do the versions of the grammars a kind
//! parses with ([`Kind::key_extra`]). A kind may also depend on the run's
//! [`Context`] (`starlark_loads` parses with the run's formatting features),
//! and then the part it reads joins the key too ([`Kind::context_key`]).

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use crate::glob;
use crate::grammar::Source;
use crate::value::Value;

/// A compiled extraction, run on a file.
pub trait Run: Send + Sync {
    /// The result for the file `source`, or why there is none. Its trees
    /// come from `source.tree(grammar)`, shared with the file's other
    /// extractions; its path from `source.path()`, which a result may depend
    /// on only as [`Run::path_key`] says.
    fn run(&self, source: &Source) -> Result<Value, String>;

    /// What of a file's path the result depends on, if anything; it joins
    /// the cache key. `path` is relative to the file's package or to the
    /// repository root.
    fn path_key(&self, _path: &str) -> Option<String> {
        None
    }

    /// Whether a file that cannot be read because it is a directory, as a
    /// symbolic link the walk does not follow may be, has no result rather
    /// than the read error.
    fn skips_directories(&self) -> bool {
        false
    }
}

/// What a run tells the extractions it compiles: the `starlark-cst` features
/// of its formatting profile, which Starlark parsing follows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Context {
    pub starlark: starlark_cst::Features,
}

/// One kind of extraction.
pub trait Kind: Send + Sync {
    /// The name extensions use: `generate.extract.<id>`.
    fn id(&self) -> &'static str;
    /// The version of the result schema.
    fn version(&self) -> u32;
    /// How many arguments [`Kind::compile`] takes: none for most native
    /// extractors, the query (and, for tree-sitter, the grammar first) for a
    /// query kind.
    fn arity(&self) -> usize;
    /// `args` compiled, or why they are invalid.
    fn compile(&self, args: &[String]) -> Result<Arc<dyn Run>, String>;
    /// `args` compiled for a run with `ctx`; by default as [`Kind::compile`].
    fn compile_in(&self, args: &[String], _ctx: &Context) -> Result<Arc<dyn Run>, String> {
        self.compile(args)
    }
    /// What of `ctx` the result depends on, which joins the cache key; by
    /// default nothing.
    fn context_key(&self, _ctx: &Context) -> String {
        String::new()
    }
    /// What else the cache key of an extraction with `args` covers: the
    /// versions of the grammars it parses with.
    fn key_extra(&self, _args: &[String]) -> String {
        String::new()
    }
}

/// One extraction as an extension declares it: `generate.extract.*`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Spec {
    /// The kind's id.
    pub kind: String,
    /// The kind's arguments.
    pub args: Vec<String>,
    /// A glob the file's path relative to its package must match, so
    /// `*.proto` matches only the package's own files and `**/*.proto` those
    /// of its subdirectories too.
    pub filter: Option<String>,
    /// Text the content must contain for the extraction to run. A file
    /// without it gets no result; checked first because it is cheap.
    pub prefilter: Option<String>,
}

/// A [`Spec`] ready to run.
#[derive(Clone)]
pub struct Compiled {
    pub spec: Spec,
    run: Arc<dyn Run>,
    key: [u8; 32],
}

impl std::fmt::Debug for Compiled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Compiled")
            .field("spec", &self.spec)
            .finish()
    }
}

impl Compiled {
    /// Whether the extraction runs on a file at `path`, relative to its
    /// package.
    pub fn applies_to(&self, path: &str) -> bool {
        self.spec
            .filter
            .as_ref()
            .is_none_or(|filter| glob::matches(filter, path))
    }

    /// What identifies the extraction in the cache: the kind's id and
    /// version, its arguments, the versions of the grammars it parses with
    /// and its prefilter.
    pub fn key(&self) -> &[u8; 32] {
        &self.key
    }

    /// What identifies the extraction of the file at `path` in the cache:
    /// [`Compiled::key`], with the part of the path the kind depends on.
    pub fn key_at(&self, path: &str) -> [u8; 32] {
        match self.run.path_key(path) {
            None => self.key,
            Some(part) => {
                let mut h = blake3::Hasher::new();
                h.update(&self.key);
                h.update(part.as_bytes());
                *h.finalize().as_bytes()
            }
        }
    }

    /// Runs the extraction on the file `source`: `Ok(None)` when the
    /// prefilter leaves the file out.
    pub fn run(&self, source: &Source) -> Result<Option<Value>, String> {
        if let Some(p) = &self.spec.prefilter
            && !contains(source.content(), p.as_bytes())
        {
            return Ok(None);
        }
        self.run.run(source).map(Some)
    }

    /// Whether a file that is a directory has no result ([`Run::skips_directories`]).
    pub fn skips_directories(&self) -> bool {
        self.run.skips_directories()
    }

    /// Runs the extraction on `content`, the content of the file at `path`,
    /// over a [`Source`] of its own.
    pub fn run_at(&self, path: &str, content: &[u8]) -> Result<Option<Value>, String> {
        self.run(&Source::at(path, content))
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|w| w == needle)
}

/// The kinds of extraction a CLI can run.
pub struct Registry {
    kinds: BTreeMap<&'static str, Arc<dyn Kind>>,
}

impl Registry {
    /// The kinds this CLI ships: the `go_file`, `c_preprocess`,
    /// `proto_file`, `js_module`, `python_module`, `kotlin_file`, `jsonc`,
    /// `json_document`, `yaml_document`, `toml_document`, `pnpm_lock` and `starlark_loads`
    /// native extractors and
    /// the `regex`, `raw` and `ast` query kinds.
    pub fn builtin() -> &'static Registry {
        static REGISTRY: OnceLock<Registry> = OnceLock::new();
        REGISTRY.get_or_init(|| {
            let mut r = Registry {
                kinds: BTreeMap::new(),
            };
            r.register(Arc::new(crate::go::GoFile));
            r.register(Arc::new(crate::cc::CPreprocess));
            r.register(Arc::new(crate::proto::ProtoFile));
            r.register(Arc::new(crate::js::JsModule));
            r.register(Arc::new(crate::json::Jsonc));
            r.register(Arc::new(crate::json::JsonDocument));
            r.register(Arc::new(crate::pnpm::PnpmLock));
            r.register(Arc::new(crate::python::PythonModule));
            r.register(Arc::new(crate::kotlin::KotlinFile));
            r.register(Arc::new(crate::yaml::YamlDocument));
            r.register(Arc::new(crate::toml::TomlDocument));
            r.register(Arc::new(crate::starlark::StarlarkLoads::default()));
            r.register(Arc::new(crate::query::RegexKind));
            r.register(Arc::new(crate::query::RawKind));
            r.register(Arc::new(crate::ast::AstKind));
            r
        })
    }

    fn register(&mut self, kind: Arc<dyn Kind>) {
        self.kinds.insert(kind.id(), kind);
    }

    /// The ids of the registered kinds.
    pub fn ids(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.kinds.keys().copied()
    }

    /// `spec` compiled, or why it cannot run here: a kind this CLI does not
    /// have, the wrong number of arguments, an invalid query or filter. It
    /// compiles for the default [`Context`]; see [`Registry::compile_in`].
    pub fn compile(&self, spec: &Spec) -> Result<Compiled, String> {
        self.compile_in(spec, &Context::default())
    }

    /// [`Registry::compile`] for a run with `ctx`.
    pub fn compile_in(&self, spec: &Spec, ctx: &Context) -> Result<Compiled, String> {
        let kind = self.kinds.get(spec.kind.as_str()).ok_or_else(|| {
            format!(
                "generate.extract.{} is not available in this Aspect CLI (available: {})",
                spec.kind,
                self.ids().collect::<Vec<_>>().join(", ")
            )
        })?;
        if spec.args.len() != kind.arity() {
            return Err(format!(
                "generate.extract.{} takes {} arguments, got {}",
                spec.kind,
                kind.arity(),
                spec.args.len()
            ));
        }
        if let Some(f) = &spec.filter
            && glob::validate(f).is_err()
        {
            return Err(format!(
                "generate.extract.{}: filter {f:?} is not a valid glob",
                spec.kind
            ));
        }
        let run = kind
            .compile_in(&spec.args, ctx)
            .map_err(|e| format!("generate.extract.{}: {e}", spec.kind))?;
        let mut h = blake3::Hasher::new();
        let mut field = |b: &[u8]| {
            h.update(&(b.len() as u64).to_le_bytes());
            h.update(b);
        };
        field(b"orion-extract");
        field(kind.id().as_bytes());
        field(&kind.version().to_le_bytes());
        for a in &spec.args {
            field(a.as_bytes());
        }
        field(kind.key_extra(&spec.args).as_bytes());
        let context = kind.context_key(ctx);
        if !context.is_empty() {
            field(b"context");
            field(context.as_bytes());
        }
        match &spec.prefilter {
            Some(p) => {
                field(b"prefilter");
                field(p.as_bytes());
            }
            None => field(b"no-prefilter"),
        }
        Ok(Compiled {
            spec: spec.clone(),
            run,
            key: *h.finalize().as_bytes(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(kind: &str, args: &[&str]) -> Spec {
        Spec {
            kind: kind.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            filter: None,
            prefilter: None,
        }
    }

    #[test]
    fn unknown_kinds_and_bad_arguments_are_refused() {
        let r = Registry::builtin();
        let err = r.compile(&spec("json", &[".a"])).unwrap_err();
        assert!(
            err.contains("generate.extract.json is not available"),
            "{err}"
        );
        assert!(
            err.contains(
                "ast, c_preprocess, go_file, js_module, json_document, jsonc, kotlin_file, pnpm_lock, proto_file, python_module, raw, regex, starlark_loads, toml_document, yaml_document"
            ),
            "{err}"
        );
        assert!(r.compile(&spec("proto_file", &["x"])).is_err());
        assert!(r.compile(&spec("regex", &["("])).is_err());
        let mut bad_filter = spec("raw", &[]);
        bad_filter.filter = Some("[".into());
        assert!(r.compile(&bad_filter).is_err());
    }

    #[test]
    fn keys_follow_arguments_and_prefilter_but_not_filter() {
        let r = Registry::builtin();
        let a = r.compile(&spec("regex", &["a"])).unwrap();
        let b = r.compile(&spec("regex", &["b"])).unwrap();
        assert_ne!(a.key(), b.key());
        let mut filtered = spec("regex", &["a"]);
        filtered.filter = Some("*.x".into());
        assert_eq!(r.compile(&filtered).unwrap().key(), a.key());
        let mut pre = spec("regex", &["a"]);
        pre.prefilter = Some("a".into());
        assert_ne!(r.compile(&pre).unwrap().key(), a.key());
    }

    #[test]
    fn filters_match_package_paths() {
        let r = Registry::builtin();
        let mut s = spec("raw", &[]);
        s.filter = Some("*.proto".into());
        let c = r.compile(&s).unwrap();
        assert!(c.applies_to("a.proto"));
        assert!(!c.applies_to("sub/a.proto"));
        assert!(!c.applies_to("a.go"));
        s.filter = Some("**/*.proto".into());
        let c = r.compile(&s).unwrap();
        assert!(c.applies_to("a.proto"));
        assert!(c.applies_to("sub/deep/a.proto"));
        s.filter = Some("sub/*.proto".into());
        let c = r.compile(&s).unwrap();
        assert!(c.applies_to("sub/a.proto"));
        assert!(!c.applies_to("a.proto"));
    }

    #[test]
    fn prefilters_skip_files_without_the_text() {
        let mut s = spec("raw", &[]);
        s.prefilter = Some("needle".into());
        let c = Registry::builtin().compile(&s).unwrap();
        assert_eq!(c.run(&Source::new(b"hay")).unwrap(), None);
        assert_eq!(
            c.run(&Source::new(b"a needle")).unwrap(),
            Some(Value::String("a needle".into()))
        );
    }
}
