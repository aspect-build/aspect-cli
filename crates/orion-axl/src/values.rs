//! The plain-data values of the `generate` namespace: rule kinds, directive
//! schemas, source matchers, extraction specs, and the import, symbol and
//! index records callbacks build and return.
//!
//! Each type is both the Starlark value an extension holds and the Rust value
//! the core reads, so a [`crate::LanguageSpec`] copies them out of the frozen
//! module without conversion. None of them holds a Starlark value, so all are
//! simple values: shared between threads once frozen, and free to allocate on
//! any heap.

use std::cell::RefCell;
use std::sync::Arc;

use allocative::Allocative;
use derive_more::Display;
use starlark::starlark_simple_value;
use starlark::values::structs::AllocStruct;
use starlark::values::{
    Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Value, ValueLike, starlark_value,
};

use crate::host::LackingAttr;

/// A language's name as an [`ImportSpec`] or [`Symbol`] holds it: shared, as
/// a run holds one for every import its rules provide.
pub type LangName = Arc<str>;

/// `name` as a [`LangName`]: the one this thread made last for the name,
/// while it is among the last 16 distinct names the thread made.
pub fn lang_name(name: &str) -> LangName {
    thread_local! {
        static NAMES: RefCell<Vec<LangName>> = const { RefCell::new(Vec::new()) };
    }
    NAMES.with_borrow_mut(|names| {
        if let Some(n) = names.iter().find(|n| ***n == *name) {
            return n.clone();
        }
        let n = LangName::from(name);
        if names.len() == 16 {
            names.remove(0);
        }
        names.push(n.clone());
        n
    })
}

/// How Gazelle-style merging treats one generated rule kind: `generate.kind(...)`.
#[derive(Debug, Clone, PartialEq, Eq, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.Kind({name:?})")]
pub struct KindSpec {
    /// The rule's kind, such as `go_library`.
    pub name: String,
    /// The `.bzl` label the kind is loaded from, or `None` for a native rule.
    pub loaded_from: Option<String>,
    /// The repository name `loaded_from`'s module is loaded under when
    /// `MODULE.bazel` gives it no apparent name, such as its WORKSPACE name.
    pub workspace_repo: Option<String>,
    /// Whether any existing rule of this kind matches, whatever its name.
    pub match_any: bool,
    /// Attributes whose equal values make an existing rule match.
    pub match_attrs: Vec<String>,
    /// Attributes that keep a rule from being deleted as empty; `None` when
    /// the kind declares none, so its rules are never deleted as empty.
    pub non_empty: Option<Vec<String>>,
    /// Attributes merged before resolution.
    pub mergeable: Vec<String>,
    /// Attributes set by resolution and merged after it.
    pub resolve: Vec<String>,
    /// Attributes whose values are substituted wholesale.
    pub substitute: Vec<String>,
    /// How a resolved value with a `select()` merges into an existing one.
    pub select_merge: SelectMerge,
    /// Whether a `map_kind` key may qualify the kind, `<kind>:<qualifier>`,
    /// to rename the rules the language emits with that `map_kind_key`.
    pub qualified_map_kind: bool,
}

impl KindSpec {
    /// This declaration of the kind combined with `other`, a later
    /// language's declaration of it, for a run whose languages declare one
    /// kind more than once: how every rule of the kind merges. Each
    /// attribute list is the union of both, in order of first appearance;
    /// `non_empty` left out declares no list, so it takes the other's;
    /// `match_any` and `qualified_map_kind` hold when either declares them.
    /// `loaded_from` and `workspace_repo` are `other`'s, or this one's when
    /// `other` leaves them out: each language loads the kind as it declares
    /// it, and the last declaration gives the load of a rule no language
    /// generated. Two different `select_merge` values, which no single kind
    /// can honour, are an error naming them.
    pub fn combine(&self, other: &KindSpec) -> Result<KindSpec, String> {
        fn union(a: &[String], b: &[String]) -> Vec<String> {
            let mut out = a.to_vec();
            out.extend(b.iter().filter(|x| !a.contains(x)).cloned());
            out
        }
        if self.select_merge != other.select_merge {
            return Err(format!(
                "select_merge \"{}\" and \"{}\"",
                self.select_merge, other.select_merge
            ));
        }
        Ok(KindSpec {
            name: self.name.clone(),
            loaded_from: other
                .loaded_from
                .clone()
                .or_else(|| self.loaded_from.clone()),
            workspace_repo: other
                .workspace_repo
                .clone()
                .or_else(|| self.workspace_repo.clone()),
            match_any: self.match_any || other.match_any,
            match_attrs: union(&self.match_attrs, &other.match_attrs),
            non_empty: match (&self.non_empty, &other.non_empty) {
                (Some(a), Some(b)) => Some(union(a, b)),
                (a, b) => a.clone().or_else(|| b.clone()),
            },
            mergeable: union(&self.mergeable, &other.mergeable),
            resolve: union(&self.resolve, &other.resolve),
            substitute: union(&self.substitute, &other.substitute),
            select_merge: self.select_merge,
            qualified_map_kind: self.qualified_map_kind || other.qualified_map_kind,
        })
    }
}

