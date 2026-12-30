//! What a callback may ask the core while it runs: the questions whose
//! answers depend on the whole run rather than on the callback's own input.
//!
//! The core implements [`Host`] for each call and passes it in the request
//! as a [`HostRef`]. Each ctx method forwards to it:
//!
//! | ctx method | callbacks | answer |
//! | --- | --- | --- |
//! | `ctx.apparent_name(module)` | all | the apparent name `MODULE.bazel` gives a module, or `""` |
//! | `ctx.match(kind, name, attrs)` | `generate_rules` | the rule of `ctx.build_file` a generated rule would merge into |
//! | `ctx.override(lang, imp)` | `imports`, `resolve`, `find` | the label a `resolve` or `resolve_regexp` directive gives an import |
//! | `ctx.find(lang, imp, provider = None, multiple = True, unresolved = "ignore")` | `resolve`, `find` | the indexed rules of every language but another `gazelle_resolution` one, or of `provider`, that provide an import, deferred providers resolved |
//! | `ctx.find_lacking(lang, imp, provider = None)` | `resolve`, `find` | the generated rules of the languages `ctx.find` reads, or of `provider`, declared to provide an import through a file they lack once merged |
//! | `ctx.is_self(label)` | `imports`, `resolve`, `find` | whether a label names the rule being indexed or resolved |
//! | `ctx.map_kind(kind)` | `generate_rules` | the kind a `map_kind` directive in effect maps a kind to, or None |
//! | `ctx.alias_kind(kind)` | `generate_rules` | the kind an `alias_kind` directive in effect declares a kind a wrapper of |
//! | `ctx.dir(rel, ignore_errors = False)` | `generate_rules`, a rule's callbacks | the files the walk lists in another directory, and the name of the BUILD file it found there |
//! | `ctx.glob(include, exclude = [])` | `generate_rules`, a rule's callbacks | the files Bazel's `glob()` expands to in the directory's package |
//! | `ctx.relative(label)` | `imports`, `resolve`, `find` | a label as written in the rule's package |
//! | `ctx.extract(key, path)` | all | the result of the language's extraction `key` on a repository file |
//! | `ctx.has_file(path)` | all | whether the walk found a regular file |
//! | `ctx.list_dir(rel)` | `configure`, `generate_rules` | a directory's files and subdirectories, or None |
//! | `ctx.read_build_file(path)` | `configure`, `generate_rules` | a BUILD file, parsed, or None |
//!
//! The last two read the file system as it is, relative to the repository
//! root, without the walk's exclusions, unlike `ctx.dir`: they serve
//! references that read it that way, such as Gazelle's Go language listing
//! the files `//go:embed` patterns may match (an excluded directory's files
//! included) and detecting the naming convention from the BUILD files below
//! the root. `ctx.glob` reads it as Bazel does
//! ([`orion_extract::bazel_glob`]): what a hand-written rule's `glob()`
//! holds, whatever the walk leaves out.
//!
//! `ctx.finders` calls other languages' `find` callbacks itself (see
//! [`crate::hooks`]) and asks the host only `is_self` of what they return.
//!
//! A method a host does not answer fails the callback with a message naming
//! the callbacks that may call it.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use allocative::Allocative;
use orion_extract::bazel_glob::Glob;

use crate::generate::{AttrValue, Files};
use crate::ownership::KeptBy;
use crate::report::CodedFailure;
use crate::view::{BuildFileView, ExprValue};

/// A rule the index found for an import: `generate.FindResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The rule's label, absolute.
    pub label: String,
    /// The labels of the rules it embeds, absolute.
    pub embeds: Vec<String>,
    /// Whether the rule is the one being resolved, or embeds it.
    pub self_import: bool,
    /// For a lookup of the rules lacking an import, the file the rule lacks,
    /// relative to its package; None otherwise.
    pub lacks: Option<String>,
    /// For a lookup of the rules lacking an import, the attributes of the
    /// generated rule that list the file.
    pub lacks_in: Vec<LackingAttr>,
}

