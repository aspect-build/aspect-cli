//! Per-directory configuration, built top-down and immutable once built.
//!
//! The root [`Config`] comes from the run's [`Options`] and the repository:
//! its root, its module name, the apparent repository names `MODULE.bazel`
//! gives its dependencies. The root BUILD file may pin the run's formatting
//! profile ([`pinned_profile`]). Each directory's config is its parent's plus its
//! own directives, interpreted in Gazelle's order: the core's (`map_kind`,
//! `alias_kind`, `lang`), the walk's (already applied by the directory cache,
//! see [`crate::walk`]), `resolve` and `resolve_regexp`, then each language's
//! typed directives and `configure` callback.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use orion_axl::AttrValue;
use orion_axl::values::{DirectiveSpec, DirectiveType};

use crate::directive::Directive;
use crate::label::Label;
use crate::merge::GlobMode;
use crate::rule::KindInfo;
use crate::walk::WalkConfig;

/// What a run writes for the BUILD files it generates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Write them.
    Fix,
    /// Print a unified diff against the files on disk; exit 1 when there is
    /// one.
    Diff,
    /// Print every file.
    Print,
}

/// Which directories' rules are indexed for resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Index {
    /// Every directory in the repository.
    All,
    /// The directories updated, and those languages ask for.
    Lazy,
    /// None.
    None,
}

/// Whether the run descends into subdirectories of the directories given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recursive {
    /// Recursive only when no directories are given.
    Auto,
    True,
    False,
}

impl Mode {
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        Ok(match s {
            "fix" => Mode::Fix,
            "diff" => Mode::Diff,
            "print" => Mode::Print,
            _ => anyhow::bail!("unrecognized emit mode: {s:?}"),
        })
    }
}

impl Index {
    /// Gazelle's `-index` values, including the boolean spellings.
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        Ok(match s {
            "true" | "all" => Index::All,
            "lazy" => Index::Lazy,
            "false" | "none" => Index::None,
            _ => anyhow::bail!(
                "invalid value for -index={s}; valid values are 'none', 'all', 'lazy'"
            ),
        })
    }
}

impl Recursive {
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        Ok(match s {
            "auto" => Recursive::Auto,
            "true" => Recursive::True,
            "false" => Recursive::False,
            _ => {
                anyhow::bail!("invalid value for -r={s}; valid values are 'auto', 'true', 'false'")
            }
        })
    }
}

/// The options of one run.
#[derive(Debug, Clone)]
pub struct Options {
    pub mode: Mode,
    pub index: Index,
    pub recursive: Recursive,
    /// The languages to run; empty for all.
    pub langs: Vec<String>,
    /// Exit 1 when an error is reported.
    pub strict: bool,
    /// Behave as aspect-gazelle's runner and its Gazelle v1 core do where
    /// they differ from Gazelle v2: fail the run, writing nothing, when the
    /// walk reports an error (a BUILD file that cannot be read or parsed, a
    /// `map_kind` that cannot be looked up), which v2 does only under
    /// `strict`; stop at the runner's removed `gitignore` directive; log an
    /// unknown directive, failing only under `strict`, and a malformed core
    /// directive (`map_kind`, `alias_kind`, `resolve`, `resolve_regexp`),
    /// where v2 reports them as errors; keep a `# keep` that keeps nothing in
    /// fix mode, as v1 has no `-remove_noop_keep_comments`, which v2's fix
    /// turns on; and, when a language reported an error of severity failing,
    /// fail the run before it writes, after every language's `on_finish`, as
    /// v1 calls `AfterResolvingDeps`, where gazelle_cc exits 1, before it
    /// emits, and v2 calls it after.
    pub aspect_gazelle: bool,
    /// Allow destructive fixes.
    pub fix: bool,
    /// The directories to update, relative to `work_dir` or absolute; empty
    /// for the repository root.
    pub dirs: Vec<String>,
    /// The directory relative paths are read against, Gazelle's working
    /// directory: as Go's `os.Getwd` gives it, through any link the shell's
    /// `$PWD` names ([`go_getwd`]). A relative `repo_root`, directory in
    /// `dirs` and `patch` are joined to it lexically, as Gazelle joins them,
    /// so `..` goes up from a link as named; a relative `repo_config` is
    /// opened from it as the file system resolves it, where `..` goes up
    /// from the link's target, as Gazelle opens it from the process's
    /// working directory.
    pub work_dir: PathBuf,
    /// The repository root; by default the nearest directory at or above
    /// `work_dir`, as named, with a `MODULE.bazel`, `REPO.bazel` or
    /// `WORKSPACE` file.
    pub repo_root: Option<PathBuf>,
    /// File names a BUILD file may have; the first names new files.
    pub build_file_names: Vec<String>,
    /// Globs of paths to leave out, relative to the repository root.
    pub excludes: Vec<String>,
    /// Leave out what `.gitignore` files match, as aspect-gazelle's
    /// `-gitignore` (on by default there) does, other than the files git
    /// tracks, which aspect-gazelle leaves out too. Off by default, as
    /// Gazelle has no such option; `aspect generate` turns it on unless
    /// given `--gitignore=false`.
    pub gitignore: bool,
    /// Under `gitignore`, run git, which says which files it tracks, with
    /// the `GIT_DIR`, `GIT_INDEX_FILE`, `GIT_WORK_TREE` and other repository
    /// variables this process has, so a run from a git hook reads the index
    /// the hook commits. Off by default: git then finds the repository from
    /// the root alone, so a test or harness run from a hook reads its own
    /// fixture's repository. `aspect generate` turns it on.
    pub inherit_git_env: bool,
    /// In fix mode, print the path of each file written, each followed by a
    /// NUL byte.
    pub print0: bool,
    /// In diff mode, write the diff to this file instead of stdout.
    pub patch: Option<PathBuf>,
    /// Drop `# keep` comments that keep nothing. Fix mode turns this on too,
    /// except under `aspect_gazelle`.
    pub remove_noop_keep_comments: bool,
    /// What every logged message starts with.
    pub log_prefix: String,
    /// Worker threads; 0 for the performance cores, at most eight.
    pub jobs: usize,
    /// The formatting profile whose parser and formatter BUILD files go
    /// through.
    pub profile: Arc<bazel_starlark::Profile>,
    /// Directive values the run starts from at the repository root, as
    /// `(directive, value)`, for the languages that declare the directive:
    /// what a reference generator's language flags set, such as Gazelle's
    /// `-proto`. They seed `ctx.config` before the root's own directives
    /// apply, but are not in any `ctx.directives`.
    pub flag_directives: Vec<(String, String)>,
    /// Whether the repository builds with Bzlmod, `ctx.bzlmod`: Gazelle's
    /// `-bzlmod`. Without it, whether the repository root has a
    /// `MODULE.bazel`.
    pub bzlmod: Option<bool>,
    /// The repository configuration file languages read repositories from
    /// (`ctx.repos`), relative to `work_dir` or absolute: Gazelle's
    /// `-repo_config`. Without it, under Bzlmod, the configuration
    /// bazel-gazelle's `go_deps` extension writes, rebuilt from the files
    /// `MODULE.bazel` names ([`crate::go_deps`]); else the repository's
    /// WORKSPACE file.
    pub repo_config: Option<PathBuf>,
    /// The extraction cache; a run without one uses a fresh in-memory cache.
    /// A cache passed to several runs serves them all, and one opened on a
    /// directory is saved there when a run that changed it ends.
    pub extract_cache: Option<Arc<orion_extract::Cache>>,
    /// The AXL function that composes the run's stages; by default
    /// `fix_update` of `@aspect//generate/driver.axl`.
    pub driver: orion_axl::Driver,
    /// The directory listing started ahead of the run
    /// ([`crate::run::Prefetch`]), if any.
    pub prefetch: Option<Arc<crate::run::Prefetch>>,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            mode: Mode::Fix,
            index: Index::Lazy,
            recursive: Recursive::Auto,
            langs: Vec::new(),
            strict: false,
            aspect_gazelle: false,
            fix: false,
            dirs: Vec::new(),
            work_dir: PathBuf::from("."),
            repo_root: None,
            build_file_names: DEFAULT_BUILD_FILE_NAMES.map(str::to_owned).to_vec(),
            excludes: Vec::new(),
            gitignore: false,
            inherit_git_env: false,
            print0: false,
            patch: None,
            remove_noop_keep_comments: false,
            log_prefix: "generate: ".to_owned(),
            jobs: 0,
            profile: bazel_starlark::IntoProfile::into_profile(
                bazel_starlark::Buildtools::default(),
            ),
            flag_directives: Vec::new(),
            bzlmod: None,
            repo_config: None,
            extract_cache: None,
            driver: orion_axl::Driver::Default,
            prefetch: None,
        }
    }
}

