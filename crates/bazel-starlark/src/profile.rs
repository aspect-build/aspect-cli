//! Formatting profiles: the policy half of `build.Format`.
//!
//! The mechanism (lexer, parser, comment attachment, printer layout and each
//! rewrite as a tree algorithm) is code in this crate and `starlark-cst`. The
//! policy is a [`Profile`]: which mechanism features are on, how file names map
//! to file types and file types to layouts, which rewrites run in which order on
//! which file types, which statements a file type keeps together, which calls it
//! prints compactly as written, and the rule tables (`tables` in buildtools).
//!
//! Profiles are written in AXL (the builtin ones live in the CLI's
//! `@aspect//starlark_format/` module) and reach Rust as a [`ProfileSpec`], plain
//! names and strings, which [`Profile::from_spec`] checks and resolves once. The
//! builtin profiles are also compiled in as [`crate::profiles`], generated from
//! the same AXL files, so that code without an AXL evaluator (and the
//! [`Buildtools`] shorthands) can use them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use starlark_cst::{Buildtools, CallExpr, Expr, PrintRules, Style};

use crate::FileType;
use crate::rewrite::Rewrite;

/// A rewrite-pass behaviour some buildtools commits have and others lack, like
/// [`starlark_cst::Feature`] for the Bazel dialect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Feature {
    /// `listsort` also sorts the string lists passed to `visibility()` in `.bzl`
    /// files.
    BzlVisibilitySort,
}

impl Feature {
    pub const ALL: [Feature; 1] = [Feature::BzlVisibilitySort];

    pub fn name(self) -> &'static str {
        match self {
            Feature::BzlVisibilitySort => "bzl_visibility_sort",
        }
    }

    pub fn from_name(name: &str) -> Option<Feature> {
        Feature::ALL.into_iter().find(|f| f.name() == name)
    }
}

/// How a [`FileTypeRule`] matches a file name. Every kind looks at the base name,
/// lowercased, without a trailing `.oss`; its extension is the part from its last
/// `.` on (empty without one), and its stem the part before the extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NameMatch {
    /// The base name equals the value.
    Name,
    /// The base name ends with the value.
    Suffix,
    /// The extension equals the value.
    Ext,
    /// The stem equals the value.
    Stem,
    /// The stem starts with the value.
    StemPrefix,
}

impl NameMatch {
    pub const ALL: [NameMatch; 5] = [
        NameMatch::Name,
        NameMatch::Suffix,
        NameMatch::Ext,
        NameMatch::Stem,
        NameMatch::StemPrefix,
    ];

    pub fn name(self) -> &'static str {
        match self {
            NameMatch::Name => "name",
            NameMatch::Suffix => "suffix",
            NameMatch::Ext => "ext",
            NameMatch::Stem => "stem",
            NameMatch::StemPrefix => "stem_prefix",
        }
    }

    pub fn from_name(name: &str) -> Option<NameMatch> {
        NameMatch::ALL.into_iter().find(|m| m.name() == name)
    }
}

/// One rule of the file-name to file-type mapping: the first rule that matches
/// a file name gives its type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileTypeRule {
    pub kind: NameMatch,
    pub value: String,
    pub ty: FileType,
}

/// A rule that keeps two adjacent statements together, printing them without a
/// blank line between.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Grouping {
    /// Two `bazel_dep`s that are both dev dependencies or both not.
    BazelDepsOfSameType,
    /// A `bazel_dep` and an override (a call in [`Tables::module_overrides`]) of
    /// the same module.
    BazelDepWithOverride,
    /// Statements of one module extension: its `use_extension`, its tags and its
    /// `use_repo`s, where a `use_repo` ends the group.
    SameExtensionProxy,
    /// Consecutive `include`s.
    ConsecutiveIncludes,
}