/// An attribute of a generated rule that lists a file the rule, as merged,
/// lacks: an entry of `generate.FindResult.lacks_in`.
#[derive(Debug, Clone, PartialEq, Eq, Allocative)]
pub struct LackingAttr {
    /// The attribute's name.
    pub attr: String,
    /// Why the merge left the value as it is, as the ownership query says
    /// ([`crate::ownership::State::kept_by`]); `None` when the kind does not
    /// merge the attribute.
    #[allocative(skip)]
    pub kept_by: Option<KeptBy>,
    /// The value as merged.
    pub value: ExprValue,
}

/// Hashes the attribute and why it is kept; equal entries have equal ones.
impl Hash for LackingAttr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (&self.attr, self.kept_by).hash(state);
    }
}

/// An index lookup of `ctx.find` by language `from_lang`: the providers of
/// import `imp` of import language `lang` that language `provider` indexed,
/// or when None, those of every language but another language that resolves
/// as a Gazelle language (`gazelle_resolution`), for an import of several
/// rules (`multiple`) or of one; or, with `lacking`, as `ctx.find_lacking`
/// asks, the generated rules of those languages declared to provide the
/// import through a file they lack, each with what it lacks, for which
/// `multiple` does not matter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FindQuery<'a> {
    pub lang: &'a str,
    pub imp: &'a str,
    pub provider: Option<&'a str>,
    pub from_lang: &'a str,
    pub multiple: bool,
    pub lacking: bool,
}

impl FindQuery<'_> {
    /// The error of a host with no index, naming the ctx method asked.
    pub fn unavailable(&self) -> String {
        let method = if self.lacking { "find_lacking" } else { "find" };
        format!("ctx.{method} is available only in resolve")
    }
}

/// What the index answers a [`FindQuery`]: the rules found, each deferred
/// provider replaced by what it resolves to, and a message for each
/// deferred provider's import that nothing provides.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FindAnswer {
    pub found: Vec<Found>,
    pub unresolved: Vec<String>,
}

/// The core's answers to a callback; see the module docs. Every method has a
/// default that refuses, so a host answers only what its callback may ask.
pub trait Host: Send + Sync {
    fn apparent_name(&self, _module: &str) -> String {
        String::new()
    }

    /// The index in the directory's BUILD file rules of the rule a generated
    /// rule of `kind` named `name` with `attrs` would merge into, or `None`
    /// when it would merge into none or the match is ambiguous.
    fn match_rule(
        &self,
        _kind: &str,
        _name: &str,
        _attrs: &[(String, AttrValue)],
    ) -> Result<Option<usize>, String> {
        Err("ctx.match is available only in generate_rules".to_owned())
    }

    /// The label a `resolve` or `resolve_regexp` directive in effect gives
    /// import `imp` of language `lang` from a rule of language `from_lang`.
    fn override_label(
        &self,
        _lang: &str,
        _imp: &str,
        _from_lang: &str,
    ) -> Result<Option<String>, String> {
        Err("ctx.override is available only in imports and resolve".to_owned())
    }

    /// The index's answer to `query`; an error fails the callback with its
    /// failure codes, as an import cycle through deferred providers
    /// ([`crate::report::IMPORT_CYCLE`]) or a deferred provider's ambiguous
    /// import ([`crate::report::AMBIGUOUS_IMPORT`]) does.
    fn find(&self, query: &FindQuery<'_>) -> Result<FindAnswer, CodedFailure> {
        Err(query.unavailable().into())
    }

    /// The kind a `map_kind` directive in effect maps `kind` to, or `None`
    /// when none maps it.
    fn map_kind(&self, _kind: &str) -> Result<Option<String>, String> {
        Err("ctx.map_kind is available only in generate_rules".to_owned())
    }

    /// The kind an `alias_kind` directive in effect declares `kind` a
    /// wrapper of, or `None`.
    fn alias_kind(&self, _kind: &str) -> Result<Option<String>, String> {
        Err("ctx.alias_kind is available only in generate_rules".to_owned())
    }

    /// The files the walk lists in directory `rel`, relative to the
    /// repository root, or `None` when it leaves the directory out or the
    /// directory does not exist, and, unless `ignore_errors`, when listing
    /// it or a directory above it hit an error.
    fn dir(&self, _rel: &str, _ignore_errors: bool) -> Result<Option<Files>, String> {
        Err("ctx.dir is available only in generate_rules and the callbacks of a rule".to_owned())
    }