/// A `map_kind` replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MappedKind {
    /// The kind the meta-resolver reads the replacement's rules as: for a
    /// directive, its key, or the kind before the `:` of a qualified key
    /// such as `ts_project:{dirname}_tests` when that kind is declared with
    /// `qualified_map_kind`; for a replacement a run applied to a rule, the
    /// rule's own kind.
    pub from_kind: String,
    pub kind_name: String,
    /// The `.bzl` file the replacement is loaded from.
    pub kind_load: String,
}

/// A language's configuration in one directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LangConfig {
    /// Typed values of the directives the language declares, `ctx.config`.
    ///
    /// Shared with the parent's while the directory sets none of the
    /// language's directives, as most directories do.
    pub values: Arc<Vec<(String, AttrValue)>>,
    /// What its `configure` callbacks derived, `ctx.data`: a frozen layer
    /// over the parent directory's, shared by every callback.
    pub data: orion_axl::Data,
    /// Whether the language's on/off directive, `# aspect:<language>
    /// disabled`, turns it off here ([`LANGUAGE_SWITCH_VALUES`]).
    pub disabled: bool,
}

/// The values of a language's on/off directive, a directive named after
/// the language that the core reads for every language that does not
/// declare a directive of its own name, each with whether it turns the
/// language off, matched ignoring ASCII case: `enabled` or `true` runs the
/// language in the directory and those below, `disabled` or `false` turns
/// it off there, leaving its existing rules as they are, as aspect-gazelle's
/// switch named after an extension did.
pub const LANGUAGE_SWITCH_VALUES: [(&str, bool); 4] = [
    ("enabled", false),
    ("true", false),
    ("disabled", true),
    ("false", true),
];

/// Whether language `name` is off in a directory whose parent's switch
/// turns it off when `disabled`, given the directory's own lines of its
/// on/off directive ([`LANGUAGE_SWITCH_VALUES`]): the last valid line wins.
/// Each other value is an error that leaves the switch as it was, and so is
/// a line that continues the language's name with a character a directive
/// key cannot hold, such as `# aspect:<name>.opt x`: aspect-gazelle read
/// such a line as the switch, set to `.opt x`, which turned the extension
/// off, and this reads it as that same switch but refuses the value.
pub fn language_switch(name: &str, disabled: bool, lines: &[&Directive]) -> (bool, Vec<String>) {
    let mut disabled = disabled;
    let mut errs = Vec::new();
    for d in lines {
        let v = d.value.as_str();
        if let Some((_, off)) = LANGUAGE_SWITCH_VALUES
            .iter()
            .find(|(s, _)| s.eq_ignore_ascii_case(v))
        {
            disabled = *off;
        } else if v.starts_with(|c: char| !c.is_whitespace() && !c.is_alphanumeric() && c != '_') {
            errs.push(format!(
                "{prefix}{name}{v}: a directive key ends before the first character that is not a letter, digit or underscore, so this line sets the on/off directive of language {name} to {v:?}, which aspect-gazelle read as `disabled`; write `# aspect:{name} disabled`, or name a directive the language declares",
                prefix = d.prefix.as_str(),
            ));
        } else {
            errs.push(format!(
                "{prefix}{name}: {v:?} is none of enabled, disabled, true and false (aspect-gazelle turned the language off for any value but enabled)",
                prefix = d.prefix.as_str(),
            ));
        }
    }
    (disabled, errs)
}

/// `resolve` and `resolve_regexp` overrides in effect in a directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolveConfig {
    /// `(import language, rule language, import)` to label, later first.
    pub overrides: Vec<((String, String, String), Label)>,
    pub regexp_overrides: Vec<RegexpOverride>,
}

/// A `resolve_regexp` override.
#[derive(Debug, Clone)]
pub struct RegexpOverride {
    pub imp_lang: String,
    pub regex: regex::Regex,
    /// The rule language it applies to; empty for any.
    pub lang: String,
    pub dep: Label,
    /// Whether the label a back-reference substitution makes parses as the
    /// Gazelle v1 core aspect-gazelle runs on parses it
    /// ([`Label::parse_v1`]).
    pub v1: bool,
}

/// Overrides are equal when their expressions are, as written.
impl PartialEq for RegexpOverride {
    fn eq(&self, other: &Self) -> bool {
        self.imp_lang == other.imp_lang
            && self.regex.as_str() == other.regex.as_str()
            && self.lang == other.lang
            && self.dep == other.dep
            && self.v1 == other.v1
    }
}

impl Eq for RegexpOverride {}

/// The resolving-language name aspect-gazelle's orion host answered
/// `resolve` directives to for every extension it ran.
pub const ORION_RESOLVER: &str = "orion";

/// How a language resolves, from `generate.language(...,
/// gazelle_resolution = ...)`: how its `resolve` and `resolve_regexp`
/// directives match its imports, and whose index records a lookup of
/// another language that names no provider reads
/// ([`crate::index::Scope`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Resolution {
    /// As aspect-gazelle's orion host resolved for every extension: a
    /// directive naming the language, or [`ORION_RESOLVER`], as the
    /// resolving language, then one naming the import's own language, which
    /// is what the three-argument form names; its records are every
    /// language's to read.
    #[default]
    Extension,
    /// As Gazelle resolves for a language: a directive naming the language
    /// as the resolving language; its records are its own to read, but for
    /// a lookup that names it as the provider.
    Gazelle,
}

impl ResolveConfig {
    /// The label a user override gives import `imp` of import language
    /// `imp_lang` from a rule of language `lang`, which matches overrides as
    /// `m` says: for each group of resolving-language names it answers to,
    /// in turn, the deepest, latest exact override, else the latest
    /// matching regexp override (one naming no resolving language matches
    /// any). A language matching as [`Resolution::Extension`] answers to
    /// its name and [`ORION_RESOLVER`] together, then to `imp_lang`, as
    /// aspect-gazelle's resolver tried `orion` and then the import's
    /// provider.
    pub fn find(&self, imp_lang: &str, imp: &str, lang: &str, m: Resolution) -> Option<Label> {
        let groups: &[&[&str]] = match m {
            Resolution::Gazelle => &[&[lang]],
            Resolution::Extension => &[&[lang, ORION_RESOLVER], &[imp_lang]],
        };
        groups
            .iter()
            .find_map(|names| self.find_for(imp_lang, imp, names))
    }

    /// [`ResolveConfig::find`] for one group of resolving-language names.
    fn find_for(&self, imp_lang: &str, imp: &str, names: &[&str]) -> Option<Label> {
        if let Some((_, l)) = self
            .overrides
            .iter()
            .find(|((il, rl, i), _)| il == imp_lang && names.contains(&rl.as_str()) && i == imp)
        {
            return Some(l.clone());
        }
        for o in self.regexp_overrides.iter().rev() {
            if o.imp_lang == imp_lang
                && o.regex.is_match(imp)
                && (o.lang.is_empty() || names.contains(&o.lang.as_str()))
            {
                let dep = o.dep.to_string();
                if !dep.contains('$') {
                    return Some(o.dep.clone());
                }
                let replaced = o.regex.replace_all(imp, dep.as_str()).into_owned();
                let parse = if o.v1 { Label::parse_v1 } else { Label::parse };
                return Some(parse(&replaced).unwrap_or_else(|_| o.dep.clone()));
            }
        }
        None
    }
}