impl Grouping {
    pub const ALL: [Grouping; 4] = [
        Grouping::BazelDepsOfSameType,
        Grouping::BazelDepWithOverride,
        Grouping::SameExtensionProxy,
        Grouping::ConsecutiveIncludes,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Grouping::BazelDepsOfSameType => "bazel_deps_of_same_type",
            Grouping::BazelDepWithOverride => "bazel_dep_with_override",
            Grouping::SameExtensionProxy => "same_extension_proxy",
            Grouping::ConsecutiveIncludes => "consecutive_includes",
        }
    }

    pub fn from_name(name: &str) -> Option<Grouping> {
        Grouping::ALL.into_iter().find(|g| g.name() == name)
    }
}

/// The rule tables `build.Format` reads (buildtools' `tables` package).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tables {
    /// Keyword arguments whose value is a label or a list of labels.
    pub label_args: HashSet<String>,
    /// `rule.argument` pairs whose labels are left alone.
    pub label_denylist: HashSet<String>,
    /// Keyword arguments whose list of strings is sorted.
    pub sortable_list_args: HashSet<String>,
    /// `rule.argument` pairs whose list is not sorted.
    pub sortable_denylist: HashSet<String>,
    /// `rule.argument` pairs whose list is sorted although the argument is not
    /// in `sortable_list_args`.
    pub sortable_allowlist: HashSet<String>,
    /// The sort priority of keyword arguments, by `rule.argument` or by argument
    /// name; unlisted arguments have priority 0.
    pub name_priority: HashMap<String, i64>,
    /// Drop the `//` of labels in the main repository.
    pub strip_label_leading_slashes: bool,
    /// Rewrite absolute labels in the file's own package as relative ones.
    pub shorten_absolute_labels_to_relative: bool,
    /// The functions that override a `bazel_dep` in MODULE.bazel.
    pub module_overrides: HashSet<String>,
}

/// A profile as written: names and strings, before [`Profile::from_spec`] checks
/// and resolves them. Its fields are those of the AXL `Profile` record.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProfileSpec {
    pub name: String,
    /// The buildtools commit the profile reproduces, or empty.
    pub buildtools: String,
    /// The mechanism features, of `starlark-cst` and of this crate, by name.
    pub features: Vec<String>,
    /// `(match, value, file type)`: the file-name rules, first match wins.
    pub file_types: Vec<(String, String, String)>,
    /// `(file type, layout)`, the layout `declarative` or `default`; file types
    /// not listed print in the default layout.
    pub layouts: Vec<(String, String)>,
    /// `(rewrite, file types)`, in the order they run.
    pub rewrites: Vec<(String, Vec<String>)>,
    /// `(file type, groupings)`.
    pub keep_together: Vec<(String, Vec<String>)>,
    /// `(file type, call names)`: calls printed on one line exactly when the
    /// source wrote them on one line.
    pub compact_calls: Vec<(String, Vec<String>)>,
    pub tables: TablesSpec,
}

/// The [`Tables`] of a [`ProfileSpec`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TablesSpec {
    pub label_args: Vec<String>,
    pub label_denylist: Vec<String>,
    pub sortable_list_args: Vec<String>,
    pub sortable_denylist: Vec<String>,
    pub sortable_allowlist: Vec<String>,
    pub name_priority: Vec<(String, i64)>,
    pub strip_label_leading_slashes: bool,
    pub shorten_absolute_labels_to_relative: bool,
    pub module_overrides: Vec<String>,
}

/// A checked, resolved formatting profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub name: String,
    /// The buildtools commit the profile reproduces, or empty.
    pub buildtools: String,
    /// The `starlark-cst` features: lexer, parser, walk and printer.
    pub features: starlark_cst::Features,
    /// This crate's features: the rewrite pass.
    pub rewrite_features: Vec<Feature>,
    pub file_types: Vec<FileTypeRule>,
    pub layouts: BTreeMap<FileType, Style>,
    /// The rewrites in the order they run, each with the file types it runs on.
    pub rewrites: Vec<(Rewrite, Vec<FileType>)>,
    pub keep_together: BTreeMap<FileType, Vec<Grouping>>,
    pub compact_calls: BTreeMap<FileType, Vec<String>>,
    pub tables: Tables,
}