/// How the resolved value of a kind's resolve attribute merges into the
/// existing rule's: `generate.kind(select_merge = ...)`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Display, Allocative)]
pub enum SelectMerge {
    /// Gazelle's platform strings: a list plus selects keyed by OS, by
    /// architecture and by OS and architecture, each merged with its
    /// counterpart; a key of no known platform cannot merge.
    #[default]
    #[display("platforms")]
    Platforms,
    /// gazelle_cc's: a list plus one select with keys of any kind, each
    /// merged with its counterpart; an existing value of another shape stays
    /// as it is.
    #[display("any")]
    Any,
}

impl SelectMerge {
    /// The setting `generate.kind` names `name`.
    pub fn parse(name: &str) -> Option<SelectMerge> {
        match name {
            "platforms" => Some(SelectMerge::Platforms),
            "any" => Some(SelectMerge::Any),
            _ => None,
        }
    }
}

starlark_simple_value!(KindSpec);

#[starlark_value(type = "generate.Kind")]
impl<'v> StarlarkValue<'v> for KindSpec {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "name" => Some(heap.alloc(self.name.as_str())),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        vec!["name".to_owned()]
    }
}

/// The schema of one directive a language reads: `generate.directive.*`.
#[derive(Debug, Clone, PartialEq, Eq, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("{ty}")]
pub struct DirectiveSpec {
    pub ty: DirectiveType,
    /// Whether a reference generator defines the directive, so it is read
    /// under the compatibility prefix `# gazelle:` as well as `# aspect:`.
    /// An Orion-only directive is read under `# aspect:` alone.
    pub gazelle_prefix: bool,
}

/// What values a directive takes.
#[derive(Debug, Clone, PartialEq, Eq, Display, Allocative)]
pub enum DirectiveType {
    /// One value, the rest of the directive line.
    #[display("generate.directive.string()")]
    String { default: Option<String> },
    /// Whitespace-separated values: exactly `args` of them when set, any
    /// number otherwise. A `repeated` directive accumulates across lines;
    /// otherwise the last line wins.
    #[display("generate.directive.list()")]
    List { args: Option<u32>, repeated: bool },
    /// One value per line, each line's whole value: a directory's own lines
    /// replace the list it inherits, `default` where no directory above
    /// sets one.
    #[display("generate.directive.lines()")]
    Lines { default: Vec<String> },
    /// One of a fixed set of values.
    #[display("generate.directive.enum()")]
    Enum {
        values: Vec<String>,
        default: Option<String>,
    },
    /// A boolean: Go's `strconv.ParseBool` spellings, any other value an
    /// error, or, with `true_values`, true for exactly those values and
    /// false for any other.
    #[display("generate.directive.bool()")]
    Bool {
        default: bool,
        true_values: Option<Vec<String>>,
    },
    /// A base-10 integer that fits in 64 bits, with an optional sign.
    #[display("generate.directive.int()")]
    Int { default: Option<i64> },
}

starlark_simple_value!(DirectiveSpec);

#[starlark_value(type = "generate.Directive")]
impl<'v> StarlarkValue<'v> for DirectiveSpec {}

/// Which files in a directory belong to a source group: `generate.match.*`.
#[derive(Debug, Clone, PartialEq, Eq, Display, ProvidesStaticType, NoSerialize, Allocative)]
pub enum SourceMatcher {
    /// Files whose name ends with one of these extensions, each with its dot.
    #[display("generate.match.extensions(...)")]
    Extensions(Vec<String>),
    /// Files with exactly one of these base names.
    #[display("generate.match.files(...)")]
    Files(Vec<String>),
    /// Files whose path relative to the directory matches one of `patterns`
    /// and none of `exclude`.
    #[display("generate.match.globs(...)")]
    Globs {
        patterns: Vec<String>,
        exclude: Vec<String>,
    },
    /// Files whose path relative to the directory is exactly one of these.
    #[display("generate.match.paths(...)")]
    Paths(Vec<String>),
    /// Files any of these matchers claims: a list of matchers as a group.
    #[display("[...]")]
    Any(Vec<SourceMatcher>),
}