/// The configuration of one directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub repo_root: PathBuf,
    /// The repository's module name, or its WORKSPACE name.
    pub repo_name: String,
    pub valid_build_file_names: Vec<String>,
    pub should_fix: bool,
    pub strict: bool,
    pub index_libraries: bool,
    pub index_lazy: bool,
    /// `map_kind` replacements by the key the directive maps: a kind, or a
    /// kind qualified as `<kind>:<qualifier>`, which renames only the rules
    /// a language emits with that `map_kind_key` (see [`MappedKind`]).
    pub kind_map: BTreeMap<String, MappedKind>,
    pub alias_map: BTreeMap<String, String>,
    /// The languages to run; empty for all.
    pub langs: Vec<String>,
    /// Module name to apparent repository name, from `MODULE.bazel`.
    pub apparent_names: Arc<BTreeMap<String, String>>,
    /// The names a label may give the main repository after a single `@`
    /// ([`main_repo_names`]).
    pub main_repo_names: Arc<Vec<String>>,
    pub walk: Arc<WalkConfig>,
    pub resolve: Arc<ResolveConfig>,
    /// Each language's configuration, in the run's language order.
    pub lang: Vec<Arc<LangConfig>>,
    /// Whom the run's merge gives an existing value holding a glob: the
    /// same for every directory, from the root BUILD file's
    /// [`GLOB_OWNERSHIP`] directive and what the run covers.
    pub globs: GlobMode,
}

impl Config {
    /// The name new BUILD files get.
    pub fn default_build_file_name(&self) -> &str {
        &self.valid_build_file_names[0]
    }

    /// The apparent name of module `module`, or empty when `MODULE.bazel`
    /// does not depend on it.
    pub fn apparent_name(&self, module: &str) -> String {
        self.apparent_names.get(module).cloned().unwrap_or_default()
    }

    /// Whether the `lang` directive (or `--lang`) lets language `name` run in
    /// this directory.
    pub fn lang_enabled(&self, name: &str) -> bool {
        self.langs.is_empty() || self.langs.iter().any(|l| l == name)
    }

    /// Whether language `name`, at `index` in run order, runs in this
    /// directory: `lang` lets it, and its on/off directive does not turn it
    /// off ([`LangConfig::disabled`], set once the directory is configured).
    pub fn runs(&self, index: usize, name: &str) -> bool {
        self.lang_enabled(name) && !self.lang.get(index).is_some_and(|l| l.disabled)
    }
}

/// The names a BUILD file may have by default, as in Gazelle: the first
/// names a new one.
pub const DEFAULT_BUILD_FILE_NAMES: [&str; 2] = ["BUILD.bazel", "BUILD"];

/// The directives the core itself reads, besides the walk's.
pub const CORE_DIRECTIVES: &[&str] = &[
    "map_kind",
    "alias_kind",
    "lang",
    "resolve",
    "resolve_regexp",
];

/// The directives only Orion defines that the core reads, which `# gazelle:`
/// may not spell.
pub const ORION_CORE_DIRECTIVES: &[&str] = &[FORMAT_PROFILE, GLOB_OWNERSHIP];

/// The directive that pins the formatting profile of a repository's BUILD
/// files, read from the root BUILD file only (see [`pinned_profile`]).
pub const FORMAT_PROFILE: &str = "format_profile";

/// The directive that records that a repository's generator owns the globs
/// no `# keep` keeps (`# aspect:glob_ownership generator`), read from the
/// root BUILD file only (see [`root_globs`]).
pub const GLOB_OWNERSHIP: &str = "glob_ownership";

/// The one value [`GLOB_OWNERSHIP`] takes.
pub const GLOB_OWNERSHIP_GENERATOR: &str = "generator";

/// Applies the core's directives of a directory to `c`, as Gazelle's
/// `CommonConfigurer` and `resolve.Configurer`. Returns the errors, among
/// them a [`FORMAT_PROFILE`] or [`GLOB_OWNERSHIP`] directive outside the
/// root, each of which sets something for the whole run, and a
/// [`GLOB_OWNERSHIP`] of another value than `generator`, and what to log. A malformed `map_kind` or
/// `alias_kind` ends the directory's common directives, and a malformed
/// `resolve` or `resolve_regexp` is skipped; with `v1` they are logged, as
/// aspect-gazelle's Gazelle v1 core logs them, else they are errors. With
/// `v1`, their labels, and those a `resolve_regexp` substitution makes, parse
/// as that core parses them ([`Label::parse_v1`]).
/// `kinds`, the run's kind info by kind, says which kinds a `map_kind` key
/// may qualify ([`MappedKind::from_kind`]).
pub fn configure_core(
    c: &mut Config,
    rel: &str,
    directives: &[Directive],
    v1: bool,
    kinds: &BTreeMap<String, Arc<KindInfo>>,
) -> (Vec<String>, Vec<String>) {
    let common = configure_common(c, directives, kinds);
    let resolve = configure_resolve(c, rel, directives, v1);
    let (mut errs, log) = if v1 {
        (Vec::new(), [common, resolve].concat())
    } else {
        ([common, resolve].concat(), Vec::new())
    };
    if !rel.is_empty() && directives.iter().any(|d| d.key == FORMAT_PROFILE) {
        errs.push(format!(
            "{rel}: the {FORMAT_PROFILE} directive formats the whole repository; set it in the root BUILD file"
        ));
    }
    for d in directives.iter().filter(|d| d.key == GLOB_OWNERSHIP) {
        if !rel.is_empty() {
            errs.push(format!(
                "{rel}: the {GLOB_OWNERSHIP} directive applies to the whole repository; set it in the root BUILD file"
            ));
        } else if d.prefix == crate::directive::Prefix::Aspect
            && d.value != GLOB_OWNERSHIP_GENERATOR
        {
            errs.push(format!(
                "{GLOB_OWNERSHIP} {:?}: the only value is {GLOB_OWNERSHIP_GENERATOR}",
                d.value
            ));
        }
    }
    (errs, log)
}

/// The root BUILD file of the repository at `root`, the first of
/// `build_file_names` there, parsed with `profile`; `None` when there is
/// none or it does not parse, which leaves the run to report it.
fn root_build_file(
    root: &Path,
    build_file_names: &[String],
    profile: &Arc<bazel_starlark::Profile>,
) -> Option<(PathBuf, crate::rule::File)> {
    let path = build_file_names
        .iter()
        .map(|n| root.join(n))
        .find(|p| p.is_file())?;
    let f = crate::rule::File::load(&path, "", profile).ok()?;
    Some((path, f))
}

/// The last `# aspect:` directive `key` among `f`'s.
fn last_aspect_directive<'a>(f: &'a crate::rule::File, key: &str) -> Option<&'a Directive> {
    f.directives
        .iter()
        .rev()
        .find(|d| d.key == key && d.prefix == crate::directive::Prefix::Aspect)
}

/// The formatting profile a run over the repository at `root` formats its
/// BUILD files with: the builtin profile the root BUILD file's last
/// `# aspect:format_profile <name>` directive names, else `profile`. The
/// root BUILD file is the first of `build_file_names` there; it is parsed
/// with `profile`, and one that does not parse pins nothing, leaving the
/// run to report it. Fails when the directive names no builtin profile.
pub fn pinned_profile(
    root: &Path,
    build_file_names: &[String],
    profile: &Arc<bazel_starlark::Profile>,
) -> Result<Arc<bazel_starlark::Profile>, String> {
    let Some((path, f)) = root_build_file(root, build_file_names, profile) else {
        return Ok(profile.clone());
    };
    let Some(d) = last_aspect_directive(&f, FORMAT_PROFILE) else {
        return Ok(profile.clone());
    };
    let name = d.value.trim();
    bazel_starlark::profiles::get(name).ok_or_else(|| {
        format!(
            "{}: {FORMAT_PROFILE} {name:?} is not a builtin formatting profile (builtin: {})",
            path.display(),
            bazel_starlark::profiles::NAMES.join(", ")
        )
    })
}

/// Whether the root BUILD file of the repository at `root`, read as
/// [`pinned_profile`] reads it, says `# aspect:glob_ownership generator`.
/// Another value is no switch; [`configure_core`] reports it.
pub fn root_globs(
    root: &Path,
    build_file_names: &[String],
    profile: &Arc<bazel_starlark::Profile>,
) -> bool {
    root_build_file(root, build_file_names, profile).is_some_and(|(_, f)| {
        last_aspect_directive(&f, GLOB_OWNERSHIP)
            .is_some_and(|d| d.value == GLOB_OWNERSHIP_GENERATOR)
    })
}