fn lookup<T>(what: &str, name: &str, f: impl Fn(&str) -> Option<T>) -> Result<T, String> {
    f(name).ok_or_else(|| format!("unknown {what} `{name}`"))
}

fn file_type(name: &str) -> Result<FileType, String> {
    lookup("file type", name, FileType::from_name)
}

fn set(items: &[String]) -> HashSet<String> {
    items.iter().cloned().collect()
}

impl Profile {
    /// Checks and resolves a profile as written: every name must be known, every
    /// file type and rewrite listed at most once where it keys a mapping, and
    /// some parser tables must implement the grammar features.
    pub fn from_spec(spec: &ProfileSpec) -> Result<Profile, String> {
        Profile::resolve(spec).map_err(|e| format!("profile `{}`: {e}", spec.name))
    }

    fn resolve(spec: &ProfileSpec) -> Result<Profile, String> {
        let mut features = starlark_cst::Features::NONE;
        let mut rewrite_features = Vec::new();
        for name in &spec.features {
            if let Some(f) = starlark_cst::Feature::from_name(name) {
                features = features.with(f);
            } else if let Some(f) = Feature::from_name(name) {
                if !rewrite_features.contains(&f) {
                    rewrite_features.push(f);
                }
            } else {
                return Err(format!("unknown feature `{name}`"));
            }
        }
        features.check()?;
        rewrite_features.sort();
        let file_types = spec
            .file_types
            .iter()
            .map(|(kind, value, ty)| {
                Ok(FileTypeRule {
                    kind: lookup("file name match", kind, NameMatch::from_name)?,
                    value: value.clone(),
                    ty: file_type(ty)?,
                })
            })
            .collect::<Result<_, String>>()?;
        let mut layouts = BTreeMap::new();
        for (ty, layout) in &spec.layouts {
            let style = match layout.as_str() {
                "declarative" => Style::Declarative,
                "default" => Style::Default,
                _ => return Err(format!("unknown layout `{layout}`")),
            };
            if layouts.insert(file_type(ty)?, style).is_some() {
                return Err(format!("file type `{ty}` has two layouts"));
            }
        }
        let mut rewrites = Vec::new();
        for (name, types) in &spec.rewrites {
            let rewrite = lookup("rewrite", name, Rewrite::from_name)?;
            if rewrites.iter().any(|(r, _)| *r == rewrite) {
                return Err(format!("rewrite `{name}` is listed twice"));
            }
            let types = types
                .iter()
                .map(|t| file_type(t))
                .collect::<Result<_, _>>()?;
            rewrites.push((rewrite, types));
        }
        let mut keep_together = BTreeMap::new();
        for (ty, names) in &spec.keep_together {
            let groupings = names
                .iter()
                .map(|n| lookup("grouping", n, Grouping::from_name))
                .collect::<Result<_, _>>()?;
            if keep_together.insert(file_type(ty)?, groupings).is_some() {
                return Err(format!("file type `{ty}` has two keep_together entries"));
            }
        }
        let mut compact_calls = BTreeMap::new();
        for (ty, names) in &spec.compact_calls {
            if compact_calls
                .insert(file_type(ty)?, names.clone())
                .is_some()
            {
                return Err(format!("file type `{ty}` has two compact_calls entries"));
            }
        }
        let t = &spec.tables;
        Ok(Profile {
            name: spec.name.clone(),
            buildtools: spec.buildtools.clone(),
            features,
            rewrite_features,
            file_types,
            layouts,
            rewrites,
            keep_together,
            compact_calls,
            tables: Tables {
                label_args: set(&t.label_args),
                label_denylist: set(&t.label_denylist),
                sortable_list_args: set(&t.sortable_list_args),
                sortable_denylist: set(&t.sortable_denylist),
                sortable_allowlist: set(&t.sortable_allowlist),
                name_priority: t.name_priority.iter().cloned().collect(),
                strip_label_leading_slashes: t.strip_label_leading_slashes,
                shorten_absolute_labels_to_relative: t.shorten_absolute_labels_to_relative,
                module_overrides: set(&t.module_overrides),
            },
        })
    }