impl SourceMatcher {
    /// Whether the matcher claims the file at `path`, relative to its
    /// directory.
    pub fn matches(&self, path: &str) -> bool {
        let base = || path.rsplit('/').next().unwrap_or(path);
        match self {
            SourceMatcher::Extensions(exts) => exts.iter().any(|e| base().ends_with(e.as_str())),
            SourceMatcher::Files(names) => names.iter().any(|n| n == base()),
            SourceMatcher::Globs { patterns, exclude } => {
                orion_extract::glob::matches_any(patterns, path)
                    && !orion_extract::glob::matches_any(exclude, path)
            }
            SourceMatcher::Paths(paths) => paths.iter().any(|p| p == path),
            SourceMatcher::Any(matchers) => matchers.iter().any(|m| m.matches(path)),
        }
    }
}

starlark_simple_value!(SourceMatcher);

#[starlark_value(type = "generate.Matcher")]
impl<'v> StarlarkValue<'v> for SourceMatcher {}

/// One extraction a language asks for: `generate.extract.*`, validated against
/// the extraction registry when it is built. The core compiles and runs it.
#[derive(Debug, Clone, PartialEq, Eq, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.extract.{}()", spec.kind)]
pub struct ExtractSpec {
    #[allocative(skip)]
    pub spec: orion_extract::Spec,
}

starlark_simple_value!(ExtractSpec);

#[starlark_value(type = "generate.Extract")]
impl<'v> StarlarkValue<'v> for ExtractSpec {}

/// An import of `imp` in language `lang`, as an index key: `generate.ImportSpec`.
#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Display,
    ProvidesStaticType,
    NoSerialize,
    Allocative,
)]
#[display("generate.ImportSpec({lang:?}, {imp:?})")]
pub struct ImportSpec {
    pub lang: LangName,
    pub imp: String,
}

starlark_simple_value!(ImportSpec);

#[starlark_value(type = "generate.ImportSpec")]
impl<'v> StarlarkValue<'v> for ImportSpec {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "lang" => Some(heap.alloc(&*self.lang)),
            "imp" => Some(heap.alloc(self.imp.as_str())),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        vec!["lang".to_owned(), "imp".to_owned()]
    }

    fn equals(&self, other: Value<'v>) -> starlark::Result<bool> {
        Ok(other.downcast_ref::<Self>() == Some(self))
    }
}

/// A placeholder in an attribute value that resolution replaces with labels:
/// `generate.Import(...)`.
#[derive(Debug, Clone, PartialEq, Eq, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.Import({lang:?}, {imp:?})")]
pub struct Import {
    pub lang: String,
    pub imp: String,
    /// Leave the import out, rather than report it, when nothing provides it.
    pub optional: bool,
    /// Accept several providers instead of reporting ambiguity.
    pub multiple: bool,
    /// Resolve against the directory's ancestors too.
    pub ancestor: bool,
    /// The source file the import was found in, for messages.
    pub src: Option<String>,
}

starlark_simple_value!(Import);

#[starlark_value(type = "generate.Import")]
impl<'v> StarlarkValue<'v> for Import {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "lang" => Some(heap.alloc(self.lang.as_str())),
            "imp" => Some(heap.alloc(self.imp.as_str())),
            "optional" => Some(Value::new_bool(self.optional)),
            "multiple" => Some(Value::new_bool(self.multiple)),
            "ancestor" => Some(Value::new_bool(self.ancestor)),
            "src" => Some(match &self.src {
                Some(src) => heap.alloc(src.as_str()),
                None => Value::new_none(),
            }),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        ["lang", "imp", "optional", "multiple", "ancestor", "src"]
            .map(str::to_owned)
            .to_vec()
    }

    fn equals(&self, other: Value<'v>) -> starlark::Result<bool> {
        Ok(other.downcast_ref::<Self>() == Some(self))
    }
}