/// `map_kind`, `alias_kind` and `lang`. The first malformed directive ends
/// the directory's configuration, as an error from Gazelle's
/// `CommonConfigurer` does. A `map_kind` key that qualifies a kind of
/// `kinds` declared with `qualified_map_kind` maps from that kind; any other
/// key maps from itself, as in Gazelle.
fn configure_common(
    c: &mut Config,
    directives: &[Directive],
    kinds: &BTreeMap<String, Arc<KindInfo>>,
) -> Vec<String> {
    let mut errs = Vec::new();
    for d in directives {
        match d.key.as_str() {
            "map_kind" => {
                let vals: Vec<&str> = d.value.split_whitespace().collect();
                if vals.len() != 3 {
                    errs.push(format!(
                        "expected three arguments (gazelle:map_kind from_kind to_kind load_file), got {}",
                        go_list(&vals)
                    ));
                    return errs;
                }
                let from_kind = match vals[0].split_once(':') {
                    Some((kind, _)) if kinds.get(kind).is_some_and(|k| k.qualified_map_kind) => {
                        kind
                    }
                    _ => vals[0],
                };
                c.kind_map.insert(
                    vals[0].to_owned(),
                    MappedKind {
                        from_kind: from_kind.to_owned(),
                        kind_name: vals[1].to_owned(),
                        kind_load: vals[2].to_owned(),
                    },
                );
            }
            "alias_kind" => {
                let vals: Vec<&str> = d.value.split_whitespace().collect();
                if vals.len() != 2 {
                    errs.push(format!(
                        "expected two arguments (gazelle:alias_kind alias_kind underlying_kind), got {}",
                        go_list(&vals)
                    ));
                    return errs;
                }
                if vals[0] == vals[1] {
                    errs.push(format!(
                        "alias_kind: alias kind {:?} is the same as the underlying kind {:?}",
                        vals[0], vals[1]
                    ));
                    return errs;
                }
                c.alias_map.insert(vals[0].to_owned(), vals[1].to_owned());
            }
            "lang" => {
                c.langs = if d.value.is_empty() {
                    Vec::new()
                } else {
                    d.value.split(',').map(str::to_owned).collect()
                };
            }
            _ => {}
        }
    }
    errs
}

/// Go's `%v` of a string slice.
fn go_list(vals: &[&str]) -> String {
    format!("[{}]", vals.join(" "))
}

fn configure_resolve(c: &mut Config, rel: &str, directives: &[Directive], v1: bool) -> Vec<String> {
    let parse = if v1 { Label::parse_v1 } else { Label::parse };
    let mut errs = Vec::new();
    let mut added = Vec::new();
    let mut regexps = Vec::new();
    for d in directives {
        let parts: Vec<&str> = d.value.split_whitespace().collect();
        match d.key.as_str() {
            "resolve" => {
                let (key, lbl) = match parts.len() {
                    3 => ((parts[0], parts[0], parts[1]), parts[2]),
                    4 => ((parts[0], parts[1], parts[2]), parts[3]),
                    _ => {
                        errs.push(format!(
                            "could not parse directive: {}\n\texpected gazelle:resolve source-language [import-language] import-string label",
                            d.value
                        ));
                        continue;
                    }
                };
                match parse(lbl) {
                    Ok(dep) => added.push((
                        (key.0.to_owned(), key.1.to_owned(), key.2.to_owned()),
                        dep.abs("", rel),
                    )),
                    Err(e) => errs.push(format!("gazelle:resolve {}: {e}", d.value)),
                }
            }
            "resolve_regexp" => {
                let (imp_lang, lang, re, lbl) = match parts.len() {
                    3 => (parts[0], "", parts[1], parts[2]),
                    4 => (parts[0], parts[1], parts[2], parts[3]),
                    _ => {
                        errs.push(format!(
                            "could not parse directive: {}\n\texpected gazelle:resolve_regexp source-language [import-language] import-string-regex label",
                            d.value
                        ));
                        continue;
                    }
                };
                let regex = match regex::Regex::new(re) {
                    Ok(r) => r,
                    Err(e) => {
                        errs.push(format!("gazelle:resolve_regexp {}: {e}", d.value));
                        continue;
                    }
                };
                match parse(lbl) {
                    Ok(dep) => regexps.push(RegexpOverride {
                        imp_lang: imp_lang.to_owned(),
                        regex,
                        lang: lang.to_owned(),
                        dep: dep.abs("", rel),
                        v1,
                    }),
                    Err(e) => errs.push(format!("gazelle:resolve_regexp {}: {e}", d.value)),
                }
            }
            _ => {}
        }
    }
    if !added.is_empty() || !regexps.is_empty() {
        let mut rc = (*c.resolve).clone();
        added.reverse();
        let mut overrides = added;
        overrides.extend(rc.overrides);
        rc.overrides = overrides;
        rc.regexp_overrides.extend(regexps);
        c.resolve = Arc::new(rc);
    }
    errs
}

/// The typed values of a language's directives in a directory: the parent's,
/// updated by this directory's lines. A string, enum, bool or int takes the
/// last line's value, a list the last line's whitespace-separated values
/// (every line's, one list per line, when repeated), and `lines` every line's
/// whole value, in place of the list it inherits. A value a directive's
/// schema refuses is an error, and leaves the value as it was.
pub fn typed_values(
    specs: &[(String, DirectiveSpec)],
    parent: &[(String, AttrValue)],
    directives: &[Directive],
) -> (Vec<(String, AttrValue)>, Vec<String>) {
    let mut errs = Vec::new();
    let mut values = Vec::with_capacity(specs.len());
    for (name, spec) in specs {
        let mut value = parent
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .unwrap_or_else(|| default_value(spec));
        let mut own_lines: Option<Vec<AttrValue>> = None;
        for d in directives.iter().filter(|d| &d.key == name) {
            match &spec.ty {
                DirectiveType::String { .. } => value = AttrValue::String(d.value.clone()),
                DirectiveType::List { args, repeated } => {
                    let items: Vec<AttrValue> = d
                        .value
                        .split_whitespace()
                        .map(|s| AttrValue::String(s.to_owned()))
                        .collect();
                    if let Some(n) = args
                        && items.len() != *n as usize
                    {
                        errs.push(format!(
                            "gazelle:{name} takes {n} arguments, got {}: {:?}",
                            items.len(),
                            d.value
                        ));
                        continue;
                    }
                    if *repeated {
                        if let AttrValue::List(lines) = &mut value {
                            lines.push(AttrValue::List(items));
                        }
                    } else {
                        value = AttrValue::List(items);
                    }
                }
                DirectiveType::Enum {
                    values: allowed, ..
                } => {
                    if allowed.contains(&d.value) {
                        value = AttrValue::String(d.value.clone());
                    } else {
                        errs.push(format!(
                            "gazelle:{name}: {:?} is not one of {}",
                            d.value,
                            allowed.join(", ")
                        ));
                    }
                }
                DirectiveType::Lines { .. } => own_lines
                    .get_or_insert_with(Vec::new)
                    .push(AttrValue::String(d.value.clone())),
                DirectiveType::Bool {
                    true_values: Some(t),
                    ..
                } => value = AttrValue::Bool(t.contains(&d.value)),
                DirectiveType::Bool {
                    true_values: None, ..
                } => match parse_bool(&d.value) {
                    Some(b) => value = AttrValue::Bool(b),
                    None => errs.push(format!("gazelle:{name}: {:?} is not a boolean", d.value)),
                },
                DirectiveType::Int { .. } => match d.value.parse::<i64>() {
                    Ok(i) => value = AttrValue::Int(i),
                    Err(_) => errs.push(format!(
                        "gazelle:{name}: {:?} is not a base-10 integer that fits in 64 bits",
                        d.value
                    )),
                },
            }
        }
        if let Some(lines) = own_lines {
            value = AttrValue::List(lines);
        }
        values.push((name.clone(), value));
    }
    (values, errs)
}

/// A boolean as Go's `strconv.ParseBool` reads it, as Gazelle reads a
/// boolean flag's value and a boolean directive's.
pub fn parse_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