    pub fn has(&self, f: Feature) -> bool {
        self.rewrite_features.contains(&f)
    }

    /// The type of a file named `filename` (a path; only its base name counts):
    /// the type of the first [`FileTypeRule`] that matches, else
    /// [`FileType::Default`], which the empty name always is.
    pub fn file_type(&self, filename: &str) -> FileType {
        if filename.is_empty() {
            return FileType::Default;
        }
        let base = filename
            .rsplit('/')
            .next()
            .unwrap_or(filename)
            .to_lowercase();
        let base = base.strip_suffix(".oss").unwrap_or(&base);
        let ext = base.rfind('.').map(|i| &base[i..]).unwrap_or("");
        let stem = &base[..base.len() - ext.len()];
        self.file_types
            .iter()
            .find(|r| match r.kind {
                NameMatch::Name => base == r.value,
                NameMatch::Suffix => base.ends_with(&r.value),
                NameMatch::Ext => ext == r.value,
                NameMatch::Stem => stem == r.value,
                NameMatch::StemPrefix => stem.starts_with(&r.value),
            })
            .map_or(FileType::Default, |r| r.ty)
    }

    /// The layout a file type prints in.
    pub fn style(&self, ty: FileType) -> Style {
        self.layouts.get(&ty).copied().unwrap_or(Style::Default)
    }

    /// The printer rules of a file type.
    pub fn print_rules(&self, ty: FileType) -> FileRules<'_> {
        FileRules { profile: self, ty }
    }
}

impl AsRef<Profile> for Profile {
    fn as_ref(&self) -> &Profile {
        self
    }
}

impl AsRef<Profile> for Buildtools {
    fn as_ref(&self) -> &Profile {
        crate::profiles::for_buildtools(*self)
    }
}

/// A shared profile, or a [`Buildtools`] commit naming its builtin one: what the
/// functions that keep the profile with a parsed file take.
pub trait IntoProfile {
    fn into_profile(self) -> Arc<Profile>;
}

impl IntoProfile for Arc<Profile> {
    fn into_profile(self) -> Arc<Profile> {
        self
    }
}

impl IntoProfile for &Arc<Profile> {
    fn into_profile(self) -> Arc<Profile> {
        self.clone()
    }
}

impl IntoProfile for Profile {
    fn into_profile(self) -> Arc<Profile> {
        Arc::new(self)
    }
}

impl IntoProfile for Buildtools {
    fn into_profile(self) -> Arc<Profile> {
        crate::profiles::for_buildtools_arc(self)
    }
}

/// The printer rules of one file type under a profile: its groupings and its
/// compact calls.
#[derive(Clone, Copy)]
pub struct FileRules<'p> {
    profile: &'p Profile,
    ty: FileType,
}

impl PrintRules for FileRules<'_> {
    fn keep_together(&self, s1: &Expr, s2: &Expr) -> bool {
        let Some(groupings) = self.profile.keep_together.get(&self.ty) else {
            return false;
        };
        groupings
            .iter()
            .any(|g| crate::grouping::applies(*g, s1, s2, &self.profile.tables))
    }

    fn call_compact(&self, call: &CallExpr) -> Option<bool> {
        let names = self.profile.compact_calls.get(&self.ty)?;
        let name = call.x.as_ident()?;
        if !names.iter().any(|n| n == name) {
            return None;
        }
        let start = call.x.span().0;
        let end = call.end.pos.advance(")");
        Some(start.line == end.line)
    }
}