    /// The files, by path from the calling callback's package, that the
    /// `glob()` `g` in the package's BUILD file expands to, sorted, as
    /// Bazel expands it ([`orion_extract::bazel_glob::Tree::expand`]).
    fn glob(&self, _g: &Glob) -> Result<Vec<String>, String> {
        Err("ctx.glob is available only in generate_rules and the callbacks of a rule".to_owned())
    }

    fn relative(&self, _label: &str) -> Result<String, String> {
        Err("ctx.relative is available only in imports and resolve".to_owned())
    }

    /// Whether `label` names the rule being indexed or resolved, however
    /// briefly it is written.
    fn is_self(&self, _label: &str) -> Result<bool, String> {
        Err("ctx.is_self is available only in imports and resolve".to_owned())
    }

    /// The result of the calling language's extraction `key` on the file
    /// `path`, relative to the repository root, through the extraction
    /// cache, whatever its filter: `None` when the file does not exist or
    /// the prefilter leaves it out.
    fn extract(
        &self,
        _key: &str,
        _path: &str,
    ) -> Result<Option<Arc<orion_extract::Value>>, String> {
        Err("ctx.extract is not available in this run".to_owned())
    }

    /// The results of the calling language's extractions on its source
    /// `path`, relative to the directory being generated, through the
    /// extraction cache: by key, None where the extraction's filter or
    /// prefilter leaves the file out or the extraction fails, the host
    /// reporting the failure. Asked when a callback first reads a source's
    /// `.extracted`, so a source nobody reads is never read or parsed. A
    /// host that does not extract answers every result None.
    fn extract_source(&self, _path: &str) -> crate::generate::Extracted {
        Vec::new()
    }

    /// Whether the walk found the regular file `path`, relative to the
    /// repository root: a file the walk lists, not one it leaves out.
    fn has_file(&self, _path: &str) -> Result<bool, String> {
        Err("ctx.has_file is not available in this run".to_owned())
    }

    /// The directory at `rel`, relative to the repository root: the names of
    /// its entries that are not directories and of those that are, each
    /// sorted, a symbolic link counting as a file; None when there is no such
    /// directory.
    fn list_dir(&self, _rel: &str) -> Result<Option<DirListing>, String> {
        Err("ctx.list_dir is available only in configure and generate_rules".to_owned())
    }

    /// The BUILD file at `path`, relative to the repository root, parsed, or
    /// None when there is no such file or it does not parse.
    fn read_build_file(&self, _path: &str) -> Result<Option<Arc<BuildFileView>>, String> {
        Err("ctx.read_build_file is available only in configure and generate_rules".to_owned())
    }
}

/// `ctx.extract(key, path)` on any ctx: the result as a Starlark value, or
/// None.
pub(crate) fn ctx_extract<'v>(
    host: &HostRef,
    key: &str,
    path: &str,
    heap: starlark::values::Heap<'v>,
) -> anyhow::Result<starlark::values::Value<'v>> {
    let found = host.0.extract(key, path).map_err(anyhow::Error::msg)?;
    Ok(match found {
        Some(v) => crate::view::alloc_extracted(heap, &v),
        None => starlark::values::Value::new_none(),
    })
}

/// What [`Host::list_dir`] returns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DirListing {
    pub files: Vec<String>,
    pub dirs: Vec<String>,
}

/// A host that answers nothing but `apparent_name`, with `""`.
pub struct NoHost;

impl Host for NoHost {}

/// The host of a request. Requests compare equal whatever their hosts.
#[derive(Clone)]
pub struct HostRef(pub Arc<dyn Host>);

impl HostRef {
    pub fn new(host: impl Host + 'static) -> HostRef {
        HostRef(Arc::new(host))
    }
}

impl Default for HostRef {
    fn default() -> Self {
        HostRef(Arc::new(NoHost))
    }
}

impl std::fmt::Debug for HostRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HostRef")
    }
}

impl PartialEq for HostRef {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for HostRef {}