fn default_value(spec: &DirectiveSpec) -> AttrValue {
    match &spec.ty {
        DirectiveType::String { default } | DirectiveType::Enum { default, .. } => default
            .as_ref()
            .map_or(AttrValue::None, |d| AttrValue::String(d.clone())),
        DirectiveType::List { .. } => AttrValue::List(Vec::new()),
        DirectiveType::Lines { default } => {
            AttrValue::List(default.iter().cloned().map(AttrValue::String).collect())
        }
        DirectiveType::Bool { default, .. } => AttrValue::Bool(*default),
        DirectiveType::Int { default } => default.map_or(AttrValue::None, AttrValue::Int),
    }
}

/// The working directory as Go's `os.Getwd` gives it to Gazelle: `pwd`, the
/// shell's `$PWD`, when it is absolute and names the same directory as
/// `cwd`, the process's working directory, through links included; else
/// `cwd`.
pub fn go_getwd(pwd: Option<&std::ffi::OsStr>, cwd: &Path) -> PathBuf {
    use std::os::unix::fs::MetadataExt;
    let same = |a: &Path| match (std::fs::metadata(a), std::fs::metadata(cwd)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    };
    match pwd.map(Path::new) {
        Some(pwd) if pwd.is_absolute() && same(pwd) => pwd.to_path_buf(),
        _ => cwd.to_path_buf(),
    }
}

/// The nearest directory at or above `dir` holding a file that marks a
/// repository root, as Gazelle's `FindRepoRoot`.
pub fn find_repo_root(dir: &Path) -> Option<PathBuf> {
    const MARKERS: &[&str] = &["WORKSPACE.bazel", "WORKSPACE", "REPO.bazel", "MODULE.bazel"];
    let mut dir = Some(dir);
    while let Some(d) = dir {
        if MARKERS.iter().any(|m| d.join(m).is_file()) {
            return Some(d.to_path_buf());
        }
        dir = d.parent();
    }
    None
}

/// The path of the repository's WORKSPACE file, existing or not.
pub fn workspace_file(root: &Path) -> PathBuf {
    for name in ["WORKSPACE.bazel", "WORKSPACE"] {
        let p = root.join(name);
        if p.is_file() {
            return p;
        }
    }
    root.join("WORKSPACE")
}

/// The calls of a parsed Starlark file with their kind and `name`.
fn calls(
    f: &starlark_cst::File,
) -> impl Iterator<Item = (&str, Option<String>, &starlark_cst::CallExpr)> {
    f.stmts.iter().filter_map(|s| {
        let c = s.as_call()?;
        let kind = c.x.as_ident()?;
        let name = c.kwarg("name").and_then(crate::rule::string_value);
        Some((kind, name, c))
    })
}

fn parse_starlark(path: &Path) -> Result<Option<starlark_cst::File>, String> {
    let data = match std::fs::read_to_string(path) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    starlark_cst::parse(&path.to_string_lossy(), &data)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// The repository's name: `module(name = ...)` in `MODULE.bazel`, else
/// `workspace(name = ...)` in the WORKSPACE file, else empty.
pub fn repo_name(root: &Path) -> Result<String, String> {
    if let Some(f) = parse_starlark(&root.join("MODULE.bazel"))? {
        if let Some(name) = calls(&f).find_map(|(k, n, _)| (k == "module").then_some(n).flatten()) {
            return Ok(name);
        }
        if calls(&f).any(|(k, _, _)| k == "module") {
            return Ok(String::new());
        }
    }
    let name = workspace_name(root);
    Ok(if name == "com_google_googleapis" {
        "go_googleapis".to_owned()
    } else {
        name
    })
}

/// The `workspace(name = ...)` of the WORKSPACE file, or empty.
fn workspace_name(root: &Path) -> String {
    workspace_name_in(&workspace_file(root))
}

/// The `workspace(name = ...)` of the WORKSPACE file Bazel reads under
/// Bzlmod: `WORKSPACE.bzlmod` when it exists, which replaces
/// `WORKSPACE.bazel` and `WORKSPACE` even when it names nothing, else
/// [`workspace_file`]. Empty when the file names nothing.
fn bzlmod_workspace_name(root: &Path) -> String {
    let bzlmod = root.join("WORKSPACE.bzlmod");
    if bzlmod.is_file() {
        workspace_name_in(&bzlmod)
    } else {
        workspace_name(root)
    }
}

/// The `workspace(name = ...)` of the WORKSPACE file `path`, or empty.
fn workspace_name_in(path: &Path) -> String {
    let Ok(Some(f)) = parse_starlark(path) else {
        return String::new();
    };
    calls(&f)
        .find_map(|(k, n, _)| (k == "workspace").then(|| n.unwrap_or_default()))
        .unwrap_or_default()
}

/// The names a label may give the main repository after a single `@`.
/// With a `MODULE.bazel`, the root module's apparent name: its `repo_name`,
/// else its `name`, so under `module(name = "probe", repo_name = "p")` `@p`
/// names it and `@probe` does not; none when the file has no `module` call
/// or it names nothing. Bazel refuses a `bazel_dep` that takes the root
/// module's apparent name, so no other repository has it. Also, with or
/// without a `MODULE.bazel`, the `workspace` name of the WORKSPACE file
/// Bazel reads under Bzlmod ([`bzlmod_workspace_name`]), as written, where
/// [`repo_name`] renames `com_google_googleapis` for Go:
/// Bazel makes the main repository visible by it whenever the WORKSPACE
/// file is enabled (Bazel 7's default, Bazel 8 with `--enable_workspace`),
/// unless a repository the `MODULE.bazel` files name takes it
/// ([`module_repo_names`]), which Bazel resolves first. Orion does not know
/// whether the WORKSPACE file is enabled, so it returns the name either way;
/// where the file is not enabled, Bazel fails on a label by it. It takes
/// Bzlmod to be enabled, Bazel 7's and 8's default: with `--noenable_bzlmod`
/// Bazel reads `WORKSPACE.bazel` or `WORKSPACE` even beside a
/// `WORKSPACE.bzlmod`.
pub fn main_repo_names(root: &Path) -> Result<Vec<String>, String> {
    let mut names: Vec<String> = parse_starlark(&root.join("MODULE.bazel"))?
        .and_then(|f| {
            calls(&f)
                .find(|(k, _, _)| *k == "module")
                .and_then(|(_, name, call)| {
                    call.kwarg("repo_name")
                        .and_then(crate::rule::string_value)
                        .filter(|r| !r.is_empty())
                        .or(name)
                })
        })
        .filter(|n| !n.is_empty())
        .into_iter()
        .collect();
    let workspace = bzlmod_workspace_name(root);
    if !workspace.is_empty()
        && !names.contains(&workspace)
        && !module_repo_names(root)?.contains(&workspace)
    {
        names.push(workspace);
    }
    Ok(names)
}

/// Calls `f` with the kind, `name` and call of each call of `MODULE.bazel`
/// and the files it `include`s; with no `MODULE.bazel`, never.
fn for_each_module_call(
    root: &Path,
    mut f: impl FnMut(&str, Option<String>, &starlark_cst::CallExpr),
) -> Result<(), String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut queue = vec![PathBuf::from("MODULE.bazel")];
    while let Some(rel) = queue.pop() {
        if !seen.insert(rel.clone()) {
            continue;
        }
        let path = root.join(&rel);
        let file = match parse_starlark(&path)? {
            Some(file) => file,
            None if rel == Path::new("MODULE.bazel") => return Ok(()),
            None => {
                return Err(format!(
                    "open {}: no such file or directory",
                    path.display()
                ));
            }
        };
        for (kind, name, call) in calls(&file) {
            if name.is_none()
                && kind == "include"
                && call.list.len() == 1
                && let Some(l) = crate::rule::string_value(&call.list[0])
            {
                let l = Label::parse(&l).map_err(|e| {
                    format!(
                        "failed to parse include label {}: {e}",
                        orion_axl::go_quote::quote(&l, Default::default())
                    )
                })?;
                queue.insert(0, Path::new(&l.pkg).join(&l.name));
            }
            f(kind, name, call);
        }
    }
    Ok(())
}