/// Something a generated rule provides to the index: `generate.Symbol(lang,
/// imp, file = None)`. With `file`, the rule provides `imp` only while it
/// holds that file after the merge (see `orion_core::provides`).
#[derive(
    Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, ProvidesStaticType, NoSerialize, Allocative,
)]
pub struct Symbol {
    pub lang: LangName,
    pub imp: String,
    /// The package-relative path of the file `imp` names the rule by.
    pub file: Option<String>,
}

impl std::fmt::Display for Symbol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "generate.Symbol({:?}, {:?}", self.lang, self.imp)?;
        if let Some(file) = &self.file {
            write!(f, ", file = {file:?}")?;
        }
        write!(f, ")")
    }
}

starlark_simple_value!(Symbol);

#[starlark_value(type = "generate.Symbol")]
impl<'v> StarlarkValue<'v> for Symbol {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "lang" => Some(heap.alloc(&*self.lang)),
            "imp" => Some(heap.alloc(self.imp.as_str())),
            "file" => Some(match &self.file {
                Some(file) => heap.alloc(file.as_str()),
                None => Value::new_none(),
            }),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        vec!["lang".to_owned(), "imp".to_owned(), "file".to_owned()]
    }

    fn equals(&self, other: Value<'v>) -> starlark::Result<bool> {
        Ok(other.downcast_ref::<Self>() == Some(self))
    }
}

/// What an `imports` callback reports for an existing rule: `generate.Indexed`.
#[derive(Debug, Clone, PartialEq, Eq, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.Indexed(...)")]
pub struct Indexed {
    pub imports: Vec<ImportSpec>,
    /// Labels of the rules this one embeds.
    pub embeds: Vec<String>,
    /// Whether other rules may depend on this one through its imports.
    pub importable: bool,
}

starlark_simple_value!(Indexed);

#[starlark_value(type = "generate.Indexed")]
impl<'v> StarlarkValue<'v> for Indexed {}

/// One provider of an import: what a `find` callback reports,
/// `generate.FindResult(label, embeds)`, and what `ctx.find` and
/// `ctx.find_lacking` return.
#[derive(Debug, Clone, PartialEq, Eq, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.FindResult({label:?})")]
pub struct FindResult {
    pub label: String,
    pub embeds: Vec<String>,
    /// Whether the provider is the rule being resolved, or embeds it. Set by
    /// `ctx.find` and `ctx.find_lacking`; False in what a `find` callback
    /// builds.
    pub self_import: bool,
    /// The file the rule lacks, relative to its package, and the attributes
    /// of the generated rule that list it, each with why the merge left its
    /// value as it is and the value: set by `ctx.find_lacking`, None and
    /// empty otherwise.
    pub lacks: Option<String>,
    pub lacks_in: Vec<LackingAttr>,
}

starlark_simple_value!(FindResult);

#[starlark_value(type = "generate.FindResult")]
impl<'v> StarlarkValue<'v> for FindResult {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "label" => Some(heap.alloc(self.label.as_str())),
            "embeds" => {
                Some(heap.alloc(self.embeds.iter().map(String::as_str).collect::<Vec<_>>()))
            }
            "self_import" => Some(Value::new_bool(self.self_import)),
            "lacks" => Some(match &self.lacks {
                Some(f) => heap.alloc(f.as_str()),
                None => Value::new_none(),
            }),
            "lacks_in" => Some(
                heap.alloc(
                    self.lacks_in
                        .iter()
                        .map(|a| {
                            heap.alloc(AllocStruct([
                                ("attr", heap.alloc(a.attr.as_str())),
                                (
                                    "kept_by",
                                    a.kept_by
                                        .map_or(Value::new_none(), |k| heap.alloc(k.name())),
                                ),
                                ("value", heap.alloc(a.value.clone())),
                            ]))
                        })
                        .collect::<Vec<_>>(),
                ),
            ),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        vec![
            "label".to_owned(),
            "embeds".to_owned(),
            "self_import".to_owned(),
            "lacks".to_owned(),
            "lacks_in".to_owned(),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thread_shares_its_recent_language_names() {
        let go = lang_name("go");
        assert!(Arc::ptr_eq(&go, &lang_name("go")));
        assert_eq!(&*lang_name("js"), "js");
        for i in 0..16 {
            lang_name(&i.to_string());
        }
        let again = lang_name("go");
        assert!(!Arc::ptr_eq(&go, &again), "16 other names since");
        assert_eq!(go, again);
    }
}