/// The apparent names the `MODULE.bazel` files give repositories other than
/// the main one: each `bazel_dep`'s `repo_name`, else its `name`; each
/// `use_repo`'s string arguments and keyword names; and the `name` of every
/// other call but `module`, which covers each repository a `use_repo_rule`
/// rule defines.
fn module_repo_names(root: &Path) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for_each_module_call(root, |kind, name, call| match kind {
        "module" => {}
        "use_repo" => names.extend(call.list.iter().filter_map(|a| match a {
            starlark_cst::Expr::Assign(a) => a.lhs.as_ident().map(str::to_owned),
            a => crate::rule::string_value(a),
        })),
        "bazel_dep" => names.extend(
            call.kwarg("repo_name")
                .and_then(crate::rule::string_value)
                .filter(|r| !r.is_empty())
                .or(name),
        ),
        _ => names.extend(name),
    })?;
    Ok(names)
}

/// Module name to apparent repository name for each `bazel_dep` and the
/// `module` of `MODULE.bazel` and the files it `include`s.
pub fn apparent_names(root: &Path) -> Result<BTreeMap<String, String>, String> {
    let mut names = BTreeMap::new();
    for_each_module_call(root, |kind, name, call| {
        if kind != "module" && kind != "bazel_dep" {
            return;
        }
        let Some(name) = name.filter(|n| !n.is_empty()) else {
            return;
        };
        let repo_name = call
            .kwarg("repo_name")
            .and_then(crate::rule::string_value)
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| name.clone());
        names.insert(name, repo_name);
    })?;
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(key: &str, value: &str) -> Directive {
        Directive {
            key: key.into(),
            value: value.into(),
            prefix: crate::directive::Prefix::Gazelle,
        }
    }

    #[test]
    fn typed_values_follow_each_schema() {
        let specs = vec![
            (
                "s".to_owned(),
                DirectiveSpec {
                    ty: DirectiveType::String {
                        default: Some("x".into()),
                    },
                    gazelle_prefix: false,
                },
            ),
            (
                "l".to_owned(),
                DirectiveSpec {
                    ty: DirectiveType::List {
                        args: None,
                        repeated: false,
                    },
                    gazelle_prefix: false,
                },
            ),
            (
                "r".to_owned(),
                DirectiveSpec {
                    ty: DirectiveType::List {
                        args: Some(2),
                        repeated: true,
                    },
                    gazelle_prefix: false,
                },
            ),
            (
                "e".to_owned(),
                DirectiveSpec {
                    ty: DirectiveType::Enum {
                        values: vec!["a".into(), "b".into()],
                        default: None,
                    },
                    gazelle_prefix: false,
                },
            ),
            (
                "b".to_owned(),
                DirectiveSpec {
                    ty: DirectiveType::Bool {
                        default: true,
                        true_values: None,
                    },
                    gazelle_prefix: false,
                },
            ),
        ];
        let (root, errs) = typed_values(&specs, &[], &[]);
        assert!(errs.is_empty());
        assert_eq!(root[0].1, AttrValue::String("x".into()));
        assert_eq!(root[4].1, AttrValue::Bool(true));
        let (vals, errs) = typed_values(
            &specs,
            &root,
            &[
                d("s", "y"),
                d("l", "p q"),
                d("r", "a b"),
                d("r", "c d"),
                d("r", "e"),
                d("e", "z"),
                d("b", "false"),
            ],
        );
        let s = |v: &str| AttrValue::String(v.into());
        assert_eq!(vals[0].1, s("y"));
        assert_eq!(vals[1].1, AttrValue::List(vec![s("p"), s("q")]));
        assert_eq!(
            vals[2].1,
            AttrValue::List(vec![
                AttrValue::List(vec![s("a"), s("b")]),
                AttrValue::List(vec![s("c"), s("d")])
            ])
        );
        assert_eq!(vals[3].1, AttrValue::None);
        assert_eq!(vals[4].1, AttrValue::Bool(false));
        assert_eq!(errs.len(), 2, "{errs:?}");
    }

    fn spec(ty: DirectiveType) -> DirectiveSpec {
        DirectiveSpec {
            ty,
            gazelle_prefix: false,
        }
    }

    #[test]
    fn lines_ints_and_bools_with_true_values() {
        let s = |v: &str| AttrValue::String(v.into());
        let specs = vec![
            (
                "lines".to_owned(),
                spec(DirectiveType::Lines {
                    default: vec!["a b".into()],
                }),
            ),
            (
                "n".to_owned(),
                spec(DirectiveType::Int { default: Some(3) }),
            ),
            ("m".to_owned(), spec(DirectiveType::Int { default: None })),
            (
                "go_bool".to_owned(),
                spec(DirectiveType::Bool {
                    default: false,
                    true_values: None,
                }),
            ),
            (
                "old_bool".to_owned(),
                spec(DirectiveType::Bool {
                    default: true,
                    true_values: Some(vec!["true".into()]),
                }),
            ),
        ];
        let (root, errs) = typed_values(&specs, &[], &[]);
        assert!(errs.is_empty());
        assert_eq!(root[0].1, AttrValue::List(vec![s("a b")]));
        assert_eq!(root[1].1, AttrValue::Int(3));
        assert_eq!(root[2].1, AttrValue::None);
        assert_eq!(root[3].1, AttrValue::Bool(false));
        assert_eq!(root[4].1, AttrValue::Bool(true));

        let (vals, errs) = typed_values(
            &specs,
            &root,
            &[
                d("lines", "x  y"),
                d("lines", ""),
                d("n", "-42"),
                d("m", "4.5"),
                d("go_bool", "True"),
                d("old_bool", "True"),
            ],
        );
        assert_eq!(vals[0].1, AttrValue::List(vec![s("x  y"), s("")]));
        assert_eq!(vals[1].1, AttrValue::Int(-42));
        assert_eq!(vals[2].1, AttrValue::None);
        assert_eq!(vals[3].1, AttrValue::Bool(true));
        assert_eq!(vals[4].1, AttrValue::Bool(false));
        assert_eq!(
            errs,
            ["gazelle:m: \"4.5\" is not a base-10 integer that fits in 64 bits"]
        );

        let (below, errs) = typed_values(&specs, &vals, &[d("go_bool", "yes")]);
        assert_eq!(below[0].1, vals[0].1);
        assert_eq!(below[3].1, AttrValue::Bool(true));
        assert_eq!(errs, ["gazelle:go_bool: \"yes\" is not a boolean"]);
    }

    #[test]
    fn language_switches_take_enabled_disabled_true_or_false_and_name_the_dotted_key() {
        let on = d("lang", "enabled");
        let off = d("lang", "disabled");
        assert_eq!(language_switch("lang", false, &[]), (false, vec![]));
        assert_eq!(language_switch("lang", true, &[]), (true, vec![]));
        assert_eq!(language_switch("lang", false, &[&off]), (true, vec![]));
        assert_eq!(language_switch("lang", true, &[&off, &on]), (false, vec![]));
        for (value, disabled) in [
            ("ENABLED", false),
            ("True", false),
            ("true", false),
            ("Disabled", true),
            ("FALSE", true),
            ("false", true),
        ] {
            assert_eq!(
                language_switch("lang", !disabled, &[&d("lang", value)]),
                (disabled, vec![]),
                "{value}"
            );
        }

        let other = d("lang", "off");
        let (disabled, errs) = language_switch("lang", false, &[&other, &d("lang", "1")]);
        assert!(!disabled);
        assert_eq!(
            errs,
            [
                "gazelle:lang: \"off\" is none of enabled, disabled, true and false (aspect-gazelle turned the language off for any value but enabled)",
                "gazelle:lang: \"1\" is none of enabled, disabled, true and false (aspect-gazelle turned the language off for any value but enabled)"
            ]
        );
        assert!(language_switch("lang", true, &[&other]).0);

        let dotted = d("lang", ".opt false");
        let (disabled, errs) = language_switch("lang", false, &[&dotted]);
        assert!(!disabled);
        assert!(
            errs[0].starts_with("gazelle:lang.opt false: a directive key ends before"),
            "{errs:?}"
        );
        assert!(
            errs[0].contains("which aspect-gazelle read as `disabled`"),
            "{errs:?}"
        );
    }

    #[test]
    fn overrides_match_as_the_resolving_language_declares() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = root_config_for_tests(dir.path());
        let (errs, log) = configure_core(
            &mut c,
            "",
            &[
                d("resolve", "js app/a.js //lib:a"),
                d("resolve", "js orion app/a.js //lib:orion_a"),
                d("resolve", "js orion app/b.js //lib:b"),
                d("resolve", "js foo app/c.js //lib:c"),
                d("resolve", "js app/d.js //lib:d"),
                d("resolve_regexp", "js orion ^re/ //lib:re"),
            ],
            false,
            &BTreeMap::new(),
        );
        assert!(errs.is_empty() && log.is_empty(), "{errs:?} {log:?}");
        let find = |imp: &str, lang: &str, m: Resolution| {
            c.resolve.find("js", imp, lang, m).map(|l| l.to_string())
        };
        let ext = Resolution::Extension;
        let gazelle = Resolution::Gazelle;
        assert_eq!(
            find("app/a.js", "foo", ext).as_deref(),
            Some("//lib:orion_a"),
            "orion first"
        );
        assert_eq!(find("app/b.js", "foo", ext).as_deref(), Some("//lib:b"));
        assert_eq!(
            find("app/c.js", "foo", ext).as_deref(),
            Some("//lib:c"),
            "its own name"
        );
        assert_eq!(
            find("app/c.js", "bar", ext),
            None,
            "another language's name"
        );
        assert_eq!(
            find("app/d.js", "bar", ext).as_deref(),
            Some("//lib:d"),
            "three arguments"
        );
        assert_eq!(find("re/x.js", "bar", ext).as_deref(), Some("//lib:re"));
        assert_eq!(find("app/a.js", "js", gazelle).as_deref(), Some("//lib:a"));
        assert_eq!(find("app/b.js", "js", gazelle), None, "orion is not js");
        assert_eq!(
            find("app/d.js", "go", gazelle),
            None,
            "three arguments name js"
        );
        assert_eq!(find("re/x.js", "js", gazelle), None);
        assert_eq!(
            c.resolve.find("ts", "app/d.js", "bar", ext),
            None,
            "another import language"
        );
    }

    #[test]
    fn core_directives() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = root_config_for_tests(dir.path());
        let qualified = KindInfo {
            qualified_map_kind: true,
            ..KindInfo::default()
        };
        let kinds = BTreeMap::from([
            ("go_test".to_owned(), Arc::new(qualified)),
            ("go_library".to_owned(), Arc::new(KindInfo::default())),
        ]);
        let (errs, log) = configure_core(
            &mut c,
            "pkg",
            &[
                d("map_kind", "go_library my_library //:my.bzl"),
                d("map_kind", "go_test:unit my_test //:my.bzl"),
                d("map_kind", "go_library:unit my_unit //:my.bzl"),
                d("alias_kind", "my_macro go_library"),
                d("lang", "go,proto"),
                d("resolve", "go example.com/x :x"),
                d("resolve_regexp", "go ^example.com/(.*)$ //third_party/$1"),
            ],
            false,
            &kinds,
        );
        assert!(errs.is_empty() && log.is_empty(), "{errs:?} {log:?}");
        assert_eq!(c.kind_map["go_library"].kind_name, "my_library");
        assert_eq!(c.kind_map["go_library"].from_kind, "go_library");
        assert_eq!(c.kind_map["go_test:unit"].kind_name, "my_test");
        assert_eq!(c.kind_map["go_test:unit"].from_kind, "go_test");
        assert_eq!(c.kind_map["go_library:unit"].from_kind, "go_library:unit");
        assert_eq!(c.alias_map["my_macro"], "go_library");
        assert_eq!(c.langs, vec!["go", "proto"]);
        assert_eq!(
            c.resolve
                .find("go", "example.com/x", "go", Resolution::Gazelle)
                .unwrap()
                .to_string(),
            "//pkg:x"
        );
        assert_eq!(
            c.resolve
                .find("go", "example.com/y/z", "go", Resolution::Gazelle)
                .unwrap()
                .to_string(),
            "//third_party/y/z"
        );

        // A malformed common directive ends the directory's; v1 logs it.
        let bad = [
            d("map_kind", "a b"),
            d("alias_kind", "w go_test"),
            d("resolve", "fuzz!"),
        ];
        let map_kind =
            "expected three arguments (gazelle:map_kind from_kind to_kind load_file), got [a b]";
        let resolve = "could not parse directive: fuzz!\n\texpected gazelle:resolve source-language [import-language] import-string label";
        let mut v2 = c.clone();
        let (errs, log) = configure_core(&mut v2, "", &bad, false, &kinds);
        assert_eq!(errs, vec![map_kind, resolve]);
        assert!(log.is_empty());
        assert!(!v2.alias_map.contains_key("w"));
        let mut v1 = c.clone();
        let (errs, log) = configure_core(&mut v1, "", &bad, true, &kinds);
        assert!(errs.is_empty());
        assert_eq!(log, vec![map_kind, resolve]);
        assert!(!v1.alias_map.contains_key("w"));

        // A non-ASCII name is a label to Gazelle v2 and not to v1.
        let non_ascii = [d("resolve", "go example.com/n //pkg:n\u{e9}")];
        let mut v2 = c.clone();
        let (errs, _) = configure_core(&mut v2, "", &non_ascii, false, &kinds);
        assert!(errs.is_empty());
        assert_eq!(
            v2.resolve
                .find("go", "example.com/n", "go", Resolution::Gazelle)
                .unwrap()
                .to_string(),
            "//pkg:n\u{e9}"
        );
        let mut v1 = c.clone();
        let (_, log) = configure_core(&mut v1, "", &non_ascii, true, &kinds);
        assert_eq!(
            log,
            vec![
                "gazelle:resolve go example.com/n //pkg:n\u{e9}: label parse error: name has invalid characters: \"//pkg:n\u{e9}\""
            ]
        );

        // So is a `resolve_regexp` substitution's: v1 keeps the directive's
        // label for one that makes a non-ASCII name.
        let regexp = [d("resolve_regexp", "go ^example.com/(.*)$ //pkg:$1")];
        let resolved = |v1: bool| {
            let mut c = c.clone();
            let (errs, log) = configure_core(&mut c, "", &regexp, v1, &kinds);
            assert!(errs.is_empty() && log.is_empty(), "{errs:?} {log:?}");
            c.resolve
                .find("go", "example.com/n\u{e9}", "go", Resolution::Gazelle)
                .unwrap()
                .to_string()
        };
        assert_eq!(resolved(false), "//pkg:n\u{e9}");
        assert_eq!(resolved(true), "//pkg:$1");
    }

    #[test]
    fn go_getwd_takes_pwd_only_when_it_names_the_working_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().canonicalize().unwrap().join("real");
        let other = real.with_file_name("other");
        let link = real.with_file_name("lnk");
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let getwd = |pwd: &Path| go_getwd(Some(pwd.as_os_str()), &real);
        assert_eq!(getwd(&link), link);
        assert_eq!(getwd(&real), real);
        assert_eq!(getwd(&other), real);
        assert_eq!(getwd(Path::new("lnk")), real);
        assert_eq!(getwd(&real.with_file_name("missing")), real);
        assert_eq!(go_getwd(None, &real), real);
    }

    pub(crate) fn root_config_for_tests(root: &Path) -> Config {
        Config {
            repo_root: root.to_path_buf(),
            repo_name: String::new(),
            valid_build_file_names: vec!["BUILD.bazel".into(), "BUILD".into()],
            should_fix: false,
            strict: false,
            index_libraries: true,
            index_lazy: true,
            kind_map: BTreeMap::new(),
            alias_map: BTreeMap::new(),
            langs: Vec::new(),
            apparent_names: Arc::default(),
            main_repo_names: Arc::default(),
            walk: Arc::new(WalkConfig::root(
                root,
                &[],
                &["BUILD.bazel".into()],
                false,
                &mut Vec::new(),
            )),
            resolve: Arc::default(),
            lang: Vec::new(),
            globs: GlobMode::User,
        }
    }

    #[test]
    fn module_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("MODULE.bazel"),
            "module(name = \"main\")\nbazel_dep(name = \"rules_go\", version = \"1\", repo_name = \"io_bazel_rules_go\")\nbazel_dep(name = \"gazelle\", version = \"1\")\ninclude(\"//deps:more.MODULE.bazel\")\n",
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("deps")).unwrap();
        std::fs::write(
            dir.path().join("deps/more.MODULE.bazel"),
            "bazel_dep(name = \"rules_x\", version = \"1\", repo_name = \"x\")\n",
        )
        .unwrap();
        assert_eq!(repo_name(dir.path()).unwrap(), "main");
        let names = apparent_names(dir.path()).unwrap();
        assert_eq!(names["rules_go"], "io_bazel_rules_go");
        assert_eq!(names["gazelle"], "gazelle");
        assert_eq!(names["main"], "main");
        assert_eq!(names["rules_x"], "x");
        assert_eq!(main_repo_names(dir.path()).unwrap(), ["main"]);
    }

    #[test]
    fn main_repo_names_follow_bazel() {
        let dir = tempfile::tempdir().unwrap();
        let names = |module: Option<&str>, workspace: Option<&str>| {
            for (f, text) in [("MODULE.bazel", module), ("WORKSPACE", workspace)] {
                let path = dir.path().join(f);
                match text {
                    Some(t) => std::fs::write(&path, t).unwrap(),
                    None => {
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
            main_repo_names(dir.path()).unwrap()
        };
        let ws = Some("workspace(name = \"com_google_googleapis\")\n");
        assert_eq!(names(None, ws), ["com_google_googleapis"]);
        assert_eq!(names(None, None), Vec::<String>::new());
        assert_eq!(names(Some(""), ws), ["com_google_googleapis"]);
        assert_eq!(
            names(
                Some(
                    "module(name = \"probe\", repo_name = \"p\")\nbazel_dep(name = \"y\", repo_name = \"probe\")\n"
                ),
                ws
            ),
            ["p", "com_google_googleapis"]
        );
        assert_eq!(
            names(Some("module(name = \"probe\")\n"), ws),
            ["probe", "com_google_googleapis"]
        );
        assert_eq!(
            names(Some("module(name = \"com_google_googleapis\")\n"), ws),
            ["com_google_googleapis"]
        );
        assert_eq!(
            names(Some("module(name = \"probe\", repo_name = \"\")\n"), None),
            ["probe"]
        );
        assert_eq!(names(Some("module()\n"), ws), ["com_google_googleapis"]);
        assert_eq!(
            names(Some("bazel_dep(name = \"y\")\n"), ws),
            ["com_google_googleapis"]
        );
        for taken in [
            "bazel_dep(name = \"y\", repo_name = \"com_google_googleapis\")\n",
            "bazel_dep(name = \"com_google_googleapis\")\n",
            "use_repo(ext, \"com_google_googleapis\")\n",
            "use_repo(ext, com_google_googleapis = \"x\")\n",
            "r = use_repo_rule(\"//:r.bzl\", \"r\")\nr(name = \"com_google_googleapis\")\n",
            "include(\"//deps:more.MODULE.bazel\")\n",
        ] {
            std::fs::create_dir_all(dir.path().join("deps")).unwrap();
            std::fs::write(
                dir.path().join("deps/more.MODULE.bazel"),
                "bazel_dep(name = \"com_google_googleapis\")\n",
            )
            .unwrap();
            assert_eq!(
                names(Some(&format!("module(name = \"probe\")\n{taken}")), ws),
                ["probe"],
                "{taken}"
            );
        }
        assert_eq!(
            names(
                Some("module(name = \"probe\")\nuse_repo(ext, x = \"com_google_googleapis\")\n"),
                ws
            ),
            ["probe", "com_google_googleapis"]
        );
        std::fs::remove_file(dir.path().join("WORKSPACE")).unwrap();
        std::fs::write(
            dir.path().join("WORKSPACE.bazel"),
            "workspace(name = \"foo\")\n",
        )
        .unwrap();
        assert_eq!(main_repo_names(dir.path()).unwrap(), ["probe", "foo"]);
    }

    #[test]
    fn main_repo_names_take_workspace_bzlmod_over_the_workspace_file() {
        let dir = tempfile::tempdir().unwrap();
        let names = |files: &[(&str, &str)]| {
            for f in [
                "MODULE.bazel",
                "WORKSPACE",
                "WORKSPACE.bazel",
                "WORKSPACE.bzlmod",
            ] {
                let _ = std::fs::remove_file(dir.path().join(f));
            }
            for (f, text) in files {
                std::fs::write(dir.path().join(f), text).unwrap();
            }
            main_repo_names(dir.path()).unwrap()
        };
        let foo = ("WORKSPACE", "workspace(name = \"foo\")\n");
        let baz = ("WORKSPACE.bzlmod", "workspace(name = \"baz\")\n");
        assert_eq!(names(&[("MODULE.bazel", ""), foo]), ["foo"]);
        assert_eq!(
            names(&[("MODULE.bazel", ""), foo, ("WORKSPACE.bzlmod", "")]),
            Vec::<String>::new()
        );
        assert_eq!(names(&[("MODULE.bazel", ""), foo, baz]), ["baz"]);
        assert_eq!(names(&[foo, baz]), ["baz"]);
        assert_eq!(names(&[baz]), ["baz"]);
        assert_eq!(
            names(&[foo, ("WORKSPACE.bazel", "workspace(name = \"bar\")\n"), baz]),
            ["baz"]
        );
        assert_eq!(
            names(&[("MODULE.bazel", "module(name = \"probe\")\n"), foo, baz]),
            ["probe", "baz"]
        );
        assert_eq!(repo_name(dir.path()).unwrap(), "probe");
        names(&[foo, baz]);
        assert_eq!(repo_name(dir.path()).unwrap(), "foo");
    }

    #[test]
    fn the_root_build_file_pins_a_builtin_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let names = vec!["BUILD.bazel".to_owned(), "BUILD".to_owned()];
        let default = bazel_starlark::profiles::default_profile();
        let pin = |text: &str| {
            std::fs::write(root.join("BUILD"), text).unwrap();
            pinned_profile(root, &names, &default).map(|p| p.name.clone())
        };
        assert_eq!(pin(""), Ok(default.name.clone()));
        assert_eq!(
            pin(
                "# aspect:format_profile buildtools_eaa4d125b423\n# aspect:format_profile buildtools_2eb4fccefb52\n"
            ),
            Ok("buildtools_2eb4fccefb52".to_owned())
        );
        assert_eq!(
            pin("# gazelle:format_profile buildtools_2eb4fccefb52\n"),
            Ok(default.name.clone())
        );
        assert!(
            pin("# aspect:format_profile nope\n")
                .unwrap_err()
                .contains("\"nope\" is not a builtin formatting profile")
        );
        assert_eq!(pin("x = (\n"), Ok(default.name.clone()));
    }

    #[test]
    fn the_root_build_file_switches_glob_ownership() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let names = vec!["BUILD.bazel".to_owned(), "BUILD".to_owned()];
        let default = bazel_starlark::profiles::default_profile();
        let switched = |text: &str| {
            std::fs::write(root.join("BUILD"), text).unwrap();
            root_globs(root, &names, &default)
        };
        assert!(!switched(""));
        assert!(switched("# aspect:glob_ownership generator\n"));
        assert!(!switched("# gazelle:glob_ownership generator\n"));
        assert!(!switched("# aspect:glob_ownership user\n"));
        assert!(!switched("# aspect:glob_ownership generator\nx = (\n"));
        std::fs::write(root.join("BUILD.bazel"), "").unwrap();
        assert!(
            !switched("# aspect:glob_ownership generator\n"),
            "BUILD.bazel is the root BUILD file"
        );
    }

    #[test]
    fn glob_ownership_is_a_root_directive_of_one_value() {
        let directive = |value: &str| Directive {
            key: GLOB_OWNERSHIP.to_owned(),
            value: value.to_owned(),
            prefix: crate::directive::Prefix::Aspect,
        };
        let errs = |rel: &str, value: &str| {
            let mut c = root_config_for_tests(Path::new("/r"));
            configure_core(&mut c, rel, &[directive(value)], false, &BTreeMap::new()).0
        };
        assert!(errs("", "generator").is_empty());
        assert_eq!(
            errs("", "user"),
            ["glob_ownership \"user\": the only value is generator"]
        );
        assert_eq!(
            errs("a", "generator"),
            [
                "a: the glob_ownership directive applies to the whole repository; set it in the root BUILD file"
            ]
        );
    }
}
