//! What a repository's Gazelle target runs, and the one-time migration of it
//! to `aspect generate`'s configuration.
//!
//! Orion reads its configuration from directives, never from a `gazelle`
//! rule. A repository that passes Gazelle arguments through its rule (`args`,
//! `extra_args`, `prefix`, `external`, `build_tags`, `command`) or picks its
//! languages with a `gazelle_binary` moves them once, with [`migrate`]:
//!
//! - [`find_rule`] reads the target's rule from its package's BUILD file,
//!   following a local native `alias`; [`migrate`] takes a `gazelle` or
//!   `gazelle_test` rule of bazel-gazelle, or an `aspect_gazelle` macro of
//!   aspect-gazelle (whose `<name>.check` sibling, which `with_check = True`
//!   makes, is the same rule in diff mode) or the `aspect_gazelle_runner` it
//!   creates, each known by the file it is loaded from. Only literal
//!   attribute values are read, and the `DEFAULT_LANGUAGES` of bazel-gazelle
//!   or aspect-gazelle where it is the default; [`GazelleRule::opaque`] names
//!   the rest, and [`migrate`] reports each it would read as having no
//!   equivalent rather than read it as its default.
//! - [`languages`] are the Orion languages it runs: an `aspect_gazelle` rule's
//!   `languages`, an `ENABLE_LANGUAGES` entry in the rule's `env` for a
//!   binary that reads it (aspect-gazelle's runner, which its `gazelle`
//!   attribute may name too, or one setup cannot tell), or the `languages`
//!   of the `gazelle_binary` of this repository its `gazelle` attribute
//!   names (bazel-gazelle's `DEFAULT_LANGUAGES` when it names none), and
//!   [`Migration::extension_files`] the aspect-gazelle orion extension files
//!   it runs, which the languages ported in place replace.
//! - [`runner_args`] are its arguments as bazel-gazelle's runner script
//!   builds them.
//! - [`FLAGS`] says what each Gazelle flag is in Orion: a run option, the root
//!   value of a directive, or nothing Orion has, and [`ROOT_DIRECTIVES`]
//!   whether a root directive of that key replaces the flag's value or adds
//!   to it. [`GAZELLE_ONLY_FLAGS`] are the Gazelle flags `FLAGS` leaves out,
//!   which `aspect generate` has no equivalent for, as it has none for some
//!   of `FLAGS`; such a flag set to Gazelle's default
//!   ([`NO_EQUIVALENT_DEFAULTS`]) does nothing.
//!
//! [`migrate`] turns the arguments into `# aspect:` directives for the root
//! BUILD file, the `aspect generate` flags that stay on the command line,
//! what has no equivalent (among it a rule that runs a generator's default
//! languages, unless the root `MODULE.bazel` takes a release whose defaults
//! setup knows; see [`defaults_problem`]), and notes where `aspect generate`
//! behaves otherwise than the target's generator; [`root_build_file`] is the
//! root BUILD file the target reads, [`not_overridden_by_root`] leaves out the
//! directives it already sets a value of that wins, [`missing_directives`]
//! are those of the rest it lacks, which [`with_directives`] adds,
//! [`with_language_order`] writes the run order into the root
//! `MODULE.aspect`, [`with_call_appended`] adds a call at its end, each
//! of the three ending the lines it adds as the file's lines end
//! ([`line_ending`]), and
//! [`with_auto_use_generate_languages`] sets
//! `auto_use_generate_languages` on a dependency it declares. The parity
//! harness derives its reference invocations from the same reading.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use starlark_cst::{CallExpr, Expr};

use crate::config::parse_bool;
use crate::label::Label;

/// How a Gazelle flag takes its value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arity {
    /// A boolean: alone it means true; a value needs `=`.
    Bool,
    /// A value, after `=` or as the next argument.
    Value,
}

/// What a Gazelle flag is in Orion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flag {
    /// A flag of Gazelle's `fix` and `update` commands, a run option.
    Core,
    /// A language's flag that sets the root value of directive `directive`;
    /// a flag that may repeat joins its values with `join`.
    Directive {
        directive: &'static str,
        join: Option<&'static str>,
    },
    /// A flag of a reference language or host Orion has nothing for.
    Foreign,
}

/// Every Gazelle flag Orion knows: its name, how it takes its value, and
/// what it is. Most language flags set the directive of the same name; Go's
/// `-go_proto_compiler` and `-go_grpc_compiler` repeat into the
/// comma-separated `go_proto_compilers` and `go_grpc_compilers`.
pub const FLAGS: &[(&str, Arity, Flag)] = &[
    ("repo_root", Arity::Value, Flag::Core),
    ("index", Arity::Bool, Flag::Core),
    ("strict", Arity::Bool, Flag::Core),
    ("lang", Arity::Value, Flag::Core),
    ("bzlmod", Arity::Bool, Flag::Core),
    ("mode", Arity::Value, Flag::Core),
    ("fix", Arity::Bool, Flag::Core),
    ("r", Arity::Bool, Flag::Core),
    ("patch", Arity::Value, Flag::Core),
    ("print0", Arity::Bool, Flag::Core),
    ("cpuprofile", Arity::Value, Flag::Core),
    ("memprofile", Arity::Value, Flag::Core),
    ("known_import", Arity::Value, Flag::Core),
    ("repo_config", Arity::Value, Flag::Core),
    ("remove_noop_keep_comments", Arity::Bool, Flag::Core),
    ("exclude", Arity::Value, Flag::Core),
    ("build_file_name", Arity::Value, Flag::Core),
    ("proto", Arity::Value, directive("proto")),
    ("proto_group", Arity::Value, directive("proto_group")),
    (
        "proto_import_prefix",
        Arity::Value,
        directive("proto_import_prefix"),
    ),
    ("build_tags", Arity::Value, directive("build_tags")),
    ("go_prefix", Arity::Value, directive("go_prefix")),
    ("external", Arity::Value, directive("external")),
    (
        "go_naming_convention",
        Arity::Value,
        directive("go_naming_convention"),
    ),
    (
        "go_naming_convention_external",
        Arity::Value,
        directive("go_naming_convention_external"),
    ),
    (
        "go_proto_compiler",
        Arity::Value,
        Flag::Directive {
            directive: "go_proto_compilers",
            join: Some(","),
        },
    ),
    (
        "go_grpc_compiler",
        Arity::Value,
        Flag::Directive {
            directive: "go_grpc_compilers",
            join: Some(","),
        },
    ),
    (
        "go_repository_mode",
        Arity::Bool,
        directive("go_repository_mode"),
    ),
    (
        "go_repository_module_mode",
        Arity::Bool,
        directive("go_repository_module_mode"),
    ),
    // From v0.55.0 and v2.0.0-beta.3 on: the file where Go writes the
    // imports and visibility prefixes it consulted, for go_repository.
    ("go_repository_config_inputs", Arity::Value, Flag::Foreign),
    ("custom-load", Arity::Value, Flag::Foreign),
    ("gitignore", Arity::Bool, Flag::Core),
];

/// The flags of Gazelle's `fix` and `update` commands, in v0.54.0 and the
/// pinned reference v2.0.0-beta.3, that `aspect generate` has no equivalent
/// for, each with how it takes its value, so [`migrate`] can tell them from
/// flags Gazelle does not define: `-h` and `-help` are Go's flag package's,
/// which prints the usage for them. They are not in [`FLAGS`], so the
/// parity harness rejects them as Orion does.
pub const GAZELLE_ONLY_FLAGS: &[(&str, Arity)] = &[
    ("experimental_read_build_files_dir", Arity::Value),
    ("experimental_write_build_files_dir", Arity::Value),
    ("version", Arity::Bool),
    ("h", Arity::Bool),
    ("help", Arity::Bool),
];

/// Gazelle's default value of each flag `aspect generate` has no equivalent
/// for that has one, the same in v0.54.0 and v2.0.0-beta.3. Set to it, the
/// flag does nothing in Gazelle, so [`migrate`] leaves it out, but for a
/// `-repo_config=` after one the runner passes (see [`runner_repo_config`]).
/// None of `-known_import`, which adds a value each time, `-h` and `-help`,
/// for which Go's flag package prints the usage whatever their value, has
/// one.
const NO_EQUIVALENT_DEFAULTS: &[(&str, &str)] = &[
    ("repo_root", ""),
    ("repo_config", ""),
    ("patch", ""),
    ("print0", "false"),
    ("remove_noop_keep_comments", "false"),
    ("version", "false"),
    ("experimental_read_build_files_dir", ""),
    ("experimental_write_build_files_dir", ""),
];

/// Whether `value` of the flag `name`, which takes it as `arity` says, is
/// Gazelle's default (see [`NO_EQUIVALENT_DEFAULTS`]): a boolean of the same
/// truth, or else the same string. A boolean's value is one of
/// [`parse_bool`]'s, which [`translate`] checks first.
fn is_default(name: &str, arity: Arity, value: &str) -> bool {
    NO_EQUIVALENT_DEFAULTS
        .iter()
        .find(|(n, _)| *n == name)
        .is_some_and(|(_, default)| match arity {
            Arity::Bool => parse_bool(value) == parse_bool(default),
            Arity::Value => value == *default,
        })
}

const fn directive(name: &'static str) -> Flag {
    Flag::Directive {
        directive: name,
        join: None,
    }
}

/// What a directive the root BUILD file already has does to the value a
/// Gazelle flag gives the same key. Gazelle sets each key's root value from
/// the flags first, then applies the root BUILD file's directives in file
/// order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RootDirective {
    /// The key holds one value, and the root directive's replaces the
    /// flag's. When `accepts` lists the values the key takes, Gazelle logs
    /// a directive with another and keeps the flag's value.
    Replaces {
        accepts: Option<&'static [&'static str]>,
    },
    /// The root directive's values add to the flag's.
    AddsUp,
    /// No Gazelle directive matches the flag: the key is an Orion directive
    /// of one value, read at the root under `# aspect:` only, the last
    /// line's (see [`crate::config::typed_values`]).
    AspectOnly,
}

const REPLACES: RootDirective = RootDirective::Replaces { accepts: None };

/// Gazelle's proto modes, `ModeFromString` of `language/proto/config.go`.
const PROTO_MODES: &[&str] = &[
    "default",
    "disable",
    "disable_global",
    "legacy",
    "package",
    "file",
];

/// Gazelle's Go naming conventions, `namingConventionFromString` of
/// `language/go/config.go`, where the empty value resets the key to be
/// detected again.
const NAMING_CONVENTIONS: &[&str] = &["", "go_default_library", "import", "import_alias"];

/// How a root directive meets the rule's value, for each key [`migrate`]
/// writes a root directive of (see [`FLAGS`]), as the `Configure` methods
/// of bazel-gazelle's configurers apply the directives, the same in v0.54.0
/// and the pinned reference v2.0.0-beta.3 (the file of each is named
/// below). A root `prefix` directive does not count for `go_prefix`: it
/// replaces the prefix `-go_prefix` sets, in Gazelle and Orion alike, but
/// the flag's prefix still picks the repositories under the main module
/// (`CheckFlags`), so `go_prefix` is written beside it.
pub const ROOT_DIRECTIVES: &[(&str, RootDirective)] = &[
    // v2/config/config.go: `c.Langs = strings.Split(d.Value, ",")`.
    ("lang", REPLACES),
    // v2/walk/config.go, configureForWalk: `wc.validBuildFileNames = ...`,
    // `wc.addExcludes(excludes)`.
    ("build_file_name", REPLACES),
    ("exclude", RootDirective::AddsUp),
    // language/proto/config.go: each sets one field of the ProtoConfig.
    (
        "proto",
        RootDirective::Replaces {
            accepts: Some(PROTO_MODES),
        },
    ),
    ("proto_group", REPLACES),
    ("proto_import_prefix", REPLACES),
    // language/go/config.go: `setBuildTags` adds to `genericTags`; the
    // naming conventions and compilers replace their field.
    ("build_tags", RootDirective::AddsUp),
    (
        "go_naming_convention",
        RootDirective::Replaces {
            accepts: Some(NAMING_CONVENTIONS),
        },
    ),
    (
        "go_naming_convention_external",
        RootDirective::Replaces {
            accepts: Some(NAMING_CONVENTIONS),
        },
    ),
    ("go_proto_compilers", REPLACES),
    ("go_grpc_compilers", REPLACES),
    // orion/extensions/go/go.axl: `-go_prefix`, `-external`,
    // `-go_repository_mode` and `-go_repository_module_mode`.
    ("go_prefix", RootDirective::AspectOnly),
    ("external", RootDirective::AspectOnly),
    ("go_repository_mode", RootDirective::AspectOnly),
    ("go_repository_module_mode", RootDirective::AspectOnly),
];

/// How a root directive of `key` meets the rule's value for it (see
/// [`ROOT_DIRECTIVES`]), or None for a key setup does not know.
pub fn root_directive(key: &str) -> Option<RootDirective> {
    ROOT_DIRECTIVES
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, r)| *r)
}

/// The flag `name`: how it takes its value and what it is.
pub fn flag(name: &str) -> Option<(Arity, Flag)> {
    FLAGS
        .iter()
        .find(|(n, ..)| *n == name)
        .map(|(_, a, f)| (*a, *f))
}

/// The commands bazel-gazelle's runner recognizes as a first argument.
pub const COMMANDS: &[&str] = &["fix", "update", "help", "update-repos"];

/// The names bazel-gazelle's module and its WORKSPACE setup give its
/// repository.
const GAZELLE_REPOS: [&str; 2] = ["gazelle", "bazel_gazelle"];

/// The files that define bazel-gazelle's `gazelle`, `gazelle_test` and
/// `DEFAULT_LANGUAGES`, and export its `gazelle_binary`, by the names of
/// [`GAZELLE_REPOS`].
const GAZELLE_DEF: [&str; 2] = ["@gazelle//:def.bzl", "@bazel_gazelle//:def.bzl"];

/// The files that define aspect-gazelle's `aspect_gazelle` macro and its
/// `DEFAULT_LANGUAGES`: the prebuilt module's, and the runner module's it is
/// generated from.
const ASPECT_GAZELLE_DEF: [&str; 2] = [PREBUILT_DEF, RUNNER_DEF];

/// The file of aspect-gazelle's prebuilt module that defines its
/// `aspect_gazelle` macro.
const PREBUILT_DEF: &str = "@aspect_gazelle_prebuilt//:def.bzl";

/// The file of aspect-gazelle's source runner module that defines its
/// `aspect_gazelle` macro, whose rule never loads its `extensions`: it
/// passes the `$(rootpath ...)` it sets `ORION_EXTENSIONS` to on to the
/// runner unexpanded, which the prebuilt module expands.
const RUNNER_DEF: &str = "@aspect_gazelle_runner//:def.bzl";

/// The file that defines the prebuilt module's `aspect_gazelle_runner`, the
/// one that expands `$(...)` in its `env`.
const PREBUILT_RULES: &str = "@aspect_gazelle_prebuilt//:rules.bzl";

/// The files that define the `aspect_gazelle_runner` rule an `aspect_gazelle`
/// macro creates.
const ASPECT_GAZELLE_RULES: [&str; 2] = [PREBUILT_RULES, "@aspect_gazelle_runner//:rules.bzl"];

/// The kinds of rule [`migrate`] reads, each with the files that define it.
const GAZELLE_RULES: [(&str, &[&str]); 4] = [
    ("gazelle", &GAZELLE_DEF),
    ("gazelle_test", &GAZELLE_DEF),
    ("aspect_gazelle", &ASPECT_GAZELLE_DEF),
    ("aspect_gazelle_runner", &ASPECT_GAZELLE_RULES),
];

/// A rule's attribute values, as far as they are literal. An attribute set
/// to `None` is not set, as Bazel reads it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GazelleRule {
    /// The rule's kind: the symbol its BUILD file loads, under whatever name
    /// it binds it to, or the name it calls when it loads none.
    pub kind: String,
    /// The file the BUILD file loads the kind from, as its `load` writes it.
    pub loaded_from: Option<String>,
    pub strings: BTreeMap<String, String>,
    pub lists: BTreeMap<String, Vec<String>>,
    /// The literal entries of each dict.
    pub dicts: BTreeMap<String, BTreeMap<String, String>>,
    /// What is not literal: the name of an attribute, `<dict> <key>` for a
    /// dict entry with a literal key, the dict's name for one without, or
    /// [`UNNAMED`] for arguments not passed by keyword.
    pub opaque: BTreeSet<String>,
    /// The file, as its `load` writes it, of the `DEFAULT_LANGUAGES` that the
    /// rule's literal `languages` names, which setup reads as the list it
    /// knows (see [`literal_rule`]).
    pub default_languages_from: Option<String>,
}

/// The [`GazelleRule::opaque`] entry for arguments not passed by keyword,
/// such as `**kwargs`, which may set any attribute.
pub const UNNAMED: &str = "*";

/// `//pkg:name`, a target of the repository at `root`, as its package and
/// name; `//pkg` names `pkg`'s last segment. The repository may be written
/// as Bazel reads it on the command line: `@//`, `@@//`, or `@<name>//`
/// with a name `MODULE.bazel` gives the main repository (see
/// [`in_main_repo`]). Fails for a relative label, one of another
/// repository, and, for one with a repository name, when `MODULE.bazel`
/// cannot be read or does not parse.
pub fn split_label(root: &Path, label: &str) -> Result<(String, String)> {
    let refused = || {
        anyhow::anyhow!(
            "target {label:?} is no absolute label of this repository: write it as //<package>:<name>"
        )
    };
    let l = Label::parse_unchecked(label).map_err(|_| refused())?;
    if l.relative || !in_main_repo(root, &l, &mut None)? {
        return Err(refused());
    }
    Ok((l.pkg, l.name))
}

/// The BUILD file of package `pkg`, by path from the root and parsed, or None
/// when it has none. Fails, naming the file, when it cannot be read (such as
/// one that is not UTF-8) or does not parse.
fn read_package(root: &Path, pkg: &str) -> Result<Option<(String, bazel_starlark::BazelFile)>> {
    for name in ["BUILD.bazel", "BUILD"] {
        let rel = if pkg.is_empty() {
            name.to_owned()
        } else {
            format!("{pkg}/{name}")
        };
        let path = root.join(&rel);
        if path.is_file() {
            let text = fs::read_to_string(&path)
                .map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
            let f =
                bazel_starlark::parse(&rel, &text).map_err(|e| anyhow::anyhow!("{rel}: {e}"))?;
            return Ok(Some((rel, f)));
        }
    }
    Ok(None)
}

/// The rule named `name` in package `pkg` of the repository at `root`,
/// following local aliases, or the `aspect_gazelle` macro whose `.check`
/// sibling `name` is, which it makes when its `with_check` is `True`. An
/// `aspect_gazelle` macro without a `name` is named `gazelle`, its default;
/// a rule whose `name` is not literal is none. Fails when the package's
/// BUILD file, or the `MODULE.bazel` that names this repository, cannot be
/// read or does not parse, when no rule has the name, when an alias's
/// `actual` or a macro's `with_check` is not written out literally (or
/// arguments not passed by keyword may set the latter), and when an alias
/// leads out of the package or back to itself.
pub fn find_rule(root: &Path, pkg: &str, name: &str) -> Result<GazelleRule> {
    let Some((rel, f)) = read_package(root, pkg)? else {
        bail!("package //{pkg} has no BUILD file");
    };
    let loads = Loads::of(&f.file);
    let mut main_names = None;
    let mut name = name.to_owned();
    let mut seen = Vec::new();
    while let Some(call) = named_call(&f.file, &loads, &name) {
        let rule = literal_rule(call, &loads);
        if !is_native(&rule, "alias") {
            return Ok(rule);
        }
        let Some(actual) = rule.strings.get("actual") else {
            bail!(
                "{rel}: {name} is an alias whose actual is not written out literally, so setup cannot tell which rule it names; name that rule itself"
            );
        };
        let l = Label::parse_unchecked(actual)
            .map_err(|e| anyhow::anyhow!("{rel}: {name}: {e}"))?
            .abs("", pkg);
        if l.pkg != pkg || !in_main_repo(root, &l, &mut main_names)? {
            bail!(
                "{rel}: {name} is an alias of {actual}, outside the package, which setup does not follow; name {actual} itself"
            );
        }
        if seen.contains(&l.name) {
            bail!("{rel}: {name} is an alias that leads back to itself");
        }
        seen.push(std::mem::replace(&mut name, l.name));
    }
    if let Some(base) = name.strip_suffix(".check")
        && let Some(call) = named_call(&f.file, &loads, base)
        && is_kind(
            &kind_of(call, &loads),
            "aspect_gazelle",
            &ASPECT_GAZELLE_DEF,
        )
    {
        match call.kwarg("with_check") {
            Some(Expr::Ident(i)) if i.name == "True" => return Ok(literal_rule(call, &loads)),
            Some(Expr::Ident(i)) if i.name == "False" || i.name == "None" => {}
            None if !literal_rule(call, &loads).opaque.contains(UNNAMED) => {}
            None => bail!(
                "{rel}: arguments of {base} not passed by keyword may set its with_check, so setup cannot tell whether {name} exists; pass with_check by keyword, written out"
            ),
            Some(_) => bail!(
                "{rel}: with_check of {base} is not written out literally, so setup cannot tell whether {name} exists; write it out"
            ),
        }
    }
    bail!("{rel}: no rule named {name:?}")
}

/// The top-level call of `file` that makes the rule named `name`: the one
/// whose `name` is written `name`, or, for `gazelle`, an `aspect_gazelle`
/// macro without a `name`, which is its default. `loads` are the file's.
fn named_call<'a>(file: &'a starlark_cst::File, loads: &Loads, name: &str) -> Option<&'a CallExpr> {
    file.calls().find(|c| match c.kwarg("name") {
        Some(given) => given.as_str() == Some(name),
        None => {
            name == "gazelle" && is_kind(&kind_of(c, loads), "aspect_gazelle", &ASPECT_GAZELLE_DEF)
        }
    })
}

/// The names a BUILD file binds with `load`, each with the file it loads
/// from and the symbol it loads there.
struct Loads<'a>(Vec<(&'a str, &'a str, &'a str)>);

impl<'a> Loads<'a> {
    fn of(file: &'a starlark_cst::File) -> Self {
        let mut names = Vec::new();
        for s in &file.stmts {
            let Expr::Load(l) = s else { continue };
            let Ok(module) = std::str::from_utf8(&l.module.value) else {
                continue;
            };
            for (from, to) in l.from.iter().zip(&l.to) {
                if let (Some(symbol), Some(name)) = (from.as_str(), to.as_str()) {
                    names.push((name, module, symbol));
                }
            }
        }
        Loads(names)
    }

    /// The file `name` is loaded from and the symbol it is there.
    fn get(&self, name: &str) -> Option<(&'a str, &'a str)> {
        self.0
            .iter()
            .find(|(n, ..)| *n == name)
            .map(|(_, m, s)| (*m, *s))
    }

    /// The name `symbol` of one of the files `modules` is loaded under.
    fn name_of(&self, modules: &[&str], symbol: &str) -> Option<&'a str> {
        self.0
            .iter()
            .find(|(_, m, s)| modules.contains(m) && *s == symbol)
            .map(|(n, ..)| *n)
    }
}

/// The kind of `rule` after its article, with the file it is loaded from,
/// such as `an aspect_gazelle loaded from //tools:defs.bzl`.
fn described_kind(rule: &GazelleRule) -> String {
    let article = if rule.kind.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    };
    match &rule.loaded_from {
        Some(m) => format!("{article} {} loaded from {m}", rule.kind),
        None => format!("{article} {}", rule.kind),
    }
}

/// Whether `rule` is a `kind` of one of the files `defs`, or a `kind` its
/// BUILD file does not load.
fn is_kind(rule: &GazelleRule, kind: &str, defs: &[&str]) -> bool {
    rule.kind == kind
        && rule
            .loaded_from
            .as_deref()
            .is_none_or(|m| defs.contains(&m))
}

/// Whether `rule` is bazel-gazelle's `gazelle_binary`: loaded from any file
/// of its repository, under either of [`GAZELLE_REPOS`], such as its
/// `def.bzl` or the `internal/gazelle_binary.bzl` that defines it, or not
/// loaded.
fn is_gazelle_binary(rule: &GazelleRule) -> bool {
    rule.kind == "gazelle_binary"
        && rule
            .loaded_from
            .as_deref()
            .is_none_or(|m| Label::parse_unchecked(m).is_ok_and(|l| of_gazelle(&l)))
}

/// Whether the label `l` is of bazel-gazelle's repository, by an apparent
/// name of [`GAZELLE_REPOS`].
fn of_gazelle(l: &Label) -> bool {
    !l.canonical && GAZELLE_REPOS.contains(&l.repo.as_str())
}

/// Whether `rule` is Bazel's native rule `kind`, which a BUILD file calls
/// without loading it, rather than a macro of that name it loads.
fn is_native(rule: &GazelleRule, kind: &str) -> bool {
    rule.kind == kind && rule.loaded_from.is_none()
}

/// The kind of the rule `call` and the file it is loaded from (see
/// [`GazelleRule::kind`]), with the loads of its BUILD file `loads`, and no
/// attributes.
fn kind_of(call: &CallExpr, loads: &Loads) -> GazelleRule {
    let called = call.function_name().unwrap_or_default();
    match loads.get(&called) {
        Some((module, symbol)) => GazelleRule {
            kind: symbol.to_owned(),
            loaded_from: Some(module.to_owned()),
            ..GazelleRule::default()
        },
        None => GazelleRule {
            kind: called,
            ..GazelleRule::default()
        },
    }
}

/// The literal attributes of the rule `call`, and the names of the rest (see
/// [`GazelleRule`]), with the loads of its BUILD file `loads`. A
/// `DEFAULT_LANGUAGES` its file loads is read as that list in the
/// `languages` of the rule it is the default of: bazel-gazelle's in a
/// `gazelle_binary`, aspect-gazelle's in an `aspect_gazelle` macro.
fn literal_rule(call: &CallExpr, loads: &Loads) -> GazelleRule {
    let mut rule = kind_of(call, loads);
    let defaults: Option<(&[&str], &[&str])> = if is_gazelle_binary(&rule) {
        Some((&GAZELLE_DEF, &DEFAULT_LANGUAGES))
    } else if is_kind(&rule, "aspect_gazelle", &ASPECT_GAZELLE_DEF) {
        Some((&ASPECT_GAZELLE_DEF, &ASPECT_DEFAULT_LANGUAGES))
    } else {
        None
    };
    for arg in &call.list {
        let (Some(key), Expr::Assign(a)) = (arg.kwarg_name(), arg) else {
            rule.opaque.insert(UNNAMED.to_owned());
            continue;
        };
        if matches!(&a.rhs, Expr::Ident(i) if i.name == "None") {
            continue;
        }
        let named = defaults
            .filter(|_| key == "languages")
            .and_then(|(defs, list)| Some((loads.name_of(defs, "DEFAULT_LANGUAGES")?, list)));
        if let Some(s) = eval_string(&a.rhs) {
            rule.strings.insert(key.to_owned(), s);
        } else if let Some(l) = eval_list(&a.rhs, named) {
            if let Some((name, _)) = named
                && names_ident(&a.rhs, name)
            {
                rule.default_languages_from = loads.get(name).map(|(m, _)| m.to_owned());
            }
            rule.lists.insert(key.to_owned(), l);
        } else if let Expr::Dict(d) = &a.rhs {
            let mut map = BTreeMap::new();
            for kv in &d.list {
                let Expr::KeyValue(kv) = kv else {
                    rule.opaque.insert(key.to_owned());
                    continue;
                };
                match (kv.key.as_str(), eval_string(&kv.value)) {
                    (Some(k), Some(v)) => {
                        map.insert(k.to_owned(), v);
                    }
                    (Some(k), None) => {
                        rule.opaque.insert(format!("{key} {k}"));
                    }
                    (None, _) => {
                        rule.opaque.insert(key.to_owned());
                    }
                }
            }
            rule.dicts.insert(key.to_owned(), map);
        } else {
            rule.opaque.insert(key.to_owned());
        }
    }
    rule
}

/// A string literal, or `"sep".join(<list>)`.
fn eval_string(x: &Expr) -> Option<String> {
    if let Some(s) = x.as_str() {
        return Some(s.to_owned());
    }
    let call = x.as_call()?;
    let Expr::Dot(d) = &call.x else { return None };
    if d.name != "join" || call.list.len() != 1 {
        return None;
    }
    let sep = d.x.as_str()?;
    Some(eval_list(&call.list[0], None)?.join(sep))
}

/// Whether `x`, a list [`eval_list`] reads, names the identifier `name`.
fn names_ident(x: &Expr, name: &str) -> bool {
    match x {
        Expr::Ident(i) => i.name == name,
        Expr::Binary(b) => names_ident(&b.x, name) || names_ident(&b.y, name),
        _ => false,
    }
}

/// bazel-gazelle's `DEFAULT_LANGUAGES`, from v0.46.0 on (see
/// [`Generator::defaults_since`]).
const DEFAULT_LANGUAGES: [&str; 3] = [
    "@bazel_gazelle//language/bazel/visibility",
    "@bazel_gazelle//language/proto",
    "@bazel_gazelle//language/go",
];

/// aspect-gazelle's `DEFAULT_LANGUAGES`, which an `aspect_gazelle` rule runs
/// when it sets no `languages`, from v0.0.9 on (see
/// [`Generator::defaults_since`]).
const ASPECT_DEFAULT_LANGUAGES: [&str; 5] =
    ["visibility_extension", "proto", "starlark", "python", "js"];

/// A list of string literals, the name `named.0` for the list `named.1`, or a
/// `+` of those.
fn eval_list(x: &Expr, named: Option<(&str, &[&str])>) -> Option<Vec<String>> {
    match x {
        Expr::List(l) => l
            .list
            .iter()
            .map(|e| e.as_str().map(str::to_owned))
            .collect(),
        Expr::Ident(i) => {
            let (_, list) = named.filter(|(n, _)| *n == i.name)?;
            Some(list.iter().map(|&s| s.to_owned()).collect())
        }
        Expr::Binary(b) if b.op == "+" => {
            let mut l = eval_list(&b.x, named)?;
            l.extend(eval_list(&b.y, named)?);
            Some(l)
        }
        _ => None,
    }
}

/// The Orion extensions a rule of package `pkg` runs, in its order, each
/// named as its module under `orion/extensions/` (see [`language_name`]):
/// an `aspect_gazelle` rule's `languages`; another rule's `ENABLE_LANGUAGES`
/// in its `env`, unless the binary that runs it ignores that (see
/// [`binary`]); else the languages its binary is built with. Fails when the
/// attribute they come from is not written out literally (see
/// [`unread_languages`]), when the rule sets `ENABLE_LANGUAGES`,
/// `ORION_EXTENSIONS` or `ORION_EXTENSIONS_DIR` for a binary that ignores
/// them, so the target runs neither the languages nor the extension files
/// they name, or when aspect-gazelle's runner, or a binary setup cannot
/// tell, runs it and the rule sets no `ENABLE_LANGUAGES`, or sets it empty,
/// on which the runner runs the defaults of its version.
pub fn languages(root: &Path, pkg: &str, rule: &GazelleRule) -> Result<Vec<String>> {
    if let Some(attr) = unread_languages(rule) {
        bail!("{}", unread_message(rule, attr).expect("setup reads it"));
    }
    if rule.kind == "aspect_gazelle" {
        let names = rule
            .lists
            .get("languages")
            .cloned()
            .unwrap_or_else(|| ASPECT_DEFAULT_LANGUAGES.map(String::from).to_vec());
        return names.iter().map(|n| from_aspect_name(n)).collect();
    }
    let bin = binary(root, pkg, rule)?;
    if let Binary::Built { what, .. } = &bin {
        for (key, names) in [
            ("ENABLE_LANGUAGES", "languages"),
            ("ORION_EXTENSIONS", "extension files"),
            (EXTENSIONS_DIR, "extension files"),
        ] {
            if env(rule, key).is_some() {
                bail!(
                    "env {key}: {what} runs the languages it is built with and ignores {key}, so setup cannot tell which {names} the rule is meant to run; remove {key}, or name aspect-gazelle's runner in the rule's gazelle"
                );
            }
        }
    }
    let labels = match (bin, env(rule, "ENABLE_LANGUAGES")) {
        (Binary::Runner | Binary::Other(_), Some(langs)) if langs.is_empty() => bail!(
            "env ENABLE_LANGUAGES: empty, so aspect-gazelle's runner runs the defaults of its version, and setup cannot tell which languages the rule runs; list them in it"
        ),
        (Binary::Runner | Binary::Other(_), Some(langs)) => {
            return langs
                .split(',')
                .map(|n| from_aspect_name(n).map_err(|e| anyhow::anyhow!("env ENABLE_LANGUAGES: {e}")))
                .collect();
        }
        (Binary::Built { what, languages, .. }, _) => languages.with_context(|| {
            format!("{what}: languages is not written out literally, so setup cannot tell which languages the rule runs; write the labels out (bazel-gazelle's DEFAULT_LANGUAGES, loaded from its def.bzl, may stay)")
        })?,
        (Binary::Runner, None) => {
            let runs = match rule.strings.get("gazelle") {
                Some(bin) if !is_aspect_gazelle(rule) => {
                    format!("gazelle {bin} is aspect-gazelle's runner, which runs")
                }
                _ => "aspect-gazelle's runner runs".to_owned(),
            };
            bail!(
                "{runs} defaults of its version without ENABLE_LANGUAGES, so setup cannot tell which languages the rule runs; set ENABLE_LANGUAGES in its env"
            )
        }
        (Binary::Other(why), None) => bail!(
            "{why}, so setup cannot tell which languages the rule runs; name a gazelle_binary of this repository, or set ENABLE_LANGUAGES in the rule's env for aspect-gazelle's runner"
        ),
    };
    labels.iter().map(|l| from_language_label(l)).collect()
}

/// The literal value of the entry `key` of `rule`'s `env`.
fn env<'a>(rule: &'a GazelleRule, key: &str) -> Option<&'a String> {
    rule.dicts.get("env").and_then(|e| e.get(key))
}

/// The binary that runs a rule's languages, as far as setup can tell (see
/// [`binary`]).
enum Binary {
    /// A binary built with the Gazelle language labels `languages` (None
    /// when they are not written out literally), which ignores
    /// `ENABLE_LANGUAGES`: bazel-gazelle's own, or a `gazelle_binary` of
    /// this repository; `what` names it.
    Built {
        what: String,
        languages: Option<Vec<String>>,
        /// The default languages `languages` are, when they are.
        defaults: Option<Defaults>,
    },
    /// aspect-gazelle's runner, which reads `ENABLE_LANGUAGES`,
    /// `ORION_EXTENSIONS` and its own options (see [`RUNNER_OPTIONS`]): what
    /// an aspect-gazelle rule runs, or one of [`RUNNER_BINARIES`].
    Runner,
    /// A binary setup cannot tell; the string says what setup knows of it.
    Other(String),
}

/// The repository of aspect-gazelle's source runner module.
const RUNNER_REPO: &str = "aspect_gazelle_runner";

/// The targets of [`RUNNER_REPO`] that are aspect-gazelle's runner binary,
/// by package and name: its `go_binary` `//bin/gazelle`, and the alias
/// `//:gazelle_prebuilt_bin` of it that the module's `aspect_gazelle_runner`
/// runs. aspect-gazelle's prebuilt module has none: its
/// `//:gazelle_prebuilt_bin` is an `aspect_gazelle_runner`, a script that
/// passes the runner a command and `-mode` of its own ahead of its
/// arguments.
const RUNNER_BINARIES: [(&str, &str); 2] =
    [("bin/gazelle", "gazelle"), ("", "gazelle_prebuilt_bin")];

/// Whether the label `l` is one of [`RUNNER_BINARIES`], by the apparent name
/// [`RUNNER_REPO`].
fn is_runner_binary(l: &Label) -> bool {
    !l.canonical
        && l.repo == RUNNER_REPO
        && RUNNER_BINARIES.contains(&(l.pkg.as_str(), l.name.as_str()))
}

/// What runs the languages of the rule `rule` of package `pkg`: for an
/// aspect-gazelle rule, aspect-gazelle's runner; else the target its
/// `gazelle` attribute names, followed through native aliases of this
/// repository as far as they are literal, or without one, bazel-gazelle's
/// own binary, the default of its `gazelle` and `gazelle_test`, unless
/// arguments not passed by keyword may set it (they cannot set it again
/// beside a keyword). Fails when a BUILD file it reads, or the
/// `MODULE.bazel` that names this repository, cannot be read or does not
/// parse.
fn binary(root: &Path, pkg: &str, rule: &GazelleRule) -> Result<Binary> {
    let default = |repo: Option<String>| Binary::Built {
        what: "bazel-gazelle's own binary".to_owned(),
        languages: Some(DEFAULT_LANGUAGES.map(String::from).to_vec()),
        defaults: Some(Defaults {
            generator: Generator::BazelGazelle,
            repo,
            relies: "runs bazel-gazelle's own binary, built with its DEFAULT_LANGUAGES",
            fix: "name a gazelle_binary that lists the language labels in the rule's gazelle",
        }),
    };
    if is_aspect_gazelle(rule) {
        return Ok(Binary::Runner);
    }
    if rule.opaque.contains("gazelle") {
        return Ok(Binary::Other(
            "gazelle is not written out literally".to_owned(),
        ));
    }
    let Some(bin) = rule.strings.get("gazelle") else {
        if rule.opaque.contains(UNNAMED) {
            return Ok(Binary::Other(
                "arguments not passed by keyword may set gazelle".to_owned(),
            ));
        }
        return Ok(default(rule.loaded_from.as_deref().and_then(repo_of)));
    };
    let other = |why: &str| Ok(Binary::Other(format!("gazelle {bin} {why}")));
    let Ok(l) = Label::parse_unchecked(bin) else {
        return other("is not a label");
    };
    let target = follow(root, l.abs("", pkg), &mut None, |r| {
        is_native(r, "alias").then(|| r.strings.get("actual"))
    })?;
    match target {
        Target::Rule(r) if is_gazelle_binary(&r) => Ok(Binary::Built {
            what: format!("{bin} (a gazelle_binary)"),
            languages: r.lists.get("languages").cloned(),
            defaults: r.default_languages_from.as_deref().map(|file| Defaults {
                generator: Generator::BazelGazelle,
                repo: repo_of(file),
                relies: "runs a gazelle_binary whose languages name bazel-gazelle's DEFAULT_LANGUAGES",
                fix: "list the language labels in the gazelle_binary's languages in place of DEFAULT_LANGUAGES",
            }),
        }),
        Target::Rule(r) => other(&format!(
            "is {}, not bazel-gazelle's gazelle_binary",
            described_kind(&r)
        )),
        Target::File(_) => other("names no rule"),
        Target::OtherRepository(l)
            if of_gazelle(&l) && l.pkg == "cmd/gazelle" && l.name == "gazelle" =>
        {
            Ok(default(Some(l.repo)))
        }
        Target::OtherRepository(l) if is_runner_binary(&l) => Ok(Binary::Runner),
        Target::OtherRepository(_) => other("is a binary of another repository"),
        Target::Unknown => other("is an alias setup cannot follow"),
    }
}

/// The attribute of `rule`, as [`GazelleRule::opaque`] names it, that setup
/// would read the languages the rule runs from and cannot, since it is not
/// written out literally: an `aspect_gazelle` rule's `languages`, another
/// rule's `env` or its `ENABLE_LANGUAGES`, or its `gazelle` when that `env`
/// has no `ENABLE_LANGUAGES`; or arguments not passed by keyword.
fn unread_languages(rule: &GazelleRule) -> Option<&'static str> {
    let opaque = |a: &str| rule.opaque.contains(a);
    if opaque(UNNAMED) {
        return Some(UNNAMED);
    }
    if rule.kind == "aspect_gazelle" {
        return opaque("languages").then_some("languages");
    }
    let enabled = env(rule, "ENABLE_LANGUAGES").is_some();
    ["env", "env ENABLE_LANGUAGES"]
        .into_iter()
        .find(|a| opaque(a))
        .or_else(|| (!enabled && opaque("gazelle")).then_some("gazelle"))
}

/// The attributes bazel-gazelle's runner script builds its arguments from
/// (see [`runner_args`]).
const RUNNER_ATTRIBUTES: [&str; 6] = [
    "command",
    "external",
    "prefix",
    "build_tags",
    "extra_args",
    "args",
];

/// The names of the environment variables setup reads from a rule's `env`.
const READ_ENV: [&str; 2] = ["ENABLE_LANGUAGES", "ORION_EXTENSIONS"];

/// The environment variable that makes aspect-gazelle's runner run every
/// `.axl` file of a directory as an orion extension file, which setup does
/// not list.
const EXTENSIONS_DIR: &str = "ORION_EXTENSIONS_DIR";

/// What has no equivalent in the entry `key` of `rule`'s `env`, one setup
/// does not read, and how to fix it.
fn unread_env(rule: &GazelleRule, key: &str) -> String {
    if key != EXTENSIONS_DIR {
        return format!("env {key}: aspect generate reads no environment");
    }
    let list = if rule.kind == "aspect_gazelle" {
        "extensions"
    } else {
        "ORION_EXTENSIONS"
    };
    format!(
        "env {key}: aspect-gazelle's runner runs every .axl file of that directory, which setup does not list; list them in the rule's {list} instead"
    )
}

/// What has no equivalent when the attribute `opaque` of `rule` (a
/// [`GazelleRule::opaque`] entry) is not written out literally, and how to
/// fix it; None when setup does not read it, such as `data`, or an
/// `aspect_gazelle` rule's `ENABLE_LANGUAGES`, which its macro replaces.
fn unread_message(rule: &GazelleRule, opaque: &str) -> Option<String> {
    let aspect = rule.kind == "aspect_gazelle";
    let enabled = env(rule, "ENABLE_LANGUAGES").is_some();
    Some(match opaque {
        UNNAMED => "arguments not passed by keyword (such as **kwargs): setup cannot tell which attributes they set; pass each attribute by keyword, written out".to_owned(),
        "env" => "env: not a literal dict of strings, so setup cannot read it; write it out".to_owned(),
        "extensions" if aspect => "extensions: not a literal list of labels, so setup cannot tell which files the rule runs; write the labels out".to_owned(),
        "languages" if aspect => "languages: not a literal list of language names, so setup cannot tell which languages the rule runs; write the names out (aspect-gazelle's DEFAULT_LANGUAGES, loaded from its def.bzl, may stay)".to_owned(),
        "repo_config" if is_aspect_gazelle(rule) => "repo_config: not written out literally, so setup cannot read it; write it out".to_owned(),
        "gazelle" if !aspect && !enabled => "gazelle: not written out literally, so setup cannot tell which languages the rule runs; write the label out".to_owned(),
        a if RUNNER_ATTRIBUTES.contains(&a) => {
            format!("{a}: not written out literally, so setup cannot read it; write it out")
        }
        a => {
            let key = a.strip_prefix("env ")?;
            if !READ_ENV.contains(&key) {
                unread_env(rule, key)
            } else if !aspect {
                format!("env {key}: not written out literally, so setup cannot read it; write it out")
            } else {
                return None;
            }
        }
    })
}

/// Adds the aspect-gazelle orion extension files a rule of package `pkg` runs
/// to `m` ([`Migration::extension_files`], with the name of their list):
/// - for an `aspect_gazelle` rule, the files of its `extensions` labels, since
///   its macro sets `ORION_EXTENSIONS` from them alone; but none for one
///   loaded from [`RUNNER_DEF`], which never loads them, and whose
///   `extensions` are [`Migration::unsupported`];
/// - for another rule, the comma-separated entries of an `ORION_EXTENSIONS`
///   entry in its `env`: each a path from the repository root, or, in the
///   prebuilt module's `aspect_gazelle_runner`, which alone expands its
///   `env`, a `$(rootpath <label>)`, `$(execpath <label>)` or
///   `$(location <label>)` of the file of the label, which for a source file
///   of the main repository is its path.
///
/// Each label is read by [`label_file`]: one of another repository, or that
/// names a rule setup cannot follow to one file, is
/// [`Migration::unsupported`], as is an entry that makes other use of `$(`,
/// and an empty entry, or one with spaces around it, which the runner reads
/// as a path of no file.
/// Any of those, a list not written out literally, or an
/// `ORION_EXTENSIONS_DIR` entry in the rule's `env`, or an `env` not written
/// out literally, which may hold one (each of which [`migrate`] reports),
/// makes the migration [`Migration::incomplete`]. Fails when an extension is
/// no label.
fn add_extension_files(
    root: &Path,
    pkg: &str,
    rule: &GazelleRule,
    m: &mut Migration,
) -> Result<()> {
    let mut main_names = None;
    let opaque = |a: &str| rule.opaque.contains(a);
    if opaque(UNNAMED)
        || opaque("env")
        || opaque(&format!("env {EXTENSIONS_DIR}"))
        || env(rule, EXTENSIONS_DIR).is_some()
    {
        m.incomplete = true;
    }
    if rule.kind != "aspect_gazelle" {
        m.extension_files_from = "ORION_EXTENSIONS";
        if opaque("env ORION_EXTENSIONS") {
            m.incomplete = true;
        }
        let Some(v) = env(rule, "ORION_EXTENSIONS") else {
            return Ok(());
        };
        if v.is_empty() {
            return Ok(());
        }
        if v.split(',').any(|e| e.is_empty() || e.trim() != e) {
            m.incomplete = true;
            m.unsupported.push(format!(
                "ORION_EXTENSIONS {v:?}: aspect-gazelle's runner splits it at each comma and reads each entry as written, so an empty entry, or one with spaces around it, names no file; remove those"
            ));
        }
        let expands = is_kind(rule, "aspect_gazelle_runner", &[PREBUILT_RULES]);
        for entry in v.split(',').map(str::trim).filter(|f| !f.is_empty()) {
            match location_label(entry).filter(|_| expands) {
                Some(label) => add_label_file(root, pkg, label, entry, m, &mut main_names)?,
                None if entry.contains("$(") => {
                    m.incomplete = true;
                    m.unsupported.push(if expands {
                        format!("ORION_EXTENSIONS {entry}: setup expands only an entry that is all one $(rootpath <label>), $(execpath <label>) or $(location <label>); write the path, or one of those")
                    } else {
                        format!("ORION_EXTENSIONS {entry}: {} passes its env as written, without expanding $(...), so the runner reads no such file; write the path", described_kind(rule))
                    });
                }
                None => m.extension_files.push(entry.to_owned()),
            }
        }
        return Ok(());
    }
    m.extension_files_from = "extensions";
    if opaque("extensions") {
        m.incomplete = true;
    }
    let extensions = rule.lists.get("extensions").filter(|e| !e.is_empty());
    if extensions.is_some() && rule.loaded_from.as_deref() == Some(RUNNER_DEF) {
        m.unsupported.push(format!(
            "extensions: {} never loads its extensions, a limitation of aspect-gazelle's source runner module (it passes ORION_EXTENSIONS on as unexpanded $(rootpath ...) text) that its prebuilt module does not have; remove extensions, or load aspect_gazelle from @aspect_gazelle_prebuilt//:def.bzl",
            described_kind(rule)
        ));
        return Ok(());
    }
    for label in extensions.into_iter().flatten() {
        add_label_file(root, pkg, label, label, m, &mut main_names)?;
    }
    Ok(())
}

/// The label of a `$(rootpath <label>)`, `$(execpath <label>)` or
/// `$(location <label>)` that makes up all of `entry`.
fn location_label(entry: &str) -> Option<&str> {
    let inner = entry.strip_prefix("$(")?.strip_suffix(')')?;
    let (function, label) = inner.split_once(' ')?;
    matches!(function, "rootpath" | "execpath" | "location").then(|| label.trim())
}

/// Adds the file of the extension label `label`, of a rule of package `pkg`
/// and written as `written` in its list, to `m` as [`add_extension_files`]
/// says. `main_names` caches what [`in_main_repo`] reads.
fn add_label_file(
    root: &Path,
    pkg: &str,
    label: &str,
    written: &str,
    m: &mut Migration,
    main_names: &mut Option<Vec<String>>,
) -> Result<()> {
    let from = m.extension_files_from;
    let l = Label::parse_unchecked(label)
        .map_err(|e| anyhow::anyhow!("{from} {written}: {e}"))?
        .abs("", pkg);
    let file = label_file(root, l, main_names)?;
    if !matches!(file, Target::File(_)) {
        m.incomplete = true;
    }
    match file {
        Target::File(path) => m.extension_files.push(path),
        Target::OtherRepository(_) => m.unsupported.push(format!(
            "{from} {written}: a file of another repository, which no module can port in place; port it into this repository, declare its languages with use_generate_language in MODULE.aspect and list the port in {from} instead"
        )),
        Target::Rule(_) | Target::Unknown => m.unsupported.push(format!(
            "{from} {written}: names a rule setup cannot follow to one file (it follows an alias, or a filegroup of one source, written out literally); list the file itself in {from}"
        )),
    }
    Ok(())
}

/// Whether the absolute label `l` is of the main repository: written without
/// a repository, as `@//` or `@@//`, or after a single `@` with a name
/// [`crate::config::main_repo_names`] gives it, which `main_names` caches.
fn in_main_repo(root: &Path, l: &Label, main_names: &mut Option<Vec<String>>) -> Result<bool> {
    if l.repo.is_empty() || l.repo == "@" {
        return Ok(true);
    }
    if l.canonical {
        return Ok(false);
    }
    if main_names.is_none() {
        *main_names = Some(crate::config::main_repo_names(root).map_err(anyhow::Error::msg)?);
    }
    Ok(main_names.as_ref().is_some_and(|n| n.contains(&l.repo)))
}

/// What a label names (see [`follow`]).
enum Target {
    /// A rule of this repository.
    Rule(GazelleRule),
    /// A source file of this repository, by its path from the root.
    File(String),
    /// A target of another repository.
    OtherRepository(Label),
    /// A rule setup cannot follow further: its next label is not written out
    /// literally, or it leads back to itself.
    Unknown,
}

/// What the absolute label `l` names, through the rules `next` steps over:
/// for each rule, None when it is the target, else the label it stands for,
/// None when setup cannot read it. A label of another repository (see
/// [`in_main_repo`]) is followed no further. A rule of that name in its
/// package's BUILD file (`BUILD.bazel`, else `BUILD`, as Bazel reads them;
/// see [`named_call`]) comes before a file of that name, as in Bazel; with
/// no such rule, the label names the source file at its package's path
/// joined with its name, whether or not it exists. `main_names` is as
/// [`in_main_repo`] caches it. Fails when a BUILD file it reads, or the
/// `MODULE.bazel` that names this repository, cannot be read or does not
/// parse.
fn follow(
    root: &Path,
    mut l: Label,
    main_names: &mut Option<Vec<String>>,
    next: impl Fn(&GazelleRule) -> Option<Option<&String>>,
) -> Result<Target> {
    let mut seen = Vec::new();
    loop {
        if !in_main_repo(root, &l, main_names)? {
            return Ok(Target::OtherRepository(l));
        }
        let rule = read_package(root, &l.pkg)?.and_then(|(_, f)| {
            let loads = Loads::of(&f.file);
            named_call(&f.file, &loads, &l.name).map(|c| literal_rule(c, &loads))
        });
        let Some(rule) = rule else {
            return Ok(Target::File(if l.pkg.is_empty() {
                l.name
            } else {
                format!("{}/{}", l.pkg, l.name)
            }));
        };
        let Some(step) = next(&rule) else {
            return Ok(Target::Rule(rule));
        };
        let Some(step) = step.and_then(|n| Label::parse_unchecked(n).ok()) else {
            return Ok(Target::Unknown);
        };
        if seen.contains(&l) {
            return Ok(Target::Unknown);
        }
        let step = step.abs("", &l.pkg);
        seen.push(std::mem::replace(&mut l, step));
    }
}

/// What the absolute label `l` of an extension names, as the
/// runner's `$(rootpath)` reads it: [`follow`]ed through a native `alias`,
/// or a native `filegroup` of one source, to its file; any other rule, a
/// macro of either name among them, is one setup cannot follow to one file.
fn label_file(root: &Path, l: Label, main_names: &mut Option<Vec<String>>) -> Result<Target> {
    follow(root, l, main_names, |r| {
        if is_native(r, "alias") {
            Some(r.strings.get("actual"))
        } else if is_native(r, "filegroup") {
            Some(r.lists.get("srcs").filter(|s| s.len() == 1).map(|s| &s[0]))
        } else {
            None
        }
    })
}

/// The Gazelle language labels [`from_language_label`] knows.
const KNOWN_LANGUAGES: &str = "setup knows bazel-gazelle's language/go, language/proto and language/bazel/visibility (or language/defaults) under @gazelle or @bazel_gazelle, @gazelle_cc//language/cc, @bazel_skylib_gazelle_plugin//bzl and @rules_python_gazelle_plugin//python";

/// The Orion extension of a Gazelle language package label, known by its
/// repository and package: bazel-gazelle's `language/go`, `language/proto`
/// and `language/bazel/visibility` or `language/defaults`, gazelle_cc's
/// `language/cc`, and `bzl` and `python` of the Gazelle plugins of
/// bazel-skylib and rules_python, by their modules' repository names. Fails
/// for any other label, a package of that path in another repository among
/// them.
fn from_language_label(label: &str) -> Result<String> {
    let l = Label::parse_unchecked(label).ok().filter(|l| !l.canonical);
    let known = l.as_ref().and_then(|l| {
        Some(match (l.repo.as_str(), l.pkg.as_str()) {
            (_, "language/go") if of_gazelle(l) => "go",
            (_, "language/proto") if of_gazelle(l) => "proto",
            (_, "language/bazel/visibility" | "language/defaults") if of_gazelle(l) => "visibility",
            ("gazelle_cc", "language/cc") => "cc",
            ("bazel_skylib_gazelle_plugin", "bzl") => "bzl",
            ("rules_python_gazelle_plugin", "python") => "python",
            _ => return None,
        })
    });
    match known {
        Some(ext) => Ok(ext.to_owned()),
        None => bail!("unknown Gazelle language {label:?}: {KNOWN_LANGUAGES}"),
    }
}

/// The name of the Orion language the extension `extension` declares, which
/// is Gazelle's name for the language it ports.
pub fn language_name(extension: &str) -> &str {
    match extension {
        "bzl" => "starlark",
        "python" => "py",
        other => other,
    }
}

/// The Orion extension of an aspect-gazelle language name. Fails for a name
/// aspect-gazelle has no language of.
pub fn from_aspect_name(name: &str) -> Result<String> {
    Ok(match name {
        "starlark" => "bzl",
        "visibility_extension" => "visibility",
        "js" | "kotlin" | "orion" | "proto" | "go" | "python" | "cc" | "buf" => name,
        _ => bail!(
            "unknown aspect-gazelle language {name:?}: its languages are buf, cc, go, js, kotlin, orion, proto, python, starlark and visibility_extension"
        ),
    }
    .to_owned())
}

/// aspect-gazelle's name of an Orion extension.
pub fn aspect_name(lang: &str) -> &str {
    match lang {
        "bzl" => "starlark",
        "visibility" => "visibility_extension",
        other => other,
    }
}

/// The arguments bazel-gazelle's runner script passes for `rule`, with
/// `extra` the arguments after `--` on the command line: the rule's
/// `command`, `-external`, `-go_prefix` (from `prefix`), `-build_tags`, its
/// `extra_args` and its `args` (which bazel-gazelle's `gazelle` and
/// `gazelle_test` pass as `extra_args`, so a command there is no command),
/// then `extra`, which replace all of the former when they start with a
/// command. The first argument is the command. The `-mode` the script
/// passes after it is left out, since each run sets its own.
pub fn runner_args(rule: &GazelleRule, extra: &[String]) -> Vec<String> {
    let mut generated = vec![
        rule.strings
            .get("command")
            .cloned()
            .unwrap_or_else(|| "update".into()),
    ];
    if let Some(ext) = rule.strings.get("external").filter(|s| !s.is_empty()) {
        generated.extend(["-external".into(), ext.clone()]);
    }
    if let Some(prefix) = rule.strings.get("prefix").filter(|s| !s.is_empty()) {
        generated.extend(["-go_prefix".into(), prefix.clone()]);
    }
    if let Some(tags) = rule.lists.get("build_tags").filter(|t| !t.is_empty()) {
        generated.extend(["-build_tags".into(), tags.join(",")]);
    }
    for attr in ["extra_args", "args"] {
        generated.extend(rule.lists.get(attr).into_iter().flatten().cloned());
    }
    if extra
        .first()
        .is_some_and(|a| COMMANDS.contains(&a.as_str()))
    {
        extra.to_vec()
    } else {
        generated.extend(extra.iter().cloned());
        generated
    }
}

/// What a Gazelle target's configuration becomes for `aspect generate`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Migration {
    /// The Orion extensions the target runs, in its order, as [`languages`]
    /// names them.
    pub extensions: Vec<String>,
    /// The names of the languages they declare, in the same order.
    pub languages: Vec<String>,
    /// The aspect-gazelle orion extension files the target runs, by path
    /// from the repository root: the files of an `aspect_gazelle` rule's
    /// `extensions`, or of an `ORION_EXTENSIONS` entry in another rule's
    /// `env`, that setup can find in the main repository; the rest are
    /// [`Self::unsupported`] (see [`add_extension_files`]).
    pub extension_files: Vec<String>,
    /// The name of the list [`Self::extension_files`] come from:
    /// `extensions` for an `aspect_gazelle` rule, `ORION_EXTENSIONS` (in the
    /// rule's `env`) for another.
    pub extension_files_from: &'static str,
    /// Whether the target may run more than [`Self::languages`] and
    /// [`Self::extension_files`] say: setup could not read the list of
    /// either, could not follow an extension to a file of this repository,
    /// or the rule names a directory of them (`ORION_EXTENSIONS_DIR`). Each
    /// such cause is [`Self::unsupported`]. A configured language may then
    /// be one the target runs.
    pub incomplete: bool,
    /// The root directives that replace its arguments, as `(key, value)`.
    pub directives: Vec<(String, String)>,
    /// The `aspect generate` flags and directories that replace the rest.
    pub flags: Vec<String>,
    /// What has no equivalent, each with why.
    pub unsupported: Vec<String>,
    /// Where `aspect generate` behaves otherwise than the target's
    /// generator, each with how to keep the generator's behaviour.
    pub notes: Vec<String>,
}

/// A generator whose default languages a rule may run: bazel-gazelle's
/// `DEFAULT_LANGUAGES`, which its own binary is built with, or
/// aspect-gazelle's, which its `aspect_gazelle` macro runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Generator {
    BazelGazelle,
    AspectGazelle,
}

impl Generator {
    /// What the generator is called in messages.
    fn name(self) -> &'static str {
        match self {
            Generator::BazelGazelle => "bazel-gazelle",
            Generator::AspectGazelle => "aspect-gazelle",
        }
    }

    /// The Bazel module whose releases [`Generator::defaults_since`] numbers.
    fn module(self) -> &'static str {
        match self {
            Generator::BazelGazelle => "gazelle",
            Generator::AspectGazelle => "aspect_gazelle_prebuilt",
        }
    }

    /// The first release whose default languages are the ones setup reads
    /// ([`DEFAULT_LANGUAGES`], [`ASPECT_DEFAULT_LANGUAGES`]), which every
    /// later release keeps (bazel-gazelle's v0.55.0 and its 1.0 and 2.0
    /// betas name `language/defaults` for visibility, which setup reads as
    /// visibility too). bazel-gazelle's before v0.46.0 were proto and Go, without
    /// visibility. aspect-gazelle's prebuilt module had no
    /// `DEFAULT_LANGUAGES` before v0.0.8, whose list was visibility, proto and
    /// Go; until v0.0.9 its `aspect_gazelle` macro passed an omitted or empty
    /// `languages` on empty, and the runner then ran its own defaults, Go,
    /// Starlark, Python, JS and its orion extension host among them.
    fn defaults_since(self) -> &'static str {
        match self {
            Generator::BazelGazelle => "0.46.0",
            Generator::AspectGazelle => "0.0.9",
        }
    }
}

/// The default languages a rule runs: the generator's, of the release of the
/// repository the rule's BUILD file names it by (its apparent name, as it
/// loads it; None when it loads nothing to tell), with how the rule comes to
/// run them and how to list them instead, as messages say it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Defaults {
    generator: Generator,
    repo: Option<String>,
    relies: &'static str,
    fix: &'static str,
}

/// A `bazel_dep` of the root module: its module name, its `version` (None
/// when it is not written out) and the apparent name of its repository
/// (None when its `repo_name` is not written out, or is `None`, which makes
/// no repository).
struct BazelDep {
    name: String,
    version: Option<String>,
    repo: Option<String>,
}

/// The root module's overrides that take a module from a source other than
/// the registry.
const SOURCE_OVERRIDES: [&str; 3] = ["git_override", "local_path_override", "archive_override"];

/// How the root module overrides a module's version: a source other than
/// the registry (`git_override`, `local_path_override`, `archive_override`,
/// named), or a `single_version_override` with the version it pins (None
/// when it pins none, as with no `version` or an empty one, Some(None) when
/// that is not written out).
enum VersionOverride {
    Source(&'static str),
    Single(Option<Option<String>>),
}

/// The root module's `bazel_dep`s, and its version overrides by module.
struct RootDeps {
    deps: Vec<BazelDep>,
    overrides: BTreeMap<String, VersionOverride>,
}

/// The root module's `bazel_dep`s and version overrides, read from
/// `MODULE.bazel` and the files it `include()`s; None without a
/// `MODULE.bazel`. Fails when one of them cannot be read or does not parse.
fn root_module_deps(root: &Path) -> Result<Option<RootDeps>> {
    if !root.join("MODULE.bazel").is_file() {
        return Ok(None);
    }
    let mut deps = Vec::new();
    let mut overrides = BTreeMap::new();
    let mut files = vec!["MODULE.bazel".to_owned()];
    let mut read = BTreeSet::new();
    while let Some(rel) = files.pop() {
        if !read.insert(rel.clone()) {
            continue;
        }
        let text = fs::read_to_string(root.join(&rel)).with_context(|| format!("reading {rel}"))?;
        let f = bazel_starlark::parse(&rel, &text).map_err(|e| anyhow::anyhow!("{rel}: {e}"))?;
        for call in f.file.calls() {
            let string = |key: &str| call.kwarg(key).and_then(Expr::as_str).map(str::to_owned);
            match call.function_name().as_deref() {
                Some("include") => {
                    if let Some(label) = call.positional().next().and_then(Expr::as_str) {
                        files.push(crate::go_deps::label_path(label));
                    }
                }
                Some("bazel_dep") => {
                    if let Some(name) = string("name") {
                        deps.push(BazelDep {
                            repo: match call.kwarg("repo_name") {
                                Some(r) => r.as_str().map(str::to_owned),
                                None => Some(name.clone()),
                            },
                            version: string("version"),
                            name,
                        });
                    }
                }
                Some("single_version_override") => {
                    if let Some(module) = string("module_name") {
                        let pinned = call
                            .kwarg("version")
                            .map(|v| v.as_str().map(str::to_owned))
                            .filter(|v| v.as_deref() != Some(""));
                        overrides.insert(module, VersionOverride::Single(pinned));
                    }
                }
                Some(name) => {
                    if let Some(&kind) = SOURCE_OVERRIDES.iter().find(|k| **k == name)
                        && let Some(module) = string("module_name")
                    {
                        overrides.insert(module, VersionOverride::Source(kind));
                    }
                }
                None => {}
            }
        }
    }
    Ok(Some(RootDeps { deps, overrides }))
}

/// Whether the module version `v` is below `floor`, in Bazel's order of
/// module versions: the release's dot-separated identifiers compared in turn
/// (numbers by value, below any other identifier, which compare as text),
/// a release before one it is a prefix of, and a pre-release (after `-`)
/// before its release; build metadata (after `+`) does not count. None when
/// either is no version Bazel accepts, or is empty, which Bazel ranks above
/// every other for a module taken from outside the registry.
fn below(v: &str, floor: &str) -> Option<bool> {
    /// Dot-separated identifiers, each `(not a number, value, text)`, so a
    /// number orders below text and numbers by value.
    type Identifiers<'a> = Vec<(bool, u64, &'a str)>;
    fn identifiers(s: &str) -> Option<Identifiers<'_>> {
        s.split('.')
            .map(|i| {
                if i.is_empty() || !i.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                    None
                } else if i.chars().all(|c| c.is_ascii_digit()) {
                    Some((false, i.parse().ok()?, ""))
                } else {
                    Some((true, 0, i))
                }
            })
            .collect()
    }
    /// The release, whether there is no pre-release, and the pre-release.
    fn key(v: &str) -> Option<(Identifiers<'_>, bool, Identifiers<'_>)> {
        let v = v.split_once('+').map_or(v, |(v, _)| v);
        let (release, pre) = match v.split_once('-') {
            Some((r, p)) => (r, Some(p)),
            None => (v, None),
        };
        Some((
            identifiers(release)?,
            pre.is_none(),
            match pre {
                Some(p) => identifiers(p)?,
                None => Vec::new(),
            },
        ))
    }
    Some(key(v)? < key(floor)?)
}

/// The apparent name of the repository of the label `file`, such as `gazelle`
/// for `@gazelle//:def.bzl`; None for a label of the main repository, a
/// canonical one, or no label.
fn repo_of(file: &str) -> Option<String> {
    Label::parse_unchecked(file)
        .ok()
        .filter(|l| !l.canonical && !l.repo.is_empty())
        .map(|l| l.repo)
}

/// The default languages of a generator that `rule` of package `pkg` runs:
/// an `aspect_gazelle` rule's when its `languages` is left out, empty or
/// names aspect-gazelle's `DEFAULT_LANGUAGES`; bazel-gazelle's when its
/// binary is bazel-gazelle's own, or a `gazelle_binary` whose `languages`
/// names bazel-gazelle's `DEFAULT_LANGUAGES` (see [`binary`]). None when
/// the rule lists its languages itself. Fails as [`binary`] fails.
fn default_languages(root: &Path, pkg: &str, rule: &GazelleRule) -> Result<Option<Defaults>> {
    if rule.kind == "aspect_gazelle" {
        let relies = match rule.lists.get("languages") {
            None => {
                "is an aspect_gazelle rule that sets no languages, so it runs aspect-gazelle's default languages"
            }
            Some(l) if l.is_empty() => {
                "is an aspect_gazelle rule whose languages are empty, so it runs aspect-gazelle's default languages"
            }
            Some(_) if rule.default_languages_from.is_some() => {
                "is an aspect_gazelle rule whose languages name aspect-gazelle's DEFAULT_LANGUAGES"
            }
            Some(_) => return Ok(None),
        };
        return Ok(Some(Defaults {
            generator: Generator::AspectGazelle,
            repo: rule.loaded_from.as_deref().and_then(repo_of),
            relies,
            fix: "list them in the rule's languages",
        }));
    }
    Ok(match binary(root, pkg, rule)? {
        Binary::Built { defaults, .. } => defaults,
        Binary::Runner | Binary::Other(_) => None,
    })
}

/// What stops setup when the Gazelle target `target` runs the default
/// languages `defaults` describes, which setup reads as the latest
/// release's ([`DEFAULT_LANGUAGES`], [`ASPECT_DEFAULT_LANGUAGES`]): the
/// root module of the repository at `root` must take the generator's module
/// at [`Generator::defaults_since`] or later. None when it does.
///
/// It reads the root `MODULE.bazel`, and the files it `include()`s, for
/// the `bazel_dep` whose repository the rule's BUILD file names (bazel-gazelle's
/// module `gazelle` when it loads nothing to tell). A version there at or
/// above the release is safe: Bazel's minimal version selection resolves a
/// module to the highest version any module in the graph asks for, so it can
/// only raise the root's, never lower it, and `multiple_version_override`
/// moves the root's dependency only to an allowed version at or above the
/// one it asks for. Only a root override replaces the version:
/// `single_version_override` pins the one it names, which is then the one
/// compared, and `git_override`, `local_path_override` and `archive_override`
/// take a source whose release setup cannot tell. So setup stops when there
/// is no `MODULE.bazel` (a WORKSPACE setup may fetch any release), no such
/// `bazel_dep`, one on another module than [`Generator::module`] (whose
/// releases are numbered otherwise), a version that is not written out or
/// that it cannot compare, a version below the release, or such an override.
/// Fails when a module file cannot be read or does not parse.
fn defaults_problem(root: &Path, target: &str, defaults: &Defaults) -> Result<Option<String>> {
    let generator = defaults.generator;
    let since = generator.defaults_since();
    let why = |found: String| {
        format!(
            "{target} {}, which change across {}'s releases, and {found}; setup knows those of {since} and later: {}",
            defaults.relies,
            generator.name(),
            defaults.fix
        )
    };
    let Some(RootDeps { deps, overrides }) = root_module_deps(root)? else {
        return Ok(Some(why(
            "the repository has no MODULE.bazel to say which release it uses".to_owned(),
        )));
    };
    let dep = match (&defaults.repo, generator) {
        (Some(repo), _) => deps.iter().find(|d| d.repo.as_ref() == Some(repo)),
        (None, Generator::BazelGazelle) => deps.iter().find(|d| d.name == "gazelle"),
        (None, Generator::AspectGazelle) => {
            return Ok(Some(why(
                "its BUILD file does not load aspect_gazelle, so setup cannot tell which module's release it uses".to_owned(),
            )));
        }
    };
    let Some(dep) = dep else {
        let repo = defaults.repo.as_deref().unwrap_or("gazelle");
        return Ok(Some(why(format!(
            "MODULE.bazel has no bazel_dep whose repository is @{repo} to say which release it uses"
        ))));
    };
    let module = &dep.name;
    if module != generator.module() {
        return Ok(Some(why(format!(
            "MODULE.bazel takes @{} from the module {module}, not {}, whose releases setup knows",
            dep.repo.as_deref().unwrap_or(module),
            generator.module()
        ))));
    }
    let (version, pinned) = match overrides.get(module) {
        Some(VersionOverride::Source(kind)) => {
            return Ok(Some(why(format!(
                "MODULE.bazel takes {module} from a {kind}, whose release setup cannot tell"
            ))));
        }
        Some(VersionOverride::Single(Some(None))) => {
            return Ok(Some(why(format!(
                "MODULE.bazel pins {module} with a single_version_override whose version is not written out"
            ))));
        }
        Some(VersionOverride::Single(Some(Some(v)))) => (Some(v.clone()), true),
        Some(VersionOverride::Single(None)) | None => (dep.version.clone(), false),
    };
    let Some(version) = version.filter(|v| !v.is_empty()) else {
        return Ok(Some(why(format!(
            "MODULE.bazel's bazel_dep on {module} has no version written out"
        ))));
    };
    let found = if pinned {
        format!("MODULE.bazel pins {module} to {version} with a single_version_override")
    } else {
        format!("MODULE.bazel depends on {module} {version}")
    };
    Ok(match below(&version, since) {
        Some(false) => None,
        Some(true) => Some(why(format!("{found}, before {since}"))),
        None => Some(why(format!(
            "{found}, a version setup cannot compare with {since}"
        ))),
    })
}

/// The Go repository configuration bazel-gazelle's `go_deps` extension
/// writes, which `aspect generate` derives from `MODULE.bazel` (see
/// [`crate::go_deps`]).
pub const GO_REPOSITORY_CONFIG: &str = "@bazel_gazelle_go_repository_config//:WORKSPACE";

/// Why a repository configuration a Gazelle target names has no equivalent.
const REPO_CONFIG_DERIVED: &str = "aspect generate derives the repository configuration from MODULE.bazel, as bazel-gazelle's go_deps extension writes it to @bazel_gazelle_go_repository_config//:WORKSPACE (from the WORKSPACE file without a MODULE.bazel), so another changes how imports resolve";

/// Whether `rule` is aspect-gazelle's `aspect_gazelle` macro or the
/// `aspect_gazelle_runner` it creates.
fn is_aspect_gazelle(rule: &GazelleRule) -> bool {
    is_kind(rule, "aspect_gazelle", &ASPECT_GAZELLE_DEF)
        || is_kind(rule, "aspect_gazelle_runner", &ASPECT_GAZELLE_RULES)
}

/// The note for a Gazelle target, whose generator reads the files
/// `.gitignore` files match, which `aspect generate` leaves out by default.
pub const GITIGNORE_NOTE: &str = "aspect generate leaves out what .gitignore files match and git does not track, which Gazelle reads; add --gitignore=false to generate for those files too";

/// The migration of the Gazelle target `target` (an absolute label) of the
/// repository at `root`: what [`runner_args`] gives for its rule, as
/// directives, flags and what has no equivalent, and, for a rule that runs
/// Gazelle rather than aspect-gazelle's runner (which honours `.gitignore`
/// files by default too; see [`binary`]), [`GITIGNORE_NOTE`] unless its
/// arguments turn `-gitignore` off. An attribute setup reads that is not
/// written out literally has no equivalent (see [`unread_message`]), which
/// leaves the languages unread when it is the one they come from
/// ([`Migration::incomplete`]); so has an `env` entry other than
/// `ENABLE_LANGUAGES` and `ORION_EXTENSIONS`, an argument with a `$(...)` Bazel
/// expands, an `args` element of the prebuilt module's `aspect_gazelle_runner`,
/// a rule whose `args` Bazel splits into words, that may not be one word as
/// written (see [`reads_as_written`]; bazel-gazelle's `gazelle` passes its
/// `args` as `extra_args`, which Bazel passes as written), a directive value no
/// line holds (see [`reads_back`]), an aspect-gazelle rule's `repo_config`
/// other than [`GO_REPOSITORY_CONFIG`] under Bzlmod, a `-build_file_name` under
/// which the target reads another root BUILD file than `aspect generate` (see
/// [`root_build_file_problem`]), a root BUILD file the file system opens by a
/// name the root does not hold (see [`root_build_file_alias`]), and a root
/// BUILD file setup would create in place of the one Bazel reads (see
/// [`root_build_file_shadow`]). The options aspect-gazelle's runner reads are
/// left out for a rule that runs it, as `-mode` is, and have no equivalent for
/// another (see [`runner_options`]). Fails when the target is not one of
/// [`GAZELLE_RULES`], when its rule or the languages it runs cannot be read
/// (see [`languages`]), when an extension is no label, when a BUILD file an
/// extension label or the rule's `gazelle` is looked up in, or the
/// `MODULE.bazel` its repository is, cannot be read or does not parse, or when
/// the root cannot be listed. A rule that runs a generator's default
/// languages has no equivalent unless the root module takes a release whose
/// defaults setup knows (see [`defaults_problem`]).
pub fn migrate(root: &Path, target: &str) -> Result<Migration> {
    let (pkg, name) = split_label(root, target)?;
    let rule = find_rule(root, &pkg, &name)?;
    if !GAZELLE_RULES
        .iter()
        .any(|(kind, defs)| is_kind(&rule, kind, defs))
    {
        bail!(
            "{target} is {}, which setup does not read: name a gazelle or gazelle_test rule of bazel-gazelle, or an aspect_gazelle or aspect_gazelle_runner of aspect-gazelle",
            described_kind(&rule)
        );
    }
    let aspect = is_aspect_gazelle(&rule);
    let mut m = Migration {
        unsupported: rule
            .opaque
            .iter()
            .filter_map(|o| unread_message(&rule, o))
            .collect(),
        ..Migration::default()
    };
    if unread_languages(&rule).is_some() {
        m.incomplete = true;
    } else {
        m.extensions = languages(root, &pkg, &rule)?;
        m.languages = m
            .extensions
            .iter()
            .map(|e| language_name(e).to_owned())
            .collect();
        if let Some(defaults) = default_languages(root, &pkg, &rule)? {
            m.unsupported
                .extend(defaults_problem(root, target, &defaults)?);
        }
    }
    add_extension_files(root, &pkg, &rule, &mut m)?;
    for key in rule.dicts.get("env").into_iter().flat_map(BTreeMap::keys) {
        if !READ_ENV.contains(&key.as_str()) {
            m.unsupported.push(unread_env(&rule, key));
        }
    }
    if aspect
        && let Some(config) = rule.strings.get("repo_config")
        && (config != GO_REPOSITORY_CONFIG || !root.join("MODULE.bazel").is_file())
    {
        m.unsupported
            .push(format!(
                "repo_config {config}: {REPO_CONFIG_DERIVED}; remove it, or under Bzlmod name {GO_REPOSITORY_CONFIG}"
            ));
    }
    let splits_args = is_kind(&rule, "aspect_gazelle_runner", &[PREBUILT_RULES]);
    for attr in ["extra_args", "args"] {
        for a in rule.lists.get(attr).into_iter().flatten() {
            if a.contains("$(") {
                m.unsupported.push(format!(
                    "{attr} {a}: Bazel expands the $(...) in it, and setup does not; write the expanded value out"
                ));
            } else if attr == "args" && splits_args && !reads_as_written(a) {
                m.unsupported.push(format!(
                    "args {a:?}: Bazel splits the args of {} into words as a shell does, reading spaces, tabs, quotes, backslashes and $, and setup does not; pass the arguments in extra_args, which it passes as written",
                    described_kind(&rule)
                ));
            }
        }
    }
    let args = runner_args(&rule, &[]);
    let (command, rest) = args.split_first().expect("a command comes first");
    match command.as_str() {
        "update" => {}
        "fix" => m.flags.push("--fix".into()),
        other => m.unsupported.push(format!(
            "the {other} command: aspect generate only updates BUILD files"
        )),
    }
    let bin = binary(root, &pkg, &rule)?;
    let repo_config = runner_repo_config(root, &rule);
    let read = |args: &[String]| {
        let mut read = Migration::default();
        translate(root, args, repo_config, &RunnerOptions::Reported, &mut read);
        read
    };
    let (rest, options) = runner_options(&rule, &bin, target, rest, read, &mut m);
    translate(root, &rest, repo_config, &options, &mut m);
    for (key, value) in &m.directives {
        if !reads_back(key, value) {
            m.unsupported.push(format!(
                "{key} {value:?}: a directive's value is the rest of its line with the space around it trimmed, so no # aspect:{key} line holds this one, which Gazelle reads as the rule gives it; remove the space around it and any line break"
            ));
        }
    }
    if !m.directives.is_empty() {
        m.unsupported
            .extend(root_build_file_problem(root, &m.directives)?);
        m.unsupported
            .extend(root_build_file_alias(root, &m.directives)?);
        m.unsupported
            .extend(root_build_file_shadow(root, &m.directives)?);
    }
    if !matches!(bin, Binary::Runner) && !m.flags.iter().any(|f| f == "--gitignore=false") {
        m.notes.push(GITIGNORE_NOTE.to_owned());
    }
    Ok(m)
}

/// Adds what Gazelle flags `args` (after the command) become to `m`. A
/// flag given again counts with its last value, as Go's flag package keeps
/// it, but for those whose values add up (see [`add_directive`]). A value
/// Gazelle fails on has no equivalent, wherever it is given: a boolean's
/// other than [`parse_bool`]'s (but for `-h` and `-help`, for which Go's
/// flag package prints the usage whatever their value), and `-index`'s
/// other than its own. `-r=true` becomes `--recursive=true` only beside
/// directories: `aspect generate`'s default, `auto`, recurses when none
/// are given. A flag `aspect generate` has no equivalent for is named once,
/// and not at all when its last value is Gazelle's default (see
/// [`NO_EQUIVALENT_DEFAULTS`]), but for `-repo_config=` when `repo_config`
/// says the runner passes a repository configuration ahead of `args` (see
/// [`runner_repo_config`]), which that sets back to the WORKSPACE file. A
/// [`RUNNER_OPTIONS`] flag, which Gazelle does not define, has no
/// equivalent as `runner_options` says.
fn translate(
    root: &Path,
    args: &[String],
    repo_config: bool,
    runner_options: &RunnerOptions,
    m: &mut Migration,
) {
    let mut i = 0;
    let mut bzlmod = None;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        let Some(name) = a.strip_prefix("--").or_else(|| a.strip_prefix('-')) else {
            break;
        };
        i += 1;
        let (name, inline) = match name.split_once('=') {
            Some((n, v)) => (n, Some(v.to_owned())),
            None => (name, None),
        };
        let known = flag(name).map(|(a, f)| (a, Some(f))).or_else(|| {
            GAZELLE_ONLY_FLAGS
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, a)| (*a, None))
        });
        let Some((arity, kind)) = known else {
            if !RUNNER_OPTIONS.contains(&name) {
                m.unsupported.push(format!(
                    "-{name}: not a flag Gazelle or `aspect generate` defines"
                ));
            } else if let Some(why) = runner_options.message(name) {
                let said = format!("-{name}: {why}");
                if !m.unsupported.contains(&said) {
                    m.unsupported.push(said);
                }
            }
            continue;
        };
        let value = match (arity, inline) {
            (_, Some(v)) => v,
            (Arity::Bool, None) => "true".to_owned(),
            (Arity::Value, None) => match args.get(i) {
                Some(v) => {
                    i += 1;
                    v.clone()
                }
                None => {
                    m.unsupported.push(format!("-{name}: needs a value"));
                    continue;
                }
            },
        };
        if arity == Arity::Bool
            && !matches!(name, "index" | "h" | "help")
            && parse_bool(&value).is_none()
        {
            m.unsupported.push(format!(
                "-{name}={value}: not a value of -{name}, which takes true or false"
            ));
            continue;
        }
        let on = parse_bool(&value) == Some(true);
        match (name, kind) {
            (_, Some(Flag::Foreign)) => m
                .unsupported
                .push(format!("-{name}: no generate language reads it")),
            (_, Some(Flag::Directive { directive, join })) => match join.and_then(|sep| {
                m.directives
                    .iter_mut()
                    .find(|(d, _)| d == directive)
                    .map(|e| (e, sep))
            }) {
                Some((e, sep)) => {
                    e.1.push_str(sep);
                    e.1.push_str(&value);
                }
                None => add_directive(m, directive, value),
            },
            ("mode" | "cpuprofile" | "memprofile", _) => {}
            ("exclude" | "build_file_name" | "lang", _) => add_directive(m, name, value),
            ("index", _) => match value.as_str() {
                "false" | "none" => set_flag(m, "--index", Some("--index=none")),
                "lazy" => set_flag(m, "--index", None),
                "true" | "all" => set_flag(m, "--index", Some("--index=all")),
                v => m.unsupported.push(format!(
                    "-index={v}: not a value of -index, which takes all, lazy, none, true or false"
                )),
            },
            ("r", _) => set_flag(
                m,
                "--recursive",
                Some(if on {
                    "--recursive=true"
                } else {
                    "--recursive=false"
                }),
            ),
            ("strict", _) => set_flag(m, "--strict", on.then_some("--strict")),
            ("fix", _) => set_flag(m, "--fix", on.then_some("--fix")),
            ("gitignore", _) => set_flag(m, "--gitignore", (!on).then_some("--gitignore=false")),
            ("bzlmod", _) => bzlmod = Some(value),
            _ => {
                let said = format!("-{name}: ");
                m.unsupported.retain(|u| !u.starts_with(&said));
                let resets = name == "repo_config" && repo_config;
                if resets || !is_default(name, arity, &value) {
                    m.unsupported.push(if name == "repo_config" {
                        format!("{said}{REPO_CONFIG_DERIVED}; remove it")
                    } else {
                        format!("{said}aspect generate has no equivalent")
                    });
                }
            }
        }
    }
    if let Some(value) = bzlmod
        && parse_bool(&value) != Some(root.join("MODULE.bazel").is_file())
    {
        m.unsupported.push(format!(
            "-bzlmod={value}: aspect generate takes Bzlmod from whether MODULE.bazel exists"
        ));
    }
    let dirs = &args[i.min(args.len())..];
    if dirs.is_empty() {
        m.flags.retain(|f| f != "--recursive=true");
    }
    m.flags.extend(dirs.iter().cloned());
}

/// Whether the runner of `rule`, of the repository at `root`, passes Gazelle
/// a repository configuration ahead of the rule's arguments, which a
/// `-repo_config=` among them sets back to Gazelle's default, the WORKSPACE
/// file: an aspect-gazelle rule passes its `repo_config`, and under Bzlmod
/// bazel-gazelle's runner script passes the one its `go_deps` extension
/// writes, as for aspect-gazelle's source runner module, whose rule wraps
/// bazel-gazelle's `gazelle`, though not for its prebuilt module's.
fn runner_repo_config(root: &Path, rule: &GazelleRule) -> bool {
    let prebuilt = rule
        .loaded_from
        .as_deref()
        .is_some_and(|m| [PREBUILT_DEF, PREBUILT_RULES].contains(&m));
    let attr = rule
        .strings
        .get("repo_config")
        .is_some_and(|c| !c.is_empty());
    (is_aspect_gazelle(rule) && attr) || (!prebuilt && root.join("MODULE.bazel").is_file())
}

/// Whether Bazel passes `arg`, an element of an executable rule's `args`,
/// as written: it expands `$$`, `$(...)` and `$<char>` in each, then splits
/// it into words at spaces and tabs, reading quotes and backslashes as a
/// Bourne shell does (`ShellUtils.tokenize`), so an empty one, or one with a
/// space, a tab, a quote, a backslash or a `$`, may become other arguments.
/// Other whitespace, such as a line break, is part of a word.
fn reads_as_written(arg: &str) -> bool {
    !arg.is_empty() && !arg.contains([' ', '\t', '\'', '"', '\\', '$'])
}

/// The options of aspect-gazelle's runner it reads from its arguments, as
/// `parseArgs` of its `runner/bin/gazelle/args.go` does, and removes before
/// Gazelle parses the rest, besides `-mode`: `-progress` and `-cache`, each
/// with one or two dashes. Neither changes what the runner generates.
const RUNNER_OPTIONS: [&str; 2] = ["progress", "cache"];

/// `args`, the arguments after the command that aspect-gazelle's runner
/// receives, without the options it reads (see [`RUNNER_OPTIONS`]), wherever
/// they stand: the first `--progress`, or else the first `-progress`, alone,
/// and the first `-cache` or `--cache`, alone or with a value after `=`. A
/// `-cache` value other than `disk` or `watchman` (an empty one is `disk`),
/// on which the runner fails, is [`Migration::unsupported`]. The runner
/// passes any other on to Gazelle, which does not define them (see
/// [`translate`]). Unless `mode_passed`, when the rule's script passes a
/// `-mode` ahead of `args` (which [`runner_args`] leaves out), the runner's
/// `-mode` goes too (see [`without_runners_mode`]).
fn without_runner_options(args: &[String], mode_passed: bool, m: &mut Migration) -> Vec<String> {
    let mut args = if mode_passed {
        args.to_vec()
    } else {
        without_runners_mode(args)
    };
    if let Some(i) = ["--progress", "-progress"]
        .iter()
        .find_map(|f| args.iter().position(|a| a == f))
    {
        args.remove(i);
    }
    if let Some(i) = args.iter().position(|a| is_flag(a, "cache")) {
        let a = args.remove(i);
        let value = a.split_once('=').map_or("", |(_, v)| v);
        if !["", "disk", "watchman"].contains(&value) {
            m.unsupported.push(format!(
                "{a}: not a value of aspect-gazelle's runner's --cache, which takes disk or watchman, so the runner fails; remove it"
            ));
        }
    }
    args
}

/// `args` without the `-mode` aspect-gazelle's runner reads as its own when
/// the rule's script passes it none: the first `-mode` or `--mode`, wherever
/// it stands, with its value after `=` or in the next argument. One without
/// a value stays, for [`translate`] to report.
fn without_runners_mode(args: &[String]) -> Vec<String> {
    let mut args = args.to_vec();
    if let Some(i) = args.iter().position(|a| is_flag(a, "mode")) {
        if args[i].contains('=') {
            args.remove(i);
        } else if i + 1 < args.len() {
            args.drain(i..i + 2);
        }
    }
    args
}

/// Whether the script of `rule` passes its binary a `-mode` ahead of the
/// arguments (see [`runner_args`]): bazel-gazelle's `gazelle` passes one
/// only when its `mode` is set, which aspect-gazelle's rules and
/// `gazelle_test` always do. None when `mode` is not written out literally.
fn passes_mode(rule: &GazelleRule) -> Option<bool> {
    if !is_kind(rule, "gazelle", &GAZELLE_DEF) {
        return Some(true);
    }
    if rule.opaque.contains("mode") {
        return None;
    }
    Some(rule.strings.get("mode").is_some_and(|v| !v.is_empty()))
}

/// Whether the argument `arg` is the flag `name` after one or two dashes,
/// alone or with a value after `=`, as aspect-gazelle's runner finds the
/// options it reads.
fn is_flag(arg: &str, name: &str) -> bool {
    arg.strip_prefix("--")
        .or_else(|| arg.strip_prefix('-'))
        .and_then(|f| f.strip_prefix(name))
        .is_some_and(|v| v.is_empty() || v.starts_with('='))
}

/// Whether the argument `arg` is a [`RUNNER_OPTIONS`] flag (see [`is_flag`]).
fn names_runner_option(arg: &str) -> bool {
    RUNNER_OPTIONS.iter().any(|name| is_flag(arg, name))
}

/// What [`translate`] says of a [`RUNNER_OPTIONS`] flag that reaches
/// Gazelle, which does not define it (see [`runner_options`]).
enum RunnerOptions {
    /// The target runs aspect-gazelle's runner, which read one already (see
    /// [`without_runner_options`]).
    Read,
    /// The target runs a binary that reads none, as the string says.
    Unread(String),
    /// Nothing to say: each is reported already, or only what `translate`
    /// makes of the arguments counts.
    Reported,
}

impl RunnerOptions {
    /// Why the flag `name` has no equivalent, after `-{name}: `; None when
    /// it is reported already.
    fn message(&self, name: &str) -> Option<String> {
        match self {
            RunnerOptions::Read => Some(format!(
                "aspect-gazelle's runner reads only one -{name} or --{name}{}, and passes this one on to Gazelle, which does not define it; remove it",
                if name == "progress" {
                    ", without a value"
                } else {
                    ""
                }
            )),
            RunnerOptions::Unread(why) => Some(why.clone()),
            RunnerOptions::Reported => None,
        }
    }
}

/// `args`, the arguments after the command of the target `target`, whose
/// rule `rule` runs the binary `bin`, as Gazelle receives them, with what
/// [`translate`] says of a [`RUNNER_OPTIONS`] flag among them; `read` is
/// what `translate` makes of arguments. aspect-gazelle's runner reads them
/// (see [`without_runner_options`]), and its `-mode` where the rule's script
/// passes none (see [`passes_mode`]); when the rule's `mode` is not written
/// out literally, a `-mode` among `args` is [`Migration::unsupported`],
/// since setup cannot tell which reads it. A binary built with its
/// languages (see [`Binary`]) does not read them, so Gazelle reads one as a
/// flag, or as another flag's value. Of another binary setup cannot tell
/// whether it reads them, so each argument that may be one is
/// [`Migration::unsupported`], wherever it stands, as is a `-mode` the
/// runner may read as its own when `read` makes otherwise of the arguments
/// without it than of the arguments as Gazelle receives them.
fn runner_options(
    rule: &GazelleRule,
    bin: &Binary,
    target: &str,
    args: &[String],
    read: impl Fn(&[String]) -> Migration,
    m: &mut Migration,
) -> (Vec<String>, RunnerOptions) {
    match bin {
        Binary::Runner => {
            let passes = passes_mode(rule);
            if passes.is_none()
                && let Some(a) = args.iter().find(|a| is_flag(a, "mode"))
            {
                m.unsupported.push(format!(
                    "{a}: mode is not written out literally, so setup cannot tell whether aspect-gazelle's runner reads this -mode as its own (as it does when the rule passes none) or passes it on to Gazelle; write mode out"
                ));
            }
            (
                without_runner_options(args, passes != Some(false), m),
                RunnerOptions::Read,
            )
        }
        Binary::Built { what, .. } => (
            args.to_vec(),
            RunnerOptions::Unread(format!(
                "an aspect-gazelle runner option, but {target} runs {what}, which does not read it; remove it"
            )),
        ),
        Binary::Other(why) => {
            for a in args.iter().filter(|a| names_runner_option(a)) {
                m.unsupported.push(format!(
                    "{a}: an aspect-gazelle runner option, but {why}, so setup cannot tell whether the binary {target} runs reads it; remove it"
                ));
            }
            if passes_mode(rule) != Some(true)
                && let Some(a) = args.iter().find(|a| is_flag(a, "mode"))
                && reading(&read(args)) != reading(&read(&without_runners_mode(args)))
            {
                m.unsupported.push(format!(
                    "{a}: aspect-gazelle's runner reads the first -mode as its own wherever it stands when the rule passes none, and Gazelle reads the arguments otherwise, but {why}, so setup cannot tell how the binary {target} runs reads them; set the rule's mode, written out, instead"
                ));
            }
            (args.to_vec(), RunnerOptions::Reported)
        }
    }
}

/// What of a [`Migration`] [`translate`] makes of a rule's arguments.
fn reading(m: &Migration) -> (&[(String, String)], &[String], &[String]) {
    (&m.directives, &m.flags, &m.unsupported)
}

/// Whether the line [`with_directives`] writes for the root directive `key
/// value` reads back as that directive: one line, whose value has no space
/// around it, which the directive's reading trims (see
/// [`crate::directive`]).
fn reads_back(key: &str, value: &str) -> bool {
    let line = format!("# aspect:{key} {value}");
    !line.contains(['\n', '\r'])
        && crate::directive::parse_comment(line.trim_end())
            .is_some_and(|d| d.key == key && d.value == value)
}

/// Sets the `aspect generate` flag `name`, such as `--index`, of `m` to
/// `flag`, a spelling of it with its value, or leaves it to its default
/// when None, in place of what an earlier Gazelle flag set it to, as Go's
/// flag package keeps the last value of a flag given again.
fn set_flag(m: &mut Migration, name: &str, flag: Option<&str>) {
    let at = m
        .flags
        .iter()
        .position(|f| f.split('=').next() == Some(name));
    match (at, flag) {
        (Some(i), Some(f)) => m.flags[i] = f.to_owned(),
        (Some(i), None) => {
            m.flags.remove(i);
        }
        (None, f) => m.flags.extend(f.map(str::to_owned)),
    }
}

/// Adds the root directive `key value` a Gazelle flag becomes to `m`. A
/// flag given again replaces the value of a key that does not add up (see
/// [`ROOT_DIRECTIVES`]), as Go's flag package sets it again. An empty value
/// is a value: `-go_prefix=` sets the prefix, so none is read from
/// `go.mod`. `-proto=default` adds none, since unlike a `proto` directive
/// the flag leaves the mode to be inferred in each directory
/// (`inferProtoMode`), as no flag does.
fn add_directive(m: &mut Migration, key: &str, value: String) {
    if root_directive(key) != Some(RootDirective::AddsUp) {
        m.directives.retain(|(k, _)| k != key);
    }
    if key == "proto" && value == "default" {
        return;
    }
    m.directives.push((key.to_owned(), value));
}

/// The names a BUILD file may have for a Gazelle target with the root
/// directives `directives` of a [`Migration`]: those its `build_file_name`,
/// the rule's `-build_file_name`, lists, or else Gazelle's defaults.
fn build_file_names(directives: &[(String, String)]) -> Vec<String> {
    match directives.iter().find(|(k, _)| k == "build_file_name") {
        Some((_, names)) => names.split(',').map(str::to_owned).collect(),
        None => crate::config::DEFAULT_BUILD_FILE_NAMES
            .map(str::to_owned)
            .to_vec(),
    }
}

/// The entries of the directory `dir`, each by name with whether it is a
/// directory (a symbolic link is not), as Gazelle lists a directory to find
/// its BUILD file. Fails, naming `dir`, when it cannot be listed.
fn entries(dir: &Path) -> Result<Vec<(String, bool)>> {
    let listing_failed = |e: std::io::Error| anyhow::anyhow!("listing {}: {e}", dir.display());
    let mut out = Vec::new();
    for e in fs::read_dir(dir).map_err(listing_failed)? {
        let e = e.map_err(listing_failed)?;
        if let Ok(name) = e.file_name().into_string() {
            out.push((name, e.file_type().map_err(listing_failed)?.is_dir()));
        }
    }
    Ok(out)
}

/// The BUILD file of a directory with `entries`, by name, that Gazelle reads
/// under `names`: the first of them it holds as no directory, as
/// `MatchBuildFile` of bazel-gazelle's `rule` package finds it, or else the
/// first name, under which Gazelle creates it.
fn build_file_among(names: &[String], entries: &[(String, bool)]) -> String {
    crate::rule::match_build_file(Path::new(""), names, entries)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| names[0].clone())
}

/// The root BUILD file of the repository at `root`, by name, that a Gazelle
/// target with the root directives `directives` of a [`Migration`] reads,
/// and setup writes them to: the first of the names its `build_file_name`
/// lists (see [`build_file_names`]) that the root holds, or else the first
/// name, under which Gazelle creates it. A root `build_file_name` directive
/// does not count, as Gazelle reads it from that file. [`migrate`] reports
/// a file `aspect generate` does not read as having no equivalent (see
/// [`root_build_file_problem`]). Fails when the root cannot be listed.
pub fn root_build_file(root: &Path, directives: &[(String, String)]) -> Result<String> {
    Ok(build_file_among(
        &build_file_names(directives),
        &entries(root)?,
    ))
}

/// Why the root BUILD file a Gazelle target reads under its
/// `-build_file_name` (see [`root_build_file`]) is not the one `aspect
/// generate` reads once setup has written it, which is the first of
/// Gazelle's default names the root holds, since `aspect generate` reads
/// `build_file_name` from the root BUILD file's own directives. None when
/// they are one file, as they are without `-build_file_name`. Fails when
/// the root cannot be listed.
fn root_build_file_problem(root: &Path, directives: &[(String, String)]) -> Result<Option<String>> {
    let Some((_, value)) = directives.iter().find(|(k, _)| k == "build_file_name") else {
        return Ok(None);
    };
    let mut entries = entries(root)?;
    let file = build_file_among(&build_file_names(directives), &entries);
    let holds = |entries: &[(String, bool)], name: &str| {
        entries.iter().any(|(n, is_dir)| n == name && !is_dir)
    };
    let target = if holds(&entries, &file) {
        format!("reads the root BUILD file {file}")
    } else {
        entries.push((file.clone(), false));
        format!("creates the root BUILD file {file}")
    };
    let defaults = crate::config::DEFAULT_BUILD_FILE_NAMES.map(str::to_owned);
    let read = build_file_among(&defaults, &entries);
    if read == file {
        return Ok(None);
    }
    let generate = if holds(&entries, &read) {
        format!("reads {read}")
    } else {
        format!("creates {read}")
    };
    Ok(Some(format!(
        "-build_file_name={value}: the target {target}, but aspect generate, which reads only a root {}, {generate}, so they would not read the same root directives: keep one root BUILD file, {}, and list its name first in -build_file_name",
        defaults.join(" or "),
        defaults.join(" or ")
    )))
}

/// Why setup cannot write to the root BUILD file a Gazelle target with the
/// root directives `directives` of a [`Migration`] reads (see
/// [`root_build_file`]) of the repository at `root`, when the root holds no
/// entry of that name but the file system opens a file by it, as a
/// case-insensitive one, such as macOS's by default, opens `build.bazel` as
/// `BUILD.bazel`. Gazelle and `aspect generate` match BUILD file names
/// exactly, so neither reads that file, though Bazel may. None when the root
/// holds the name, or it opens no file, such as a directory, which writing
/// it fails on. Fails when the root cannot be listed.
fn root_build_file_alias(root: &Path, directives: &[(String, String)]) -> Result<Option<String>> {
    let entries = entries(root)?;
    let file = build_file_among(&build_file_names(directives), &entries);
    let opens_file = fs::metadata(root.join(&file)).is_ok_and(|m| !m.is_dir());
    if entries.iter().any(|(n, _)| *n == file) || !opens_file {
        return Ok(None);
    }
    let held = match entries.iter().find(|(n, _)| n.eq_ignore_ascii_case(&file)) {
        Some((n, _)) => format!("holds {n}, which the file system opens as {file}"),
        None => format!("holds a file the file system opens as {file} under another name"),
    };
    Ok(Some(format!(
        "the root {held}, but Gazelle and aspect generate match BUILD file names exactly, so neither reads it as the root BUILD file: rename it to {file}"
    )))
}

/// Why setup cannot create the root BUILD file a Gazelle target with the
/// root directives `directives` of a [`Migration`] reads (see
/// [`root_build_file`]) of the repository at `root`: Bazel would read the
/// new file in place of the root BUILD file it reads now, and the root
/// package would lose its targets. Bazel opens `BUILD.bazel`, else `BUILD`,
/// as a file of the file system, so a `BUILD` file Gazelle's names leave
/// out (such as under `-build_file_name=BUILD.bazel`), or a `build` file a
/// case-insensitive file system opens as `BUILD`, is the one it reads until
/// setup creates `BUILD.bazel`. None when the root holds that name, which
/// setup writes to, or the file system opens something by it (see
/// [`root_build_file_alias`]). Fails when the root cannot be listed.
fn root_build_file_shadow(root: &Path, directives: &[(String, String)]) -> Result<Option<String>> {
    let entries = entries(root)?;
    let file = build_file_among(&build_file_names(directives), &entries);
    if entries.iter().any(|(n, _)| *n == file) || fs::metadata(root.join(&file)).is_ok() {
        return Ok(None);
    }
    let bazel = crate::config::DEFAULT_BUILD_FILE_NAMES;
    let Some(created) = bazel.iter().position(|n| *n == file) else {
        return Ok(None);
    };
    let Some(read) = bazel
        .iter()
        .position(|n| fs::metadata(root.join(n)).is_ok_and(|m| m.is_file()))
        .filter(|&read| read > created)
        .map(|read| bazel[read])
    else {
        return Ok(None);
    };
    let (held, it) = match entries.iter().find(|(n, _)| n.eq_ignore_ascii_case(read)) {
        Some((n, _)) if n == read => (n.clone(), n.as_str()),
        Some((n, _)) => (
            format!("{n}, which the file system opens as {read},"),
            n.as_str(),
        ),
        None => (
            format!("a file the file system opens as {read} under another name"),
            "it",
        ),
    };
    Ok(Some(format!(
        "Bazel reads {held} as the root BUILD file, but the root holds no {file}, so setup would create {file}, which Bazel reads in its place, and the root package would lose its targets: rename {it} to {file}"
    )))
}

/// Of `directives`, the root directives of a [`Migration`], those the root
/// BUILD file `text` (at `path` in the repository at `root`) leaves for
/// setup to write, and a note for each other it leaves out with a value
/// other than the rule's (see [`same_value`]). A key that holds one value
/// (see [`ROOT_DIRECTIVES`]) is left out when the root already sets it: in
/// Gazelle a root directive replaces the rule's value. What counts is the
/// last directive of the key among the file's, and the lines of the
/// `directive_file`s it names in their place, under `# gazelle:` or
/// `# aspect:` (only `# aspect:` for an [`RootDirective::AspectOnly`] key),
/// with a value Gazelle accepts. The note names the key, the root's value
/// and the rule's, and says whether Gazelle ran with the root's value: it
/// reads only `# gazelle:` lines, and of a `directive_file` only one a
/// `# gazelle:` line names. Fails when `text` does not parse, when a
/// `directive_file` it names cannot be read or does not parse, and when a
/// key is not in [`ROOT_DIRECTIVES`], since setup cannot tell whether the
/// root's value replaces the rule's.
pub fn not_overridden_by_root(
    root: &Path,
    path: &str,
    text: &str,
    directives: &[(String, String)],
    profile: &bazel_starlark::Profile,
) -> Result<(Vec<(String, String)>, Vec<String>)> {
    use crate::directive::{self, Prefix};
    let parsed = starlark_cst::parse_with(path, text, profile.features)
        .map_err(|e| anyhow::anyhow!("{path}: {e}"))?;
    let mut set: Vec<(directive::Directive, String, bool)> = Vec::new();
    for d in directive::parse_stmts(&parsed.stmts) {
        if d.key != "directive_file" {
            let gazelle_reads = d.prefix == Prefix::Gazelle;
            set.push((d, path.to_owned(), gazelle_reads));
            continue;
        }
        let file = root.join(&d.value);
        let lines = fs::read_to_string(&file)
            .map_err(|e| e.to_string())
            .and_then(|t| directive::parse_file_lines(&t))
            .map_err(|e| anyhow::anyhow!("reading {}, a directive_file of {path}: {e}", d.value))?;
        let from = format!("{} (a directive_file of {path})", d.value);
        let gazelle_file = d.prefix == Prefix::Gazelle;
        set.extend(lines.into_iter().map(|l| {
            let gazelle_reads = gazelle_file && l.prefix == Prefix::Gazelle;
            (l, from.clone(), gazelle_reads)
        }));
    }
    let mut kept = Vec::new();
    let mut notes = Vec::new();
    for (key, value) in directives {
        let Some(kind) = root_directive(key) else {
            bail!(
                "setup cannot tell whether a root {key} directive replaces the value the rule gives it or adds to it, so it cannot write {key} {value:?}"
            );
        };
        let counts = |d: &directive::Directive| match kind {
            RootDirective::AddsUp => false,
            RootDirective::Replaces { accepts } => {
                accepts.is_none_or(|a| a.contains(&d.value.as_str()))
            }
            RootDirective::AspectOnly => d.prefix == Prefix::Aspect,
        };
        let Some((d, from, gazelle_reads)) =
            set.iter().rev().find(|(d, ..)| d.key == *key && counts(d))
        else {
            kept.push((key.clone(), value.clone()));
            continue;
        };
        if same_value(key, &d.value, value) {
            continue;
        }
        let line = format!("# {}{key} {}", d.prefix.as_str(), d.value);
        let line = line.trim_end();
        notes.push(if *gazelle_reads {
            format!(
                "{from} sets `{line}`, which takes the place of the rule's {key} {value:?} in Gazelle, so setup leaves that out"
            )
        } else {
            format!(
                "{from} sets `{line}`, so setup leaves out the rule's {key} {value:?}, which Gazelle runs with, as it reads no # aspect: directives; set the directive to {value:?} to keep that"
            )
        });
    }
    Ok((kept, notes))
}

/// Whether `a` and `b` are the same value of the root directive `key`: of
/// a boolean flag's directive (see [`FLAGS`]), the same truth when both are
/// spellings [`parse_bool`] reads, as Gazelle and `aspect generate` read
/// them; else the same string.
fn same_value(key: &str, a: &str, b: &str) -> bool {
    let boolean = FLAGS.iter().any(|(_, arity, flag)| {
        *arity == Arity::Bool
            && matches!(flag, Flag::Directive { directive, .. } if *directive == key)
    });
    match (parse_bool(a), parse_bool(b)) {
        (Some(x), Some(y)) if boolean => x == y,
        _ => a == b,
    }
}

/// Those of `directives` the root BUILD file `text` (at `path`) does not
/// have yet, with the same value (see [`same_value`]), under a prefix
/// `aspect generate` reads the key under: either, but only `# aspect:` for
/// an [`RootDirective::AspectOnly`] key. [`with_directives`] adds them.
/// Fails when `text` does not parse under `profile`.
pub fn missing_directives(
    path: &str,
    text: &str,
    directives: &[(String, String)],
    profile: &bazel_starlark::Profile,
) -> Result<Vec<(String, String)>> {
    let parsed = starlark_cst::parse_with(path, text, profile.features)
        .map_err(|e| anyhow::anyhow!("{path}: {e}"))?;
    Ok(missing_from(&parsed, directives))
}

/// Those of `directives` the parsed BUILD file `parsed` does not have (see
/// [`missing_directives`]).
fn missing_from(
    parsed: &starlark_cst::File,
    directives: &[(String, String)],
) -> Vec<(String, String)> {
    use crate::directive::Prefix;
    let existing = crate::directive::parse_stmts(&parsed.stmts);
    let has = |k: &str, v: &str| {
        let aspect_only = root_directive(k) == Some(RootDirective::AspectOnly);
        existing.iter().any(|d| {
            d.key == k && same_value(k, &d.value, v) && (!aspect_only || d.prefix == Prefix::Aspect)
        })
    };
    directives
        .iter()
        .filter(|(k, v)| !has(k, v))
        .cloned()
        .collect()
}

/// The root BUILD file `text` with `# aspect:` lines for those of
/// `directives` it does not have yet (see [`missing_directives`]), after
/// its last top-level `load`, or first when it has none (`# aspect:key`
/// for an empty value), its lines ending as `text`'s do ([`line_ending`]);
/// None when it has them all. Setup passes the
/// directives [`not_overridden_by_root`] keeps. When `text` is formatted
/// under `profile`, so is the result. Fails when `text` does not parse.
pub fn with_directives(
    path: &str,
    text: &str,
    directives: &[(String, String)],
    profile: &bazel_starlark::Profile,
) -> Result<Option<String>> {
    let parsed = starlark_cst::parse_with(path, text, profile.features)
        .map_err(|e| anyhow::anyhow!("{path}: {e}"))?;
    let missing = missing_from(&parsed, directives);
    if missing.is_empty() {
        return Ok(None);
    }
    let after_line = parsed
        .stmts
        .iter()
        .filter(|s| matches!(s, Expr::Load(_)))
        .map(|s| s.span().1.line)
        .max()
        .unwrap_or(0) as usize;
    let eol = line_ending(text);
    let mut block = String::new();
    for (k, v) in missing {
        let line = format!("# aspect:{k} {v}");
        block.push_str(line.trim_end());
        block.push_str(eol);
    }
    let mut out = String::new();
    let mut lines = text.split_inclusive('\n');
    for _ in 0..after_line {
        out.push_str(lines.next().unwrap_or(""));
    }
    if after_line > 0 {
        if !out.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(eol);
    }
    out.push_str(&block);
    let rest: String = lines.collect();
    if !rest.is_empty() && !rest.starts_with('\n') && !rest.starts_with("\r\n") {
        out.push_str(eol);
    }
    out.push_str(&rest);
    let formatted = bazel_starlark::format_with(path, text.as_bytes(), profile).ok();
    if formatted.as_deref() == Some(text.as_bytes()) {
        let again = bazel_starlark::format_with(path, out.as_bytes(), profile)
            .map_err(|e| anyhow::anyhow!("{path}: {e}"))?;
        out = String::from_utf8(again).expect("the formatter writes UTF-8");
    }
    Ok(Some(out))
}

/// The name of the root `MODULE.aspect` call that sets the order generate
/// languages run in.
pub const LANGUAGE_ORDER_CALL: &str = "generate_language_order";

/// `text`, a root `MODULE.aspect`, with its `generate_language_order` call
/// listing `order`: the existing call replaced in place, or a call added at
/// the end ([`with_call_appended`]), its lines ending as `text`'s do
/// ([`line_ending`]). None when the call lists `order` already. Fails when
/// `text` does not parse. The names are generate language names, which
/// `generate.language` holds to `[a-z][a-z0-9_]*`, so each is written between
/// plain double quotes.
pub fn with_language_order(text: &str, order: &[String]) -> Result<Option<String>> {
    let parsed = starlark_cst::parse("MODULE.aspect", text)
        .map_err(|e| anyhow::anyhow!("MODULE.aspect: {e}"))?;
    let eol = line_ending(text);
    let mut call = format!("{LANGUAGE_ORDER_CALL}([{eol}");
    for name in order {
        call.push_str(&format!("    \"{name}\",{eol}"));
    }
    call.push_str("])");
    let existing = parsed.stmts.iter().find(|s| {
        s.as_call()
            .is_some_and(|c| c.function_name().as_deref() == Some(LANGUAGE_ORDER_CALL))
    });
    if let Some(stmt) = existing {
        let c = stmt.as_call().expect("found as a call");
        if c.list.len() == 1 && eval_list(&c.list[0], None).as_deref() == Some(order) {
            return Ok(None);
        }
        let (start, end) = stmt.span();
        let (start, end) = (start.byte as usize, end.byte as usize);
        return Ok(Some(format!("{}{call}{}", &text[..start], &text[end..])));
    }
    Ok(Some(with_call_appended(text, &call)))
}

/// `text`, a root `MODULE.aspect`, with `call` added at its end, after a
/// blank line unless `text` is empty, and ending its last line. Every line
/// it adds ends as `text`'s lines do ([`line_ending`]), those of `call`
/// too, whose own lines may end in `\n` or `\r\n`.
pub fn with_call_appended(text: &str, call: &str) -> String {
    let eol = line_ending(text);
    let mut out = text.to_owned();
    if !out.is_empty() {
        if !out.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(eol);
    }
    out.push_str(&call.replace("\r\n", "\n").replace('\n', eol));
    out.push_str(eol);
    out
}

/// How the lines of `text` end: `\r\n` when its first line does, else
/// `\n`, also for text of one line.
fn line_ending(text: &str) -> &'static str {
    match text.find('\n') {
        Some(i) if text[..i].ends_with('\r') => "\r\n",
        _ => "\n",
    }
}

/// The `MODULE.aspect` functions that declare an AXL module dependency.
const DEP_CALLS: [&str; 2] = ["axl_local_dep", "axl_archive_dep"];

/// The flag of a [`DEP_CALLS`] call that adds the dependency's generate
/// languages to those `aspect generate` runs.
const AUTO_USE_GENERATE_LANGUAGES: &str = "auto_use_generate_languages";

/// `text`, a root `MODULE.aspect`, with `auto_use_generate_languages = True`
/// added to the top-level `axl_local_dep` or `axl_archive_dep` call whose
/// `name` is written `dep`, editing that call alone: a line before its `)`
/// when the `)` stands on a line of its own, indented as the call's last
/// argument (which gets a comma when none follows it, past comments) and
/// ending as that argument's line ends (`\n` or `\r\n`), or else right
/// after that argument. Unchanged when the call sets the flag `True`
/// already.
///
/// Fails, saying to set the flag by hand, when no such call declares `dep`
/// (a macro, a loop or a `name` that is not written out makes it), when
/// arguments not passed by keyword may set the flag, when the call sets it to
/// a value that is not written out, and when it sets it `False`: that is the
/// root's own choice not to run the dependency's languages, which setup does
/// not overturn. Fails too when `text` does not parse, or the edit would not
/// leave the call with the flag set.
pub fn with_auto_use_generate_languages(text: &str, dep: &str) -> Result<String> {
    let flag = AUTO_USE_GENERATE_LANGUAGES;
    let find = |parsed: &'_ starlark_cst::File| -> Option<CallExpr> {
        parsed
            .calls()
            .find(|c| {
                c.function_name()
                    .is_some_and(|f| DEP_CALLS.contains(&f.as_str()))
                    && c.kwarg("name").and_then(Expr::as_str) == Some(dep)
            })
            .cloned()
    };
    let parsed = starlark_cst::parse("MODULE.aspect", text)
        .map_err(|e| anyhow::anyhow!("MODULE.aspect: {e}"))?;
    let Some(call) = find(&parsed) else {
        bail!(
            "MODULE.aspect declares the dependency `{dep}` other than with a top-level axl_local_dep or axl_archive_dep call whose name is written out, so setup cannot set {flag} = True on it; set it yourself"
        );
    };
    let function = call.function_name().unwrap_or_default();
    match call.kwarg(flag) {
        Some(Expr::Ident(i)) if i.name == "True" => return Ok(text.to_owned()),
        Some(Expr::Ident(i)) if i.name == "False" => bail!(
            "the {function} of `{dep}` in MODULE.aspect sets {flag} = False, which setup does not overturn; set it to True to run its languages"
        ),
        Some(_) => bail!(
            "the {function} of `{dep}` in MODULE.aspect sets {flag} to a value that is not written out, so setup cannot tell whether it is True; set it to True"
        ),
        None if call.positional().next().is_some() => bail!(
            "arguments of the {function} of `{dep}` in MODULE.aspect not passed by keyword may set {flag}, so setup does not add it; set {flag} = True yourself"
        ),
        None => {}
    }
    let last = call.list.last().expect("the call names the dependency");
    let (arg_start, arg_end) = last.span();
    let (arg_start, arg_end) = (arg_start.byte as usize, arg_end.byte as usize);
    let close = call.end.pos.byte as usize;
    let close_line = text[..close].rfind('\n').map_or(0, |i| i + 1);
    let mut out = String::with_capacity(text.len() + flag.len() + 16);
    if close_line > arg_end && text[close_line..close].trim().is_empty() {
        let arg_line = text[..arg_start].rfind('\n').map_or(0, |i| i + 1);
        let indent: String = text[arg_line..arg_start]
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let eol = if text[..close_line].ends_with("\r\n") {
            "\r\n"
        } else {
            "\n"
        };
        out.push_str(&text[..arg_end]);
        if !comma_follows(&text[arg_end..close]) {
            out.push(',');
        }
        out.push_str(&text[arg_end..close_line]);
        out.push_str(&format!("{indent}{flag} = True,{eol}"));
        out.push_str(&text[close_line..]);
    } else {
        out.push_str(&text[..arg_end]);
        out.push_str(&format!(", {flag} = True"));
        out.push_str(&text[arg_end..]);
    }
    let edited = starlark_cst::parse("MODULE.aspect", &out)
        .ok()
        .and_then(|p| find(&p))
        .is_some_and(|c| matches!(c.kwarg(flag), Some(Expr::Ident(i)) if i.name == "True"));
    if !edited {
        bail!(
            "setup cannot add {flag} = True to the {function} of `{dep}` in MODULE.aspect as it is written; set it yourself"
        );
    }
    Ok(out)
}

/// Whether `rest`, the text after a call's argument, starts with a `,` once
/// blanks, line breaks and comments are skipped.
fn comma_follows(mut rest: &str) -> bool {
    loop {
        rest = rest.trim_start();
        match rest.strip_prefix('#') {
            Some(comment) => rest = comment.split_once('\n').map_or("", |(_, r)| r),
            None => return rest.starts_with(','),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    /// [`migrate`], leaving out what stops setup over the release whose
    /// default languages the rule runs (see [`defaults_problem`]), for tests
    /// of its other stops whose rules run bazel-gazelle's own binary or
    /// aspect-gazelle's defaults.
    fn migrate_listing(root: &Path, target: &str) -> Result<Migration> {
        let mut m = migrate(root, target)?;
        m.unsupported
            .retain(|u| !u.contains(", which change across "));
        Ok(m)
    }

    /// A root `MODULE.bazel` that takes bazel-gazelle and aspect-gazelle's
    /// prebuilt module at releases whose default languages setup knows.
    const MODULE_BAZEL: &str = "module(name = \"m\")\nbazel_dep(name = \"gazelle\", version = \"0.54.0\")\nbazel_dep(name = \"aspect_gazelle_prebuilt\", version = \"0.0.30\")\n";

    fn strings(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn reads_gazelle_rules_like_the_runner_script() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "BUILD.bazel",
            r#"
load("@gazelle//:def.bzl", "DEFAULT_LANGUAGES")
gazelle_binary(name = "bin", languages = DEFAULT_LANGUAGES + ["@rules_python_gazelle_plugin//python"])
gazelle(name = "gazelle", gazelle = ":bin", prefix = "example.com/m", extra_args = ["-exclude", "x"])
gazelle(name = "args", args = ["fix", "-index=false"])
alias(name = "g", actual = ":gazelle")
alias(name = "a", actual = ":b")
alias(name = "b", actual = "//:a")
"#,
        );
        assert_eq!(
            find_rule(root, "", "a").unwrap_err().to_string(),
            "BUILD.bazel: b is an alias that leads back to itself"
        );
        let rule = find_rule(root, "", "g").unwrap();
        assert_eq!(
            languages(root, "", &rule).unwrap(),
            ["visibility", "proto", "go", "python"]
        );
        assert_eq!(
            runner_args(&rule, &strings(&["-mode=diff"])),
            [
                "update",
                "-go_prefix",
                "example.com/m",
                "-exclude",
                "x",
                "-mode=diff"
            ]
        );
        let rule = find_rule(root, "", "args").unwrap();
        assert_eq!(
            runner_args(&rule, &[]),
            ["update", "fix", "-index=false"],
            "bazel-gazelle's gazelle passes args as extra_args"
        );
        assert_eq!(
            runner_args(&rule, &strings(&["fix", "-r=false"])),
            ["fix", "-r=false"]
        );
        assert!(find_rule(root, "", "nope").is_err());
    }

    /// A target of the main repository may be written after `@//`, `@@//`
    /// or the root module's name, as Bazel reads it; a relative label, or
    /// one of another repository, is refused.
    #[test]
    fn splits_labels_of_the_main_repository() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "MODULE.bazel", MODULE_BAZEL);
        let pair = |p: &str, n: &str| (p.to_owned(), n.to_owned());
        for (label, want) in [
            ("//tools:gazelle", pair("tools", "gazelle")),
            ("@//tools:gazelle", pair("tools", "gazelle")),
            ("@@//:gazelle", pair("", "gazelle")),
            ("@m//tools:gazelle", pair("tools", "gazelle")),
            ("//tools/gazelle", pair("tools/gazelle", "gazelle")),
        ] {
            assert_eq!(split_label(root, label).unwrap(), want, "{label}");
        }
        for label in [
            ":gazelle",
            "@other//:gazelle",
            "@@m//:gazelle",
            "@@+//:gazelle",
            "tools:gazelle",
            "//:",
        ] {
            assert_eq!(
                split_label(root, label).unwrap_err().to_string(),
                format!(
                    "target {label:?} is no absolute label of this repository: write it as //<package>:<name>"
                )
            );
        }
    }

    /// An alias's `actual` is read as a label, so one of this package
    /// written without `:`, after `@//` or after the root module's name is
    /// local; one not written out literally, or a macro named `alias`, is
    /// not an alias setup follows.
    #[test]
    fn follows_local_aliases_as_bazel_reads_their_labels() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "MODULE.bazel", MODULE_BAZEL);
        write(
            root,
            "BUILD.bazel",
            r#"
load("//tools:defs.bzl", wrapped = "alias")
gazelle(name = "gazelle", prefix = "example.com/m")
alias(name = "bare", actual = "gazelle")
alias(name = "main", actual = "@//:bare")
alias(name = "named", actual = "@m//:main")
alias(name = "picked", actual = select({"//conditions:default": ":gazelle"}))
alias(name = "far", actual = "//tools:gazelle")
wrapped(name = "macro", actual = ":gazelle")
"#,
        );
        for name in ["bare", "main", "named"] {
            let rule = find_rule(root, "", name).unwrap();
            assert_eq!(rule.kind, "gazelle", "{name}");
            assert_eq!(rule.strings["prefix"], "example.com/m", "{name}");
        }
        assert_eq!(
            find_rule(root, "", "picked").unwrap_err().to_string(),
            "BUILD.bazel: picked is an alias whose actual is not written out literally, so setup cannot tell which rule it names; name that rule itself"
        );
        assert_eq!(
            find_rule(root, "", "far").unwrap_err().to_string(),
            "BUILD.bazel: far is an alias of //tools:gazelle, outside the package, which setup does not follow; name //tools:gazelle itself"
        );
        assert_eq!(
            migrate(root, "//:macro").unwrap_err().to_string(),
            "//:macro is an alias loaded from //tools:defs.bzl, which setup does not read: name a gazelle or gazelle_test rule of bazel-gazelle, or an aspect_gazelle or aspect_gazelle_runner of aspect-gazelle"
        );
    }

    /// An `aspect_gazelle` macro makes its `.check` sibling only when its
    /// `with_check` is `True`.
    #[test]
    fn reads_the_check_sibling_only_when_the_macro_makes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "BUILD.bazel",
            r#"
aspect_gazelle(name = "on", languages = ["js"], with_check = True)
aspect_gazelle(name = "off", languages = ["js"], with_check = False)
aspect_gazelle(name = "unset", languages = ["js"])
aspect_gazelle(name = "opaque", languages = ["js"], with_check = CHECK)
aspect_gazelle(name = "kwargs", languages = ["js"], **KW)
aspect_gazelle(name = "kwargs_unset", languages = ["js"], with_check = False, **KW)
"#,
        );
        assert_eq!(
            find_rule(root, "", "on.check").unwrap().kind,
            "aspect_gazelle"
        );
        for name in ["off", "unset"] {
            assert_eq!(
                find_rule(root, "", &format!("{name}.check"))
                    .unwrap_err()
                    .to_string(),
                format!("BUILD.bazel: no rule named \"{name}.check\"")
            );
        }
        assert_eq!(
            find_rule(root, "", "opaque.check").unwrap_err().to_string(),
            "BUILD.bazel: with_check of opaque is not written out literally, so setup cannot tell whether opaque.check exists; write it out"
        );
        assert_eq!(
            find_rule(root, "", "kwargs.check").unwrap_err().to_string(),
            "BUILD.bazel: arguments of kwargs not passed by keyword may set its with_check, so setup cannot tell whether kwargs.check exists; pass with_check by keyword, written out"
        );
        assert_eq!(
            find_rule(root, "", "kwargs_unset.check")
                .unwrap_err()
                .to_string(),
            "BUILD.bazel: no rule named \"kwargs_unset.check\""
        );
    }

    #[test]
    fn reads_aspect_gazelle_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "tools/BUILD.bazel",
            "aspect_gazelle(languages = [\"starlark\", \"js\"], command = \"fix\", with_check = True)\n",
        );
        write(
            root,
            "BUILD",
            "gazelle(name = \"gazelle\", gazelle = \"@multitool//tools/gazelle\", env = {\"ENABLE_LANGUAGES\": \",\".join([\"go\", \"python\"])})\n",
        );
        let rule = find_rule(root, "tools", "gazelle.check").unwrap();
        assert_eq!(languages(root, "tools", &rule).unwrap(), ["bzl", "js"]);
        write(
            root,
            "named/BUILD.bazel",
            "aspect_gazelle(name = NAME, languages = [\"js\"])\n",
        );
        assert!(find_rule(root, "named", "gazelle").is_err());
        assert_eq!(runner_args(&rule, &[]), ["fix"]);
        let rule = find_rule(root, "", "gazelle").unwrap();
        assert_eq!(languages(root, "", &rule).unwrap(), ["go", "python"]);
    }

    #[test]
    fn reads_the_orion_extension_files_a_rule_runs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "MODULE.bazel", MODULE_BAZEL);
        write(
            root,
            "tools/BUILD.bazel",
            "aspect_gazelle(name = \"gazelle\", languages = [\"js\"], extensions = [\"//ext:a.axl\", \":b.axl\", \"c.axl\", \"//:d.axl\", \"@//ext:e.axl\", \"@@//ext:f.axl\", \"@other//:g.axl\"])\n",
        );
        write(
            root,
            "BUILD.bazel",
            "gazelle(name = \"gazelle\", gazelle = \"@multitool//tools/gazelle\", env = {\"ENABLE_LANGUAGES\": \"js\", \"ORION_EXTENSIONS\": \"ext/a.axl,ext/b.axl\"})\n",
        );
        let m = migrate(root, "//tools:gazelle").unwrap();
        assert_eq!(
            m.extension_files,
            [
                "ext/a.axl",
                "tools/b.axl",
                "tools/c.axl",
                "d.axl",
                "ext/e.axl",
                "ext/f.axl"
            ]
        );
        assert_eq!(m.extension_files_from, "extensions");
        assert_eq!(m.unsupported.len(), 1, "{:?}", m.unsupported);
        assert!(
            m.unsupported[0].starts_with("extensions @other//:g.axl: a file of another repository"),
            "{:?}",
            m.unsupported
        );
        let m = migrate(root, "//:gazelle").unwrap();
        assert_eq!(m.extension_files, ["ext/a.axl", "ext/b.axl"]);
        assert_eq!(m.extension_files_from, "ORION_EXTENSIONS");
        assert!(m.unsupported.is_empty(), "{:?}", m.unsupported);
    }

    /// An `aspect_gazelle` rule runs the files of its `extensions` alone, as
    /// `$(rootpath)` reads them: a label with the root module's name is of
    /// the main repository, a package label names its default target, and a
    /// local `alias` or one-file `filegroup` names its file. An
    /// `ORION_EXTENSIONS` entry in its `env` is one its macro replaces.
    #[test]
    fn follows_extension_labels_to_their_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "MODULE.bazel", MODULE_BAZEL);
        write(root, "ext/h.axl", "");
        write(
            root,
            "ext/BUILD.bazel",
            "filegroup(name = \"one\", srcs = [\"h.axl\"])\nfilegroup(name = \"many\", srcs = [\"h.axl\", \"i.axl\"])\nalias(name = \"loop\", actual = \":loop\")\n",
        );
        write(
            root,
            "tools/BUILD.bazel",
            "alias(name = \"al\", actual = \"//ext:one\")\naspect_gazelle(name = \"gazelle\", languages = [\"js\"], extensions = [\"@m//ext:h.axl\", \"//ext\", \":al\"])\naspect_gazelle(name = \"plain\", languages = [\"js\"], env = {\"ORION_EXTENSIONS\": \"x.axl\"})\n",
        );
        let m = migrate(root, "//tools:gazelle").unwrap();
        assert_eq!(m.extension_files, ["ext/h.axl", "ext/ext", "ext/h.axl"]);
        assert!(m.unsupported.is_empty(), "{:?}", m.unsupported);
        let m = migrate(root, "//tools:plain").unwrap();
        assert!(m.extension_files.is_empty(), "{:?}", m.extension_files);
        assert_eq!(m.extension_files_from, "extensions");
    }

    /// The extension labels of an `aspect_gazelle` rule in a repository at
    /// `root`, migrated: the files found and what has no equivalent.
    fn extension_files_of(root: &Path, extensions: &[&str]) -> (Vec<String>, Vec<String>) {
        let list = extensions
            .iter()
            .map(|e| format!("{e:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        write(
            root,
            "tools/BUILD",
            &format!(
                "aspect_gazelle(name = \"gazelle\", languages = [\"js\"], extensions = [{list}])\n"
            ),
        );
        let m = migrate(root, "//tools:gazelle").unwrap();
        (m.extension_files, m.unsupported)
    }

    /// A rule shadows a file of its name, as in Bazel, in a package whose
    /// BUILD file is `BUILD` as much as `BUILD.bazel`; a rule setup cannot
    /// follow to one file (an alias of a `select`, a filegroup of several
    /// sources or a `glob`, another rule, a cycle, a macro named
    /// `filegroup`) has no equivalent, and so
    /// has an alias into another repository, rather than naming the path of
    /// the label.
    #[test]
    fn extension_labels_name_rules_before_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "MODULE.bazel", MODULE_BAZEL);
        for f in ["ext/h.axl", "ext/shadowed.axl", "plain/p.axl"] {
            write(root, f, "");
        }
        write(
            root,
            "ext/BUILD",
            "filegroup(name = \"shadowed.axl\", srcs = [\":h.axl\"])\nfilegroup(name = \"many\", srcs = [\"h.axl\", \"i.axl\"])\nfilegroup(name = \"globbed\", srcs = glob([\"*.axl\"]))\nalias(name = \"picked\", actual = select({\"//conditions:default\": \":h.axl\"}))\ngenrule(name = \"gen\", outs = [\"gen.axl\"], cmd = \"touch $@\")\nalias(name = \"a\", actual = \":b\")\nalias(name = \"b\", actual = \"//ext:a\")\nalias(name = \"far\", actual = \"@other//:x.axl\")\n",
        );
        write(root, "plain/BUILD.bazel", "");
        write(
            root,
            "wrapped/BUILD.bazel",
            "load(\"//:defs.bzl\", \"filegroup\")\nfilegroup(name = \"one\", srcs = [\"//ext:h.axl\"])\n",
        );
        let (files, unsupported) = extension_files_of(
            root,
            &["//ext:shadowed.axl", "//plain:p.axl", "//missing:m.axl"],
        );
        assert_eq!(files, ["ext/h.axl", "plain/p.axl", "missing/m.axl"]);
        assert!(unsupported.is_empty(), "{unsupported:?}");
        let unfollowed = [
            "//ext:many",
            "//ext:globbed",
            "//ext:picked",
            "//ext:gen",
            "//ext:a",
            "//wrapped:one",
        ];
        let (files, unsupported) = extension_files_of(root, &unfollowed);
        assert!(files.is_empty(), "{files:?}");
        assert_eq!(unsupported.len(), unfollowed.len(), "{unsupported:?}");
        for (u, label) in unsupported.iter().zip(unfollowed) {
            assert!(
                u.starts_with(&format!(
                    "extensions {label}: names a rule setup cannot follow to one file"
                )),
                "{u}"
            );
        }
        let (files, unsupported) = extension_files_of(root, &["//ext:far"]);
        assert!(files.is_empty(), "{files:?}");
        assert!(
            unsupported[0].starts_with("extensions //ext:far: a file of another repository"),
            "{unsupported:?}"
        );
    }

    /// A label after a single `@` is of the main repository by the root
    /// module's apparent name (its `repo_name` over its `name`) or the
    /// WORKSPACE file's name; a canonical `@@<name>` never is.
    #[test]
    fn extension_labels_name_the_main_repository_as_bazel_does() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "MODULE.bazel",
            "module(name = \"m\", repo_name = \"r\")\n",
        );
        write(root, "WORKSPACE", "workspace(name = \"w\")\n");
        let (files, unsupported) = extension_files_of(
            root,
            &[
                "@r//:a.axl",
                "@w//:b.axl",
                "@m//:c.axl",
                "@@r//:d.axl",
                "@@//:e.axl",
            ],
        );
        assert_eq!(files, ["a.axl", "b.axl", "e.axl"]);
        assert_eq!(unsupported.len(), 2, "{unsupported:?}");
        assert!(unsupported[0].starts_with("extensions @m//:c.axl: a file of another repository"));
        assert!(unsupported[1].starts_with("extensions @@r//:d.axl: a file of another repository"));

        fs::remove_file(root.join("MODULE.bazel")).unwrap();
        let (files, unsupported) = extension_files_of(root, &["@w//:b.axl", "@r//:a.axl"]);
        assert_eq!(files, ["b.axl"]);
        assert_eq!(unsupported.len(), 1, "{unsupported:?}");
    }

    /// The prebuilt runner expands `$(rootpath)`, `$(execpath)` and
    /// `$(location)` in `env`, so an `ORION_EXTENSIONS` entry of one runs the
    /// label's file; one that is not written out literally has no
    /// equivalent, nor has a non-literal `extensions`.
    #[test]
    fn reads_orion_extensions_entries_as_the_runner_expands_them() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "MODULE.bazel", MODULE_BAZEL);
        write(
            root,
            "ext/BUILD.bazel",
            "alias(name = \"al\", actual = \":h.axl\")\n",
        );
        write(
            root,
            "tools/BUILD.bazel",
            "aspect_gazelle_runner(name = \"gazelle\", env = {\"ENABLE_LANGUAGES\": \"js\", \"ORION_EXTENSIONS\": \"$(rootpath //ext:al),$(location :a.axl),$(execpath @m//:b.axl),c.axl,$(rootpath @x//:d.axl)\"})\ngazelle(name = \"opaque\", gazelle = \"@multitool//tools/gazelle\", env = {\"ENABLE_LANGUAGES\": \"js\", \"ORION_EXTENSIONS\": EXTS, \"GOPROXY\": PROXY})\ngazelle(name = \"opaque_env\", env = ENV)\naspect_gazelle(name = \"opaque_extensions\", languages = [\"js\"], extensions = EXTS, env = {\"ORION_EXTENSIONS\": EXTS})\n",
        );
        let m = migrate(root, "//tools:gazelle").unwrap();
        assert_eq!(
            m.extension_files,
            ["ext/h.axl", "tools/a.axl", "b.axl", "c.axl"]
        );
        assert_eq!(m.unsupported.len(), 1, "{:?}", m.unsupported);
        assert!(
            m.unsupported[0].starts_with(
                "ORION_EXTENSIONS $(rootpath @x//:d.axl): a file of another repository"
            ),
            "{:?}",
            m.unsupported
        );
        let m = migrate(root, "//tools:opaque").unwrap();
        assert_eq!(
            m.unsupported,
            [
                "env GOPROXY: aspect generate reads no environment",
                "env ORION_EXTENSIONS: not written out literally, so setup cannot read it; write it out",
            ]
        );
        let m = migrate(root, "//tools:opaque_env").unwrap();
        assert_eq!(
            m.unsupported,
            ["env: not a literal dict of strings, so setup cannot read it; write it out"]
        );
        let m = migrate(root, "//tools:opaque_extensions").unwrap();
        assert_eq!(
            m.unsupported,
            [
                "extensions: not a literal list of labels, so setup cannot tell which files the rule runs; write the labels out"
            ]
        );
    }

    /// bazel-gazelle's `DEFAULT_LANGUAGES` is that list only in a
    /// `gazelle_binary`'s `languages`, and aspect-gazelle's only in an
    /// `aspect_gazelle` macro's, each only when the BUILD file loads it from
    /// the `def.bzl` that defines it, under any name.
    #[test]
    fn reads_default_languages_only_where_its_module_defines_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "a/BUILD.bazel",
            "load(\"@bazel_gazelle//:def.bzl\", LANGS = \"DEFAULT_LANGUAGES\")\ngazelle_binary(name = \"bin\", languages = LANGS)\ngazelle(name = \"gazelle\", gazelle = \":bin\")\n",
        );
        let rule = find_rule(root, "a", "gazelle").unwrap();
        assert_eq!(
            languages(root, "a", &rule).unwrap(),
            ["visibility", "proto", "go"]
        );
        write(
            root,
            "b/BUILD.bazel",
            "load(\"//:defs.bzl\", \"DEFAULT_LANGUAGES\")\ngazelle_binary(name = \"bin\", languages = DEFAULT_LANGUAGES)\ngazelle(name = \"gazelle\", gazelle = \":bin\")\n",
        );
        let rule = find_rule(root, "b", "gazelle").unwrap();
        let err = languages(root, "b", &rule).unwrap_err().to_string();
        assert!(
            err.starts_with(":bin (a gazelle_binary): languages is not written out literally"),
            "{err}"
        );
        write(
            root,
            "c/BUILD.bazel",
            "load(\"@gazelle//:def.bzl\", \"DEFAULT_LANGUAGES\")\ngazelle(name = \"gazelle\", extra_args = DEFAULT_LANGUAGES)\n",
        );
        let rule = find_rule(root, "c", "gazelle").unwrap();
        assert!(rule.lists.is_empty(), "{rule:?}");
        assert!(rule.opaque.contains("extra_args"), "{rule:?}");

        write(
            root,
            "d/BUILD.bazel",
            r#"
load("@aspect_gazelle_prebuilt//:def.bzl", "aspect_gazelle", ASPECT = "DEFAULT_LANGUAGES")
load("@gazelle//:def.bzl", "DEFAULT_LANGUAGES")
aspect_gazelle(name = "plus", languages = ASPECT + ["go"], repo_config = None)
aspect_gazelle(name = "gazelles", languages = DEFAULT_LANGUAGES)
gazelle_binary(name = "bin", languages = ASPECT)
"#,
        );
        let rule = find_rule(root, "d", "plus").unwrap();
        assert_eq!(
            languages(root, "d", &rule).unwrap(),
            ["visibility", "proto", "bzl", "python", "js", "go"]
        );
        assert!(rule.opaque.is_empty(), "{rule:?}");
        let rule = find_rule(root, "d", "gazelles").unwrap();
        assert!(rule.opaque.contains("languages"), "{rule:?}");
        let rule = find_rule(root, "d", "bin").unwrap();
        assert!(rule.opaque.contains("languages"), "{rule:?}");
    }

    /// Every attribute setup reads that is not written out literally has no
    /// equivalent, rather than reading as its default; one the languages come
    /// from leaves them unread and the migration incomplete. Attributes setup
    /// does not read, and an `aspect_gazelle` rule's `ENABLE_LANGUAGES`, which
    /// its macro replaces, are no problem.
    #[test]
    fn reports_attributes_setup_reads_that_are_not_literal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "MODULE.bazel", MODULE_BAZEL);
        write(
            root,
            "BUILD.bazel",
            r#"
load("@aspect_gazelle_runner//:def.bzl", "DEFAULT_LANGUAGES", "aspect_gazelle")
load("//:languages.bzl", "LANGUAGES")
aspect_gazelle(name = "defaults", languages = DEFAULT_LANGUAGES, env = {"ENABLE_LANGUAGES": X}, data = DATA)
aspect_gazelle(name = "constant", languages = LANGUAGES)
aspect_gazelle(name = "plus", languages = ["js"] + MORE)
gazelle(name = "runner", command = CMD, external = EXT, prefix = PREFIX, build_tags = TAGS, extra_args = ARGS, data = DATA)
gazelle(name = "args", args = ["-exclude", X])
gazelle(name = "binary", gazelle = BIN)
gazelle(name = "binary_enabled", gazelle = BIN, env = {"ENABLE_LANGUAGES": "go"})
gazelle(name = "kwargs", **COMMON)
"#,
        );
        let languages_message = "languages: not a literal list of language names, so setup cannot tell which languages the rule runs; write the names out (aspect-gazelle's DEFAULT_LANGUAGES, loaded from its def.bzl, may stay)";
        let m = migrate_listing(root, "//:defaults").unwrap();
        assert!(m.unsupported.is_empty() && !m.incomplete, "{m:?}");
        assert_eq!(m.languages, ["visibility", "proto", "starlark", "py", "js"]);
        for target in ["//:constant", "//:plus"] {
            let m = migrate_listing(root, target).unwrap();
            assert_eq!(m.unsupported, [languages_message], "{target}");
            assert!(m.languages.is_empty() && m.incomplete, "{m:?}");
        }
        let rule = find_rule(root, "", "constant").unwrap();
        assert_eq!(
            languages(root, "", &rule).unwrap_err().to_string(),
            languages_message
        );

        let m = migrate_listing(root, "//:runner").unwrap();
        assert_eq!(
            m.unsupported,
            ["build_tags", "command", "external", "extra_args", "prefix"].map(|a| format!(
                "{a}: not written out literally, so setup cannot read it; write it out"
            ))
        );
        assert_eq!(m.languages, ["visibility", "proto", "go"]);
        assert!(!m.incomplete, "{m:?}");
        let m = migrate_listing(root, "//:args").unwrap();
        assert_eq!(
            m.unsupported,
            ["args: not written out literally, so setup cannot read it; write it out"]
        );

        let m = migrate_listing(root, "//:binary").unwrap();
        assert_eq!(
            m.unsupported,
            [
                "gazelle: not written out literally, so setup cannot tell which languages the rule runs; write the label out"
            ]
        );
        assert!(m.languages.is_empty() && m.incomplete, "{m:?}");
        let m = migrate_listing(root, "//:binary_enabled").unwrap();
        assert!(m.unsupported.is_empty(), "{m:?}");
        assert_eq!(m.languages, ["go"]);

        let m = migrate_listing(root, "//:kwargs").unwrap();
        assert_eq!(
            m.unsupported,
            [
                "arguments not passed by keyword (such as **kwargs): setup cannot tell which attributes they set; pass each attribute by keyword, written out"
            ]
        );
        assert!(m.languages.is_empty() && m.incomplete, "{m:?}");
    }

    /// A binary built with its languages, a `gazelle_binary` of this
    /// repository (followed through aliases into other packages) or
    /// bazel-gazelle's own, ignores `ENABLE_LANGUAGES` and
    /// `ORION_EXTENSIONS`, so setting either beside one stops the setup;
    /// beside another binary, or one setup cannot tell, `ENABLE_LANGUAGES`
    /// gives the languages and `ORION_EXTENSIONS` the extension files.
    #[test]
    fn runner_env_beside_a_binary_built_with_its_languages_stops() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "MODULE.bazel",
            "module(name = \"m\", repo_name = \"r\")\n",
        );
        write(
            root,
            "tools/BUILD.bazel",
            r#"
load("@gazelle//:def.bzl", "gazelle_binary")
gazelle_binary(name = "bin", languages = ["@gazelle//language/proto"])
alias(name = "al", actual = ":bin")
go_binary(name = "runner")
"#,
        );
        write(
            root,
            "BUILD.bazel",
            r#"
load("@gazelle//:def.bzl", "gazelle")
alias(name = "bin", actual = "@r//tools:al")
gazelle(name = "local", gazelle = ":bin", env = {"ENABLE_LANGUAGES": "go"})
gazelle(name = "other_package", gazelle = "//tools:bin", env = {"ENABLE_LANGUAGES": "go"})
gazelle(name = "default", env = {"ENABLE_LANGUAGES": "go"})
gazelle(name = "named_default", gazelle = "@gazelle//cmd/gazelle", env = {"ENABLE_LANGUAGES": "go"})
gazelle(name = "built", gazelle = ":bin")
gazelle(name = "prebuilt", gazelle = "@multitool//tools/gazelle", env = {"ENABLE_LANGUAGES": "go"})
gazelle(name = "go_binary", gazelle = "//tools:runner", env = {"ENABLE_LANGUAGES": "go"})
gazelle(name = "opaque", gazelle = BIN, env = {"ENABLE_LANGUAGES": "go"})
gazelle(name = "unknown", gazelle = "@multitool//tools/gazelle")
gazelle(name = "empty", gazelle = "@multitool//tools/gazelle", env = {"ENABLE_LANGUAGES": ""})
gazelle(name = "spaced", gazelle = "@multitool//tools/gazelle", env = {"ENABLE_LANGUAGES": "go, js"})
gazelle(name = "macro", gazelle = "//aspect:gazelle")
gazelle(name = "built_extensions", gazelle = ":bin", env = {"ORION_EXTENSIONS": "ext/a.axl"})
gazelle(name = "default_extensions", env = {"ORION_EXTENSIONS": ""})
gazelle(name = "prebuilt_extensions", gazelle = "@multitool//tools/gazelle", env = {"ENABLE_LANGUAGES": "go", "ORION_EXTENSIONS": "ext/a.axl"})
aspect_gazelle_runner(name = "runner_defaults")
"#,
        );
        write(
            root,
            "aspect/BUILD.bazel",
            "load(\"@aspect_gazelle_prebuilt//:def.bzl\", \"aspect_gazelle\")\naspect_gazelle(languages = [\"js\"])\n",
        );
        for (target, what) in [
            ("//:local", ":bin (a gazelle_binary)"),
            ("//:other_package", "//tools:bin (a gazelle_binary)"),
            ("//:default", "bazel-gazelle's own binary"),
            ("//:named_default", "bazel-gazelle's own binary"),
        ] {
            let err = migrate(root, target).unwrap_err().to_string();
            assert_eq!(
                err,
                format!(
                    "env ENABLE_LANGUAGES: {what} runs the languages it is built with and ignores ENABLE_LANGUAGES, so setup cannot tell which languages the rule is meant to run; remove ENABLE_LANGUAGES, or name aspect-gazelle's runner in the rule's gazelle"
                ),
                "{target}"
            );
        }
        for (target, what) in [
            ("//:built_extensions", ":bin (a gazelle_binary)"),
            ("//:default_extensions", "bazel-gazelle's own binary"),
        ] {
            assert_eq!(
                migrate(root, target).unwrap_err().to_string(),
                format!(
                    "env ORION_EXTENSIONS: {what} runs the languages it is built with and ignores ORION_EXTENSIONS, so setup cannot tell which extension files the rule is meant to run; remove ORION_EXTENSIONS, or name aspect-gazelle's runner in the rule's gazelle"
                ),
                "{target}"
            );
        }
        assert_eq!(
            migrate(root, "//:prebuilt_extensions")
                .unwrap()
                .extension_files,
            ["ext/a.axl"]
        );
        assert_eq!(migrate(root, "//:built").unwrap().languages, ["proto"]);
        for target in ["//:prebuilt", "//:go_binary", "//:opaque"] {
            let m = migrate(root, target).unwrap();
            assert_eq!(m.languages, ["go"], "{target}");
            assert!(m.unsupported.is_empty(), "{target}: {m:?}");
        }
        let err = migrate(root, "//:unknown").unwrap_err().to_string();
        assert!(
            err.starts_with("gazelle @multitool//tools/gazelle is a binary of another repository, so setup cannot tell"),
            "{err}"
        );
        assert_eq!(
            migrate(root, "//:runner_defaults").unwrap_err().to_string(),
            "aspect-gazelle's runner runs defaults of its version without ENABLE_LANGUAGES, so setup cannot tell which languages the rule runs; set ENABLE_LANGUAGES in its env"
        );
        assert_eq!(
            migrate(root, "//:empty").unwrap_err().to_string(),
            "env ENABLE_LANGUAGES: empty, so aspect-gazelle's runner runs the defaults of its version, and setup cannot tell which languages the rule runs; list them in it"
        );
        assert_eq!(
            migrate(root, "//:spaced").unwrap_err().to_string(),
            "env ENABLE_LANGUAGES: unknown aspect-gazelle language \" js\": its languages are buf, cc, go, js, kotlin, orion, proto, python, starlark and visibility_extension"
        );
        let err = migrate(root, "//:macro").unwrap_err().to_string();
        assert!(
            err.starts_with("gazelle //aspect:gazelle is an aspect_gazelle loaded from @aspect_gazelle_prebuilt//:def.bzl, not bazel-gazelle's gazelle_binary, so setup cannot tell"),
            "{err}"
        );
    }

    /// A `gazelle_binary` loaded from any file of bazel-gazelle, under
    /// either name of its repository, is bazel-gazelle's: it runs the
    /// languages it is built with, so `ENABLE_LANGUAGES` beside it stops the
    /// setup; one another file defines is not.
    #[test]
    fn a_gazelle_binary_from_any_file_of_bazel_gazelle_is_one() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "BUILD.bazel",
            r#"
load("@gazelle//internal:gazelle_binary.bzl", "gazelle_binary")
load("@bazel_gazelle//internal:gazelle_binary.bzl", gb = "gazelle_binary")
load("@gazelle//:def.bzl", "DEFAULT_LANGUAGES")
load("//tools:defs.bzl", own = "gazelle_binary")
gazelle_binary(name = "internal", languages = DEFAULT_LANGUAGES)
gb(name = "renamed", languages = ["@bazel_gazelle//language/proto"])
own(name = "own", languages = ["@gazelle//language/go"])
gazelle(name = "internal_enabled", gazelle = ":internal", env = {"ENABLE_LANGUAGES": "go"})
gazelle(name = "renamed_enabled", gazelle = ":renamed", env = {"ENABLE_LANGUAGES": "go"})
gazelle(name = "internal_built", gazelle = ":internal")
gazelle(name = "renamed_built", gazelle = ":renamed")
gazelle(name = "own_built", gazelle = ":own")
"#,
        );
        for (target, bin) in [
            ("//:internal_enabled", ":internal"),
            ("//:renamed_enabled", ":renamed"),
        ] {
            assert_eq!(
                migrate(root, target).unwrap_err().to_string(),
                format!(
                    "env ENABLE_LANGUAGES: {bin} (a gazelle_binary) runs the languages it is built with and ignores ENABLE_LANGUAGES, so setup cannot tell which languages the rule is meant to run; remove ENABLE_LANGUAGES, or name aspect-gazelle's runner in the rule's gazelle"
                ),
            );
        }
        assert_eq!(
            migrate(root, "//:internal_built").unwrap().languages,
            ["visibility", "proto", "go"]
        );
        assert_eq!(
            migrate(root, "//:renamed_built").unwrap().languages,
            ["proto"]
        );
        assert_eq!(
            migrate(root, "//:own_built").unwrap_err().to_string(),
            "gazelle :own is a gazelle_binary loaded from //tools:defs.bzl, not bazel-gazelle's gazelle_binary, so setup cannot tell which languages the rule runs; name a gazelle_binary of this repository, or set ENABLE_LANGUAGES in the rule's env for aspect-gazelle's runner"
        );
    }

    /// A Gazelle language label is known by its repository and package, so
    /// a package of a known path in another repository, or in this one, is
    /// no language setup knows.
    #[test]
    fn reads_language_labels_by_repository_and_package() {
        for (label, ext) in [
            ("@gazelle//language/go", "go"),
            ("@bazel_gazelle//language/go:go_default_library", "go"),
            ("@gazelle//language/defaults", "visibility"),
            ("@gazelle_cc//language/cc", "cc"),
            ("@bazel_skylib_gazelle_plugin//bzl", "bzl"),
            ("@rules_python_gazelle_plugin//python", "python"),
        ] {
            assert_eq!(from_language_label(label).unwrap(), ext, "{label}");
        }
        for label in [
            "//language/go",
            "@my_plugins//language/proto",
            "@@gazelle+//language/go",
            "@my_python_plugin//python",
            "@my_skylib_fork//bzl",
        ] {
            assert_eq!(
                from_language_label(label).unwrap_err().to_string(),
                format!("unknown Gazelle language {label:?}: {KNOWN_LANGUAGES}")
            );
        }
    }

    /// aspect-gazelle's source runner module passes the `$(rootpath ...)`
    /// it sets `ORION_EXTENSIONS` to on unexpanded, so an `aspect_gazelle`
    /// loaded from it, or its `.check` sibling, runs no extension file:
    /// its `extensions` have no equivalent, and name none it runs. The
    /// prebuilt module's runs them.
    #[test]
    fn an_aspect_gazelle_of_the_source_runner_module_runs_no_extensions() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "MODULE.bazel", MODULE_BAZEL);
        write(
            root,
            "source/BUILD.bazel",
            "load(\"@aspect_gazelle_runner//:def.bzl\", \"aspect_gazelle\")\naspect_gazelle(languages = [\"js\"], extensions = [\"//ext:a.axl\"], with_check = True)\naspect_gazelle(name = \"none\", languages = [\"js\"], extensions = [])\n",
        );
        write(
            root,
            "prebuilt/BUILD.bazel",
            "load(\"@aspect_gazelle_prebuilt//:def.bzl\", \"aspect_gazelle\")\naspect_gazelle(languages = [\"js\"], extensions = [\"//ext:a.axl\"])\n",
        );
        for target in ["//source:gazelle", "//source:gazelle.check"] {
            let m = migrate(root, target).unwrap();
            assert_eq!(
                m.unsupported,
                [
                    "extensions: an aspect_gazelle loaded from @aspect_gazelle_runner//:def.bzl never loads its extensions, a limitation of aspect-gazelle's source runner module (it passes ORION_EXTENSIONS on as unexpanded $(rootpath ...) text) that its prebuilt module does not have; remove extensions, or load aspect_gazelle from @aspect_gazelle_prebuilt//:def.bzl"
                ],
                "{target}"
            );
            assert!(m.extension_files.is_empty() && !m.incomplete, "{m:?}");
            assert_eq!(m.languages, ["js"]);
        }
        let m = migrate(root, "//source:none").unwrap();
        assert!(m.unsupported.is_empty(), "{m:?}");
        let m = migrate(root, "//prebuilt:gazelle").unwrap();
        assert_eq!(m.extension_files, ["ext/a.axl"]);
        assert!(m.unsupported.is_empty(), "{m:?}");
    }

    /// Setup reads bazel-gazelle's `gazelle` and `gazelle_test` and
    /// aspect-gazelle's `aspect_gazelle` and `aspect_gazelle_runner`, by the
    /// symbol their files define under whatever name a BUILD file loads it;
    /// any other rule, or a rule of those names another file defines, stops
    /// it.
    #[test]
    fn migrates_only_the_gazelle_rules_it_knows() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "BUILD.bazel",
            r#"
load("@bazel_gazelle//:def.bzl", gz = "gazelle")
load("//tools:defs.bzl", "gazelle")
gz(name = "renamed")
gazelle(name = "wrapped")
sh_binary(name = "script", srcs = ["gazelle.sh"])
"#,
        );
        assert_eq!(
            migrate(root, "//:renamed").unwrap().languages,
            ["visibility", "proto", "go"]
        );
        assert_eq!(
            migrate(root, "//:wrapped").unwrap_err().to_string(),
            "//:wrapped is a gazelle loaded from //tools:defs.bzl, which setup does not read: name a gazelle or gazelle_test rule of bazel-gazelle, or an aspect_gazelle or aspect_gazelle_runner of aspect-gazelle"
        );
        assert!(
            migrate(root, "//:script")
                .unwrap_err()
                .to_string()
                .starts_with("//:script is a sh_binary, which setup does not read"),
        );
    }

    /// `aspect generate` derives the repository configuration, so an
    /// aspect-gazelle rule's `repo_config` other than the one bazel-gazelle's
    /// `go_deps` writes, under Bzlmod, has no equivalent, as has any
    /// `-repo_config` argument and any argument Bazel expands `$(...)` in.
    #[test]
    fn reports_a_repository_configuration_and_expanded_arguments() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "BUILD.bazel",
            r#"
aspect_gazelle(name = "none", languages = ["go"], repo_config = None)
aspect_gazelle(name = "go_deps", languages = ["go"], repo_config = "@bazel_gazelle_go_repository_config//:WORKSPACE")
aspect_gazelle(name = "custom", languages = ["go"], repo_config = "//:repos.bzl")
aspect_gazelle(name = "opaque", languages = ["go"], repo_config = CONFIG)
gazelle(name = "argument", extra_args = ["-repo_config=repos.bzl"])
gazelle(name = "expanded", args = ["-exclude=$(location //:x)"])
"#,
        );
        let derived = "aspect generate derives the repository configuration from MODULE.bazel, as bazel-gazelle's go_deps extension writes it to @bazel_gazelle_go_repository_config//:WORKSPACE (from the WORKSPACE file without a MODULE.bazel), so another changes how imports resolve";
        let go_deps_without_module = migrate(root, "//:go_deps").unwrap().unsupported;
        write(root, "MODULE.bazel", MODULE_BAZEL);
        for target in ["//:none", "//:go_deps"] {
            let m = migrate(root, target).unwrap();
            assert!(m.unsupported.is_empty(), "{target}: {m:?}");
        }
        assert_eq!(
            go_deps_without_module,
            [format!(
                "repo_config @bazel_gazelle_go_repository_config//:WORKSPACE: {derived}; remove it, or under Bzlmod name @bazel_gazelle_go_repository_config//:WORKSPACE"
            )]
        );
        assert_eq!(
            migrate(root, "//:custom").unwrap().unsupported,
            [format!(
                "repo_config //:repos.bzl: {derived}; remove it, or under Bzlmod name @bazel_gazelle_go_repository_config//:WORKSPACE"
            )]
        );
        assert_eq!(
            migrate(root, "//:opaque").unwrap().unsupported,
            ["repo_config: not written out literally, so setup cannot read it; write it out"]
        );
        assert_eq!(
            migrate(root, "//:argument").unwrap().unsupported,
            [format!("-repo_config: {derived}; remove it")]
        );
        assert_eq!(
            migrate(root, "//:expanded").unwrap().unsupported,
            [
                "args -exclude=$(location //:x): Bazel expands the $(...) in it, and setup does not; write the expanded value out"
            ]
        );
    }

    /// Bazel splits the `args` of an executable rule into words as a shell
    /// does, so an element of the prebuilt module's `aspect_gazelle_runner`
    /// that may not be one word as written has no equivalent. Its
    /// `extra_args`, and the `args` of bazel-gazelle's `gazelle`, which
    /// passes them as `extra_args` (as the source runner module's
    /// `aspect_gazelle_runner` does through it), are passed as written.
    #[test]
    fn reports_args_bazel_splits_into_words() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "BUILD.bazel",
            r#"
load("@aspect_gazelle_prebuilt//:rules.bzl", "aspect_gazelle_runner")
load("@aspect_gazelle_runner//:rules.bzl", source = "aspect_gazelle_runner")
aspect_gazelle_runner(name = "split", env = {"ENABLE_LANGUAGES": "go"}, extra_args = ["-exclude=a b"], args = [
    "-exclude=c", "-exclude=d e", "-go_prefix='x'", "-exclude=f\\g", "-exclude=$$h",
    "-exclude=i\tj", '-exclude="k"', "-exclude=l\nm", "",
])
source(name = "source", env = {"ENABLE_LANGUAGES": "go"}, args = ["-exclude=d e"])
gazelle(name = "gazelle", args = ["-exclude=d e"])
"#,
        );
        let split = |a: &str| {
            format!(
                "args {a:?}: Bazel splits the args of an aspect_gazelle_runner loaded from @aspect_gazelle_prebuilt//:rules.bzl into words as a shell does, reading spaces, tabs, quotes, backslashes and $, and setup does not; pass the arguments in extra_args, which it passes as written"
            )
        };
        assert_eq!(
            migrate_listing(root, "//:split").unwrap().unsupported,
            [
                split("-exclude=d e"),
                split("-go_prefix='x'"),
                split("-exclude=f\\g"),
                split("-exclude=$$h"),
                split("-exclude=i\tj"),
                split("-exclude=\"k\""),
                split(""),
                "exclude \"l\\nm\": a directive's value is the rest of its line with the space around it trimmed, so no # aspect:exclude line holds this one, which Gazelle reads as the rule gives it; remove the space around it and any line break".to_owned(),
            ]
        );
        for target in ["//:source", "//:gazelle"] {
            let m = migrate_listing(root, target).unwrap();
            assert!(m.unsupported.is_empty(), "{target}: {m:?}");
            assert_eq!(m.directives, [("exclude".to_owned(), "d e".to_owned())]);
        }
    }

    /// aspect-gazelle's runner reads its options, and the first `-mode` when
    /// the rule passes it none, wherever they stand, and passes a second
    /// `-progress` or `-cache` on to Gazelle; another binary reads none, and
    /// of one setup cannot tell, setup stops where the two readings differ.
    #[test]
    fn leaves_out_the_options_aspect_gazelles_runner_reads() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "BUILD.bazel",
            r#"
load("@aspect_gazelle_prebuilt//:def.bzl", "aspect_gazelle")
load("@aspect_gazelle_prebuilt//:rules.bzl", "aspect_gazelle_runner")
load("@gazelle//:def.bzl", "gazelle")
aspect_gazelle_runner(name = "runner", env = {"ENABLE_LANGUAGES": "go"}, extra_args = [
    "-go_prefix", "--progress", "x", "-cache=watchman", "-exclude=a",
])
aspect_gazelle(name = "macro", extra_args = ["-progress", "--cache"])
aspect_gazelle_runner(name = "twice", env = {"ENABLE_LANGUAGES": "go"}, extra_args = [
    "-progress", "--progress", "-progress=true", "--cache", "-cache", "-cache=disk",
])
aspect_gazelle_runner(name = "bad_cache", env = {"ENABLE_LANGUAGES": "go"}, extra_args = ["--cache=nope"])
gazelle(name = "plain", args = ["-progress", "-go_prefix", "-cache"])
gazelle(name = "other", gazelle = "@multitool//tools/gazelle", env = {"ENABLE_LANGUAGES": "go"}, args = [
    "-go_prefix", "-progress", "x", "--cache=disk",
])
gazelle(name = "runner_binary", gazelle = "@aspect_gazelle_runner//bin/gazelle", env = {"ENABLE_LANGUAGES": "go"}, args = [
    "-go_prefix", "-progress", "x", "dir", "--cache=disk", "--mode=diff", "-mode", "print",
])
gazelle(name = "runner_binary_mode", mode = "fix", gazelle = "@aspect_gazelle_runner//bin/gazelle", env = {"ENABLE_LANGUAGES": "go"}, args = [
    "dir", "--mode=diff",
])
gazelle(name = "runner_binary_next", gazelle = "@aspect_gazelle_runner//bin/gazelle", env = {"ENABLE_LANGUAGES": "go"}, args = [
    "dir", "-mode", "diff",
])
gazelle(name = "runner_binary_last", gazelle = "@aspect_gazelle_runner//bin/gazelle", env = {"ENABLE_LANGUAGES": "go"}, args = ["-mode"])
gazelle(name = "runner_binary_opaque_mode", mode = MODE, gazelle = "@aspect_gazelle_runner//bin/gazelle", env = {"ENABLE_LANGUAGES": "go"}, args = [
    "dir", "-mode=diff",
])
gazelle(name = "runner_binary_opaque_mode_unused", mode = MODE, gazelle = "@aspect_gazelle_runner//bin/gazelle", env = {"ENABLE_LANGUAGES": "go"}, args = ["dir"])
gazelle(name = "kwargs", args = ["--progress"], **KW)
gazelle(name = "other_mode_after_dir", gazelle = "@multitool//tools/gazelle", env = {"ENABLE_LANGUAGES": "go"}, args = ["dir", "-mode=diff"])
gazelle(name = "other_mode_as_value", gazelle = "@multitool//tools/gazelle", env = {"ENABLE_LANGUAGES": "go"}, args = [
    "-exclude", "-mode", "diff", "dir",
])
gazelle(name = "other_mode_flag", gazelle = "@multitool//tools/gazelle", env = {"ENABLE_LANGUAGES": "go"}, args = ["-mode", "diff", "dir"])
gazelle(name = "other_mode_set", mode = "fix", gazelle = "@multitool//tools/gazelle", env = {"ENABLE_LANGUAGES": "go"}, args = ["dir", "-mode=diff"])
gazelle(name = "kwargs_runner", gazelle = "@aspect_gazelle_runner//bin/gazelle", args = ["--progress"], **KW)
"#,
        );
        let directives = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let m = migrate_listing(root, "//:runner").unwrap();
        assert!(m.unsupported.is_empty(), "{m:?}");
        assert_eq!(
            m.directives,
            directives(&[("go_prefix", "x"), ("exclude", "a")])
        );
        let m = migrate_listing(root, "//:macro").unwrap();
        assert!(m.unsupported.is_empty(), "{m:?}");
        assert!(m.directives.is_empty() && m.flags.is_empty(), "{m:?}");

        assert_eq!(
            migrate_listing(root, "//:twice").unwrap().unsupported,
            [
                "-progress: aspect-gazelle's runner reads only one -progress or --progress, without a value, and passes this one on to Gazelle, which does not define it; remove it",
                "-cache: aspect-gazelle's runner reads only one -cache or --cache, and passes this one on to Gazelle, which does not define it; remove it",
            ]
        );
        assert_eq!(
            migrate_listing(root, "//:bad_cache").unwrap().unsupported,
            [
                "--cache=nope: not a value of aspect-gazelle's runner's --cache, which takes disk or watchman, so the runner fails; remove it"
            ]
        );

        let m = migrate_listing(root, "//:plain").unwrap();
        assert_eq!(
            m.unsupported,
            [
                "-progress: an aspect-gazelle runner option, but //:plain runs bazel-gazelle's own binary, which does not read it; remove it"
            ]
        );
        assert_eq!(m.directives, directives(&[("go_prefix", "-cache")]));
        let m = migrate_listing(root, "//:other").unwrap();
        let unknown = |a: &str| {
            format!(
                "{a}: an aspect-gazelle runner option, but gazelle @multitool//tools/gazelle is a binary of another repository, so setup cannot tell whether the binary //:other runs reads it; remove it"
            )
        };
        assert_eq!(
            m.unsupported,
            [unknown("-progress"), unknown("--cache=disk")]
        );

        // Of a binary setup cannot tell, a -mode the runner would read as its
        // own where Gazelle reads the arguments otherwise stops setup; one
        // both read alike, or beside the rule's own mode, does not.
        let unknown_mode = |a: &str, target: &str| {
            format!(
                "{a}: aspect-gazelle's runner reads the first -mode as its own wherever it stands when the rule passes none, and Gazelle reads the arguments otherwise, but gazelle @multitool//tools/gazelle is a binary of another repository, so setup cannot tell how the binary {target} runs reads them; set the rule's mode, written out, instead"
            )
        };
        assert_eq!(
            migrate_listing(root, "//:other_mode_after_dir")
                .unwrap()
                .unsupported,
            [unknown_mode("-mode=diff", "//:other_mode_after_dir")]
        );
        assert_eq!(
            migrate_listing(root, "//:other_mode_as_value")
                .unwrap()
                .unsupported,
            [unknown_mode("-mode", "//:other_mode_as_value")]
        );
        let m = migrate_listing(root, "//:other_mode_flag").unwrap();
        assert!(m.unsupported.is_empty(), "{m:?}");
        assert_eq!(m.flags, ["dir"]);
        let m = migrate_listing(root, "//:other_mode_set").unwrap();
        assert!(m.unsupported.is_empty(), "{m:?}");
        assert_eq!(m.flags, ["dir", "-mode=diff"]);

        // A gazelle that names aspect-gazelle's runner: the runner reads its
        // options wherever they stand, and the first -mode when the rule
        // passes none, its value after = or in the next argument.
        let m = migrate_listing(root, "//:runner_binary").unwrap();
        assert!(m.unsupported.is_empty(), "{m:?}");
        assert_eq!(m.directives, directives(&[("go_prefix", "x")]));
        assert_eq!(m.flags, ["dir", "-mode", "print"]);
        let m = migrate_listing(root, "//:runner_binary_mode").unwrap();
        assert!(m.unsupported.is_empty(), "{m:?}");
        assert_eq!(m.flags, ["dir", "--mode=diff"]);
        let m = migrate_listing(root, "//:runner_binary_next").unwrap();
        assert!(m.unsupported.is_empty(), "{m:?}");
        assert_eq!(m.flags, ["dir"]);
        assert_eq!(
            migrate_listing(root, "//:runner_binary_last")
                .unwrap()
                .unsupported,
            ["-mode: needs a value"]
        );

        // A mode not written out literally may pass the runner a -mode
        // ahead of the arguments' or not, so one among them stops setup.
        assert_eq!(
            migrate_listing(root, "//:runner_binary_opaque_mode")
                .unwrap()
                .unsupported,
            [
                "-mode=diff: mode is not written out literally, so setup cannot tell whether aspect-gazelle's runner reads this -mode as its own (as it does when the rule passes none) or passes it on to Gazelle; write mode out"
            ]
        );
        let m = migrate_listing(root, "//:runner_binary_opaque_mode_unused").unwrap();
        assert!(m.unsupported.is_empty(), "{m:?}");

        // **kwargs may set gazelle, so setup cannot tell the binary, but
        // not beside a gazelle passed by keyword.
        let m = migrate_listing(root, "//:kwargs").unwrap();
        assert_eq!(
            m.unsupported,
            [
                unread_message(&GazelleRule::default(), UNNAMED).unwrap(),
                "--progress: an aspect-gazelle runner option, but arguments not passed by keyword may set gazelle, so setup cannot tell whether the binary //:kwargs runs reads it; remove it".to_owned(),
            ]
        );
        assert_eq!(
            migrate_listing(root, "//:kwargs_runner")
                .unwrap()
                .unsupported,
            [unread_message(&GazelleRule::default(), UNNAMED).unwrap()]
        );
    }

    /// A `gazelle` rule whose `gazelle` is aspect-gazelle's runner binary,
    /// named directly or through a local alias, runs as an aspect-gazelle
    /// rule does: its `ENABLE_LANGUAGES` and `ORION_EXTENSIONS` are read, it
    /// stops without `ENABLE_LANGUAGES`, and it honours `.gitignore` files.
    /// bazel-gazelle's rule passes its `env` as written, so a `$(rootpath)`
    /// there names no file. Other targets of aspect-gazelle's modules are
    /// binaries setup cannot tell.
    #[test]
    fn a_gazelle_that_names_aspect_gazelles_runner_runs_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "BUILD.bazel",
            r#"
load("@gazelle//:def.bzl", "gazelle")
alias(name = "rb", actual = "@aspect_gazelle_runner//:gazelle_prebuilt_bin")
gazelle(name = "direct", gazelle = "@aspect_gazelle_runner//bin/gazelle:gazelle", env = {"ENABLE_LANGUAGES": "go,orion", "ORION_EXTENSIONS": "ext/a.axl"})
gazelle(name = "aliased", gazelle = ":rb", env = {"ENABLE_LANGUAGES": "js"})
gazelle(name = "defaults", gazelle = "@aspect_gazelle_runner//bin/gazelle")
gazelle(name = "empty", gazelle = ":rb", env = {"ENABLE_LANGUAGES": ""})
gazelle(name = "rootpath", gazelle = ":rb", env = {"ENABLE_LANGUAGES": "js", "ORION_EXTENSIONS": "$(rootpath //ext:a.axl)"})
gazelle(name = "prebuilt_script", gazelle = "@aspect_gazelle_prebuilt//:gazelle_prebuilt_bin")
gazelle(name = "wrapper", gazelle = "@aspect_gazelle_runner//:gazelle")
"#,
        );
        let m = migrate(root, "//:direct").unwrap();
        assert_eq!(m.languages, ["go", "orion"]);
        assert_eq!(m.extension_files, ["ext/a.axl"]);
        assert!(m.unsupported.is_empty() && m.notes.is_empty(), "{m:?}");
        let m = migrate(root, "//:aliased").unwrap();
        assert_eq!(m.languages, ["js"]);
        assert!(m.notes.is_empty(), "{m:?}");
        assert_eq!(
            migrate(root, "//:defaults").unwrap_err().to_string(),
            "gazelle @aspect_gazelle_runner//bin/gazelle is aspect-gazelle's runner, which runs defaults of its version without ENABLE_LANGUAGES, so setup cannot tell which languages the rule runs; set ENABLE_LANGUAGES in its env"
        );
        assert_eq!(
            migrate(root, "//:empty").unwrap_err().to_string(),
            "env ENABLE_LANGUAGES: empty, so aspect-gazelle's runner runs the defaults of its version, and setup cannot tell which languages the rule runs; list them in it"
        );
        let m = migrate(root, "//:rootpath").unwrap();
        assert!(m.incomplete);
        assert_eq!(
            m.unsupported,
            [
                "ORION_EXTENSIONS $(rootpath //ext:a.axl): a gazelle loaded from @gazelle//:def.bzl passes its env as written, without expanding $(...), so the runner reads no such file; write the path"
            ]
        );
        for (target, bin) in [
            (
                "//:prebuilt_script",
                "@aspect_gazelle_prebuilt//:gazelle_prebuilt_bin",
            ),
            ("//:wrapper", "@aspect_gazelle_runner//:gazelle"),
        ] {
            let err = migrate(root, target).unwrap_err().to_string();
            assert!(
                err.starts_with(&format!(
                    "gazelle {bin} is a binary of another repository, so setup cannot tell"
                )),
                "{target}: {err}"
            );
        }
    }

    /// `-repo_config=` sets Gazelle's repository configuration back to the
    /// WORKSPACE file, so after one the runner passes, it changes how
    /// imports resolve: an aspect-gazelle rule's `repo_config`, or under
    /// Bzlmod the one bazel-gazelle's runner script passes, which
    /// aspect-gazelle's prebuilt runner does not.
    #[test]
    fn an_empty_repository_configuration_after_the_runners_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "BUILD.bazel",
            r#"
load("@aspect_gazelle_prebuilt//:def.bzl", "aspect_gazelle")
load("@aspect_gazelle_runner//:def.bzl", source = "aspect_gazelle")
load("@aspect_gazelle_prebuilt//:rules.bzl", "aspect_gazelle_runner")
gazelle(name = "gazelle", args = ["-repo_config="])
source(name = "source", languages = ["go"], repo_config = None, extra_args = ["-repo_config="])
aspect_gazelle(name = "prebuilt", languages = ["go"], repo_config = None, extra_args = ["-repo_config="])
aspect_gazelle(name = "configured", languages = ["go"], repo_config = "@bazel_gazelle_go_repository_config//:WORKSPACE", extra_args = ["-repo_config="])
aspect_gazelle_runner(name = "runner", env = {"ENABLE_LANGUAGES": "go"}, extra_args = ["-repo_config="])
aspect_gazelle_runner(name = "configured_runner", env = {"ENABLE_LANGUAGES": "go"}, repo_config = "@bazel_gazelle_go_repository_config//:WORKSPACE", extra_args = ["-repo_config="])
"#,
        );
        let reset = [format!("-repo_config: {REPO_CONFIG_DERIVED}; remove it")];
        let unsupported = |target: &str| migrate_listing(root, target).unwrap().unsupported;
        for target in ["//:gazelle", "//:source", "//:prebuilt", "//:runner"] {
            assert!(unsupported(target).is_empty(), "{target}");
        }
        write(root, "MODULE.bazel", MODULE_BAZEL);
        for target in [
            "//:gazelle",
            "//:source",
            "//:configured",
            "//:configured_runner",
        ] {
            assert_eq!(unsupported(target), reset, "{target}");
        }
        for target in ["//:prebuilt", "//:runner"] {
            assert!(unsupported(target).is_empty(), "{target}");
        }
    }

    /// `ORION_EXTENSIONS_DIR` makes aspect-gazelle's runner run every `.axl`
    /// file of a directory, which setup does not list: in the `env` of a rule
    /// that runs the runner, or of an `aspect_gazelle` macro, which passes
    /// it on, it has no equivalent and leaves the migration incomplete, as
    /// does an `env` not written out literally, which may hold it. Beside a
    /// binary built with its languages, which ignores it, it stops the
    /// setup.
    #[test]
    fn an_extensions_directory_leaves_the_migration_incomplete() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "MODULE.bazel", MODULE_BAZEL);
        write(
            root,
            "BUILD.bazel",
            r#"
gazelle(name = "runner", gazelle = "@multitool//tools/gazelle", env = {"ENABLE_LANGUAGES": "js", "ORION_EXTENSIONS_DIR": "tools/ext"})
gazelle(name = "opaque_dir", gazelle = "@multitool//tools/gazelle", env = {"ENABLE_LANGUAGES": "js", "ORION_EXTENSIONS_DIR": DIR})
aspect_gazelle(name = "macro", languages = ["js"], env = {"ORION_EXTENSIONS_DIR": "tools/ext"})
aspect_gazelle(name = "opaque_env", languages = ["js"], env = ENV)
gazelle(name = "built", env = {"ORION_EXTENSIONS_DIR": "tools/ext"})
"#,
        );
        let runner = "env ORION_EXTENSIONS_DIR: aspect-gazelle's runner runs every .axl file of that directory, which setup does not list; list them in the rule's ORION_EXTENSIONS instead";
        for (target, unsupported) in [
            ("//:runner", runner.to_owned()),
            ("//:opaque_dir", runner.to_owned()),
            (
                "//:macro",
                runner.replace("ORION_EXTENSIONS instead", "extensions instead"),
            ),
            (
                "//:opaque_env",
                "env: not a literal dict of strings, so setup cannot read it; write it out"
                    .to_owned(),
            ),
        ] {
            let m = migrate(root, target).unwrap();
            assert!(m.incomplete, "{target}: {m:?}");
            assert_eq!(m.languages, ["js"], "{target}");
            assert_eq!(m.unsupported, [unsupported], "{target}");
        }
        assert_eq!(
            migrate(root, "//:built").unwrap_err().to_string(),
            "env ORION_EXTENSIONS_DIR: bazel-gazelle's own binary runs the languages it is built with and ignores ORION_EXTENSIONS_DIR, so setup cannot tell which extension files the rule is meant to run; remove ORION_EXTENSIONS_DIR, or name aspect-gazelle's runner in the rule's gazelle"
        );
    }

    /// An extension label setup cannot follow to a file of this repository,
    /// or an `ORION_EXTENSIONS` entry it cannot expand, that the rule does
    /// not expand, or that the runner reads as no file, leaves the migration
    /// incomplete; a BUILD file a label is looked up in that does not parse
    /// fails it, rather than reading the label as a file.
    #[test]
    fn extension_files_out_of_reach_leave_the_migration_incomplete() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "MODULE.bazel", MODULE_BAZEL);
        write(root, "ext/BUILD.bazel", "genrule(name = \"gen\")\n");
        write(root, "bad/BUILD.bazel", "filegroup(\n");
        write(
            root,
            "BUILD.bazel",
            r#"
aspect_gazelle(name = "local", languages = ["js"], extensions = ["//ext:a.axl"])
aspect_gazelle(name = "far", languages = ["js"], extensions = ["@other//:a.axl"])
aspect_gazelle(name = "rule", languages = ["js"], extensions = ["//ext:gen"])
aspect_gazelle(name = "opaque", languages = ["js"], extensions = EXTS)
aspect_gazelle(name = "bad", languages = ["js"], extensions = ["//bad:a.axl"])
aspect_gazelle_runner(name = "runfiles", env = {"ENABLE_LANGUAGES": "js", "ORION_EXTENSIONS": "ext/a.axl,$(rlocationpath //ext:b.axl)"})
gazelle(name = "unexpanded", gazelle = "@multitool//tools/gazelle", env = {"ENABLE_LANGUAGES": "js", "ORION_EXTENSIONS": "ext/a.axl,$(rootpath //ext:b.axl)"})
gazelle(name = "spaced", gazelle = "@multitool//tools/gazelle", env = {"ENABLE_LANGUAGES": "js", "ORION_EXTENSIONS": "ext/a.axl, ext/b.axl,"})
gazelle(name = "opaque_env", gazelle = "@multitool//tools/gazelle", env = {"ENABLE_LANGUAGES": "js", "ORION_EXTENSIONS": EXTS})
"#,
        );
        write(
            root,
            "source/BUILD.bazel",
            "load(\"@aspect_gazelle_runner//:rules.bzl\", \"aspect_gazelle_runner\")\naspect_gazelle_runner(name = \"gazelle\", env = {\"ENABLE_LANGUAGES\": \"js\", \"ORION_EXTENSIONS\": \"$(rootpath //ext:b.axl)\"})\n",
        );
        assert_eq!(
            migrate(root, "//source:gazelle").unwrap().unsupported,
            [
                "ORION_EXTENSIONS $(rootpath //ext:b.axl): an aspect_gazelle_runner loaded from @aspect_gazelle_runner//:rules.bzl passes its env as written, without expanding $(...), so the runner reads no such file; write the path"
            ]
        );
        let m = migrate(root, "//:local").unwrap();
        assert!(!m.incomplete && m.unsupported.is_empty(), "{m:?}");
        for target in ["//:far", "//:rule", "//:opaque", "//:opaque_env"] {
            let m = migrate(root, target).unwrap();
            assert!(m.incomplete && m.unsupported.len() == 1, "{target}: {m:?}");
        }
        let m = migrate(root, "//:runfiles").unwrap();
        assert_eq!(m.extension_files, ["ext/a.axl"]);
        assert!(m.incomplete, "{m:?}");
        assert_eq!(
            m.unsupported,
            [
                "ORION_EXTENSIONS $(rlocationpath //ext:b.axl): setup expands only an entry that is all one $(rootpath <label>), $(execpath <label>) or $(location <label>); write the path, or one of those"
            ]
        );
        let m = migrate(root, "//:unexpanded").unwrap();
        assert_eq!(m.extension_files, ["ext/a.axl"]);
        assert!(m.incomplete, "{m:?}");
        assert_eq!(
            m.unsupported,
            [
                "ORION_EXTENSIONS $(rootpath //ext:b.axl): a gazelle passes its env as written, without expanding $(...), so the runner reads no such file; write the path"
            ]
        );
        let m = migrate(root, "//:spaced").unwrap();
        assert!(m.incomplete, "{m:?}");
        assert_eq!(
            m.unsupported,
            [
                "ORION_EXTENSIONS \"ext/a.axl, ext/b.axl,\": aspect-gazelle's runner splits it at each comma and reads each entry as written, so an empty entry, or one with spaces around it, names no file; remove those"
            ]
        );
        let err = migrate(root, "//:bad").unwrap_err().to_string();
        assert!(err.starts_with("bad/BUILD.bazel:"), "{err}");
    }

    /// A BUILD file that cannot be read, here one that is not UTF-8, fails
    /// the migration with an error that names it: the target's own, or one a
    /// label is looked up in.
    #[test]
    fn a_build_file_that_cannot_be_read_is_named() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "MODULE.bazel", MODULE_BAZEL);
        write(
            root,
            "BUILD.bazel",
            "aspect_gazelle(name = \"gazelle\", languages = [\"js\"], extensions = [\"//ext:a.axl\"])\n",
        );
        for dir in ["ext", "pkg"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(root.join("ext/BUILD.bazel"), b"\xff\n").unwrap();
        fs::write(root.join("pkg/BUILD"), b"\xff\n").unwrap();
        for (target, file) in [
            ("//:gazelle", "ext/BUILD.bazel"),
            ("//pkg:gazelle", "pkg/BUILD"),
        ] {
            let read = fs::read_to_string(root.join(file)).unwrap_err();
            assert_eq!(
                migrate(root, target).unwrap_err().to_string(),
                format!("reading {}: {read}", root.join(file).display())
            );
        }
    }

    #[test]
    fn migrates_arguments_to_directives_and_flags() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "MODULE.bazel", MODULE_BAZEL);
        write(
            root,
            "BUILD.bazel",
            r#"
gazelle(
    name = "gazelle",
    command = "fix",
    prefix = "example.com/m",
    build_tags = ["a", "b"],
    args = [
        "-exclude=vendor",
        "-go_proto_compiler", "//c:one",
        "-go_proto_compiler=//c:two",
        "-index=false",
        "-mode=diff",
        "-bzlmod",
        "-known_import", "x",
        "-nope",
        "pkg",
    ],
    env = {"GOFLAGS": "-mod=mod"},
)
"#,
        );
        write(
            root,
            "py/BUILD.bazel",
            "gazelle_binary(name = \"bin\", languages = [\"@bazel_skylib_gazelle_plugin//bzl\", \"@rules_python_gazelle_plugin//python\"])\ngazelle(name = \"gazelle\", gazelle = \":bin\")\n",
        );
        let m = migrate(root, "//py:gazelle").unwrap();
        assert_eq!(m.extensions, ["bzl", "python"]);
        assert_eq!(m.languages, ["starlark", "py"]);
        let m = migrate(root, "//:gazelle").unwrap();
        assert_eq!(m.languages, ["visibility", "proto", "go"]);
        assert_eq!(
            m.directives,
            [
                ("go_prefix".to_owned(), "example.com/m".to_owned()),
                ("build_tags".to_owned(), "a,b".to_owned()),
                ("exclude".to_owned(), "vendor".to_owned()),
                (
                    "go_proto_compilers".to_owned(),
                    "//c:one,//c:two".to_owned()
                ),
            ]
        );
        assert_eq!(m.flags, ["--fix", "--index=none", "pkg"]);
        assert_eq!(
            m.unsupported,
            [
                "env GOFLAGS: aspect generate reads no environment",
                "-known_import: aspect generate has no equivalent",
                "-nope: not a flag Gazelle or `aspect generate` defines",
            ]
        );
    }

    /// A Gazelle flag `aspect generate` has no equivalent for says so, and
    /// takes its value as Gazelle does, rather than reading as a flag no one
    /// defines; the parity harness still rejects it, as it is not in
    /// [`FLAGS`].
    #[test]
    fn a_gazelle_flag_with_no_equivalent_is_named_as_one() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "BUILD.bazel",
            r#"
gazelle(name = "gazelle", args = [
    "-experimental_read_build_files_dir", "in",
    "-experimental_write_build_files_dir=out",
    "-version",
    "-help",
    "-go_repository_config_inputs", "inputs.json",
    "-nope",
    "pkg",
])
"#,
        );
        let m = migrate_listing(root, "//:gazelle").unwrap();
        assert_eq!(
            m.unsupported,
            [
                "-experimental_read_build_files_dir: aspect generate has no equivalent",
                "-experimental_write_build_files_dir: aspect generate has no equivalent",
                "-version: aspect generate has no equivalent",
                "-help: aspect generate has no equivalent",
                "-go_repository_config_inputs: no generate language reads it",
                "-nope: not a flag Gazelle or `aspect generate` defines",
            ]
        );
        assert_eq!(m.flags, ["pkg"]);
        for (name, _) in GAZELLE_ONLY_FLAGS {
            assert_eq!(flag(name), None, "{name}");
        }
    }

    /// A flag `aspect generate` has no equivalent for does nothing in Gazelle
    /// when its last value is Gazelle's default, so setup leaves it out;
    /// given again, it is named once, where it was last given. `-h`,
    /// `-help` and `-known_import` have no default, and a boolean's value
    /// Gazelle cannot parse is named as that. Without a `MODULE.bazel`,
    /// bazel-gazelle's runner passes no repository configuration, so
    /// `-repo_config=` sets none back.
    #[test]
    fn a_flag_with_no_equivalent_set_to_its_default_is_left_out() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "BUILD.bazel",
            r#"
gazelle(name = "defaults", args = [
    "-print0", "-print0=F",
    "-version=0",
    "-remove_noop_keep_comments=false",
    "-patch=",
    "-repo_root", "",
    "-repo_config=/x", "-repo_config=",
    "-experimental_read_build_files_dir=",
    "-experimental_write_build_files_dir", "",
])
gazelle(name = "set", args = [
    "-version=false", "-version",
    "-patch=", "-patch", "x",
    "-known_import", "a", "-known_import=",
    "-help=false",
    "-h=0",
    "-print0=maybe",
    "-repo_config=",
    "-repo_config=/x",
])
"#,
        );
        let m = migrate_listing(root, "//:defaults").unwrap();
        assert!(m.unsupported.is_empty() && m.flags.is_empty(), "{m:?}");
        let m = migrate_listing(root, "//:set").unwrap();
        assert_eq!(
            m.unsupported,
            [
                "-version: aspect generate has no equivalent".to_owned(),
                "-patch: aspect generate has no equivalent".to_owned(),
                "-known_import: aspect generate has no equivalent".to_owned(),
                "-help: aspect generate has no equivalent".to_owned(),
                "-h: aspect generate has no equivalent".to_owned(),
                "-print0=maybe: not a value of -print0, which takes true or false".to_owned(),
                format!("-repo_config: {REPO_CONFIG_DERIVED}; remove it"),
            ]
        );
    }

    /// A flag given again replaces the value of a key that holds one and
    /// adds to one that adds up, as Go's flag package sets them; an empty
    /// value is kept, and `-proto=default`, which leaves the proto mode to
    /// be inferred, as no flag does, is none.
    #[test]
    fn migrates_repeated_empty_and_default_flags_as_gazelle_reads_them() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "BUILD.bazel",
            r#"
gazelle(name = "repeated", args = [
    "-go_naming_convention=import",
    "-exclude=a",
    "-go_naming_convention=go_default_library",
    "-exclude=b",
    "-go_prefix=",
])
gazelle(name = "proto", args = ["-proto=package", "-proto=default"])
"#,
        );
        let pairs = |p: &[(&str, &str)]| -> Vec<(String, String)> {
            p.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let m = migrate(root, "//:repeated").unwrap();
        assert_eq!(
            m.directives,
            pairs(&[
                ("exclude", "a"),
                ("go_naming_convention", "go_default_library"),
                ("exclude", "b"),
                ("go_prefix", ""),
            ])
        );
        let m = migrate(root, "//:proto").unwrap();
        assert!(m.directives.is_empty(), "{m:?}");
        assert_eq!(
            with_directives(
                "BUILD.bazel",
                "",
                &pairs(&[("go_prefix", "")]),
                &bazel_starlark::profiles::default_profile()
            )
            .unwrap()
            .unwrap(),
            "# aspect:go_prefix\n"
        );
    }

    /// A value with space around it, or a line break in it, which no
    /// directive line holds as Gazelle reads the flag, has no equivalent;
    /// space within a value, and an empty value, are written.
    #[test]
    fn a_value_no_directive_line_holds_has_no_equivalent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "BUILD.bazel",
            r#"
gazelle(name = "gazelle", prefix = "example.com/m ", args = [
    "-exclude=a\nb",
    "-proto_group=\tx",
    "-proto_import_prefix=a b",
    "-go_naming_convention=",
])
"#,
        );
        let m = migrate_listing(root, "//:gazelle").unwrap();
        let message = |key: &str, value: &str| {
            format!(
                "{key} {value:?}: a directive's value is the rest of its line with the space around it trimmed, so no # aspect:{key} line holds this one, which Gazelle reads as the rule gives it; remove the space around it and any line break"
            )
        };
        assert_eq!(
            m.unsupported,
            [
                message("go_prefix", "example.com/m "),
                message("exclude", "a\nb"),
                message("proto_group", "\tx"),
            ]
        );
        for (key, value) in &m.directives[3..] {
            assert!(reads_back(key, value), "{key} {value:?}");
        }
    }

    /// A run option given again keeps its last value, as Go's flag package
    /// sets it, one that sets the default among them, as does `-bzlmod`, and
    /// `-index` takes the values Gazelle's does. `-r` recurses into the
    /// directories given, as `aspect generate`'s default does not. A value
    /// Gazelle fails on has no equivalent wherever it is given: a boolean's
    /// other than Go's `strconv.ParseBool` spellings, `-r=auto` among them,
    /// and `-index`'s other than its own.
    #[test]
    fn migrates_repeated_run_options_as_gazelle_reads_them() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "BUILD.bazel",
            r#"
gazelle(name = "reset", args = [
    "-index=false", "-index=lazy", "-r=false", "-r", "-strict", "-strict=false",
    "-gitignore=false", "-gitignore", "-fix", "-fix=false", "-bzlmod", "-bzlmod=false",
])
gazelle(name = "last", args = ["-index=all", "-strict=false", "-index=none", "-strict", "pkg"])
gazelle(name = "spellings", args = ["-r=F", "-strict=T", "-gitignore=0", "-fix=TRUE", "-bzlmod=False", "pkg"])
gazelle(name = "bad", args = [
    "-index=1", "-r=auto", "-r", "-strict=yes", "-strict=false", "-fix=", "-gitignore=off",
    "-bzlmod=no", "-go_repository_mode=on", "-print0=maybe", "pkg",
])
gazelle(name = "recursive", args = ["-r=false", "-r", "pkg"])
"#,
        );
        let m = migrate_listing(root, "//:reset").unwrap();
        assert!(m.flags.is_empty() && m.unsupported.is_empty(), "{m:?}");
        let m = migrate_listing(root, "//:last").unwrap();
        assert_eq!(m.flags, ["--index=none", "--strict", "pkg"]);
        let m = migrate_listing(root, "//:spellings").unwrap();
        assert!(m.unsupported.is_empty(), "{m:?}");
        assert_eq!(
            m.flags,
            [
                "--recursive=false",
                "--strict",
                "--gitignore=false",
                "--fix",
                "pkg"
            ]
        );
        let m = migrate_listing(root, "//:recursive").unwrap();
        assert_eq!(m.flags, ["--recursive=true", "pkg"]);
        let m = migrate_listing(root, "//:bad").unwrap();
        let boolean = |flag: &str, value: &str| {
            format!("-{flag}={value}: not a value of -{flag}, which takes true or false")
        };
        assert_eq!(
            m.unsupported,
            [
                "-index=1: not a value of -index, which takes all, lazy, none, true or false"
                    .to_owned(),
                boolean("r", "auto"),
                boolean("strict", "yes"),
                boolean("fix", ""),
                boolean("gitignore", "off"),
                boolean("bzlmod", "no"),
                boolean("go_repository_mode", "on"),
                boolean("print0", "maybe"),
            ]
        );
        assert!(m.directives.is_empty(), "{m:?}");
    }

    /// The root BUILD file is the first of the rule's `-build_file_name`
    /// names, or Gazelle's defaults, that the root holds as a file, or else
    /// the first name. One `aspect generate`, which reads the first of the
    /// defaults, would not read once setup writes it has no equivalent.
    #[test]
    fn writes_to_the_root_build_file_gazelle_reads() {
        let names = |arg: Option<&str>| -> Vec<(String, String)> {
            arg.map(|a| ("build_file_name".to_owned(), a.to_owned()))
                .into_iter()
                .collect()
        };
        let problem = "the target creates the root BUILD file BUILD, but aspect generate, which reads only a root BUILD.bazel or BUILD, reads BUILD.bazel, so they would not read the same root directives: keep one root BUILD file, BUILD.bazel or BUILD, and list its name first in -build_file_name";
        let cases: [(&[&str], Option<&str>, &str, Option<String>); 9] = [
            (&[], None, "BUILD.bazel", None),
            (&["BUILD"], None, "BUILD", None),
            (&["BUILD.bazel/"], None, "BUILD.bazel", None),
            (&["BUILD"], Some("BUILD"), "BUILD", None),
            (&[], Some("BUILD"), "BUILD", None),
            (&["BUILD"], Some("BUILD.bazel"), "BUILD.bazel", None),
            (
                &["BUILD.bazel"],
                Some("BUILD"),
                "BUILD",
                Some(format!("-build_file_name=BUILD: {problem}")),
            ),
            (
                &["BUILD.bazel", "BUILD"],
                Some("BUILD,BUILD.bazel"),
                "BUILD",
                Some(format!(
                    "-build_file_name=BUILD,BUILD.bazel: {}",
                    problem.replace("creates the root BUILD file BUILD", "reads the root BUILD file BUILD")
                )),
            ),
            (
                &["BUILD.in"],
                Some("BUILD.in"),
                "BUILD.in",
                Some(
                    "-build_file_name=BUILD.in: the target reads the root BUILD file BUILD.in, but aspect generate, which reads only a root BUILD.bazel or BUILD, creates BUILD.bazel, so they would not read the same root directives: keep one root BUILD file, BUILD.bazel or BUILD, and list its name first in -build_file_name".to_owned(),
                ),
            ),
        ];
        for (files, arg, want, want_problem) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            for f in files {
                match f.strip_suffix('/') {
                    Some(dir) => fs::create_dir(root.join(dir)).unwrap(),
                    None => write(root, f, ""),
                }
            }
            let directives = names(arg);
            assert_eq!(
                root_build_file(root, &directives).unwrap(),
                want,
                "{files:?} {arg:?}"
            );
            assert_eq!(
                root_build_file_problem(root, &directives).unwrap(),
                want_problem,
                "{files:?} {arg:?}"
            );
        }
    }

    /// A root `build.bazel` is no BUILD file to Gazelle or `aspect generate`,
    /// which match names exactly. On a case-insensitive file system, where
    /// `BUILD.bazel` opens it, setup stops rather than write there; on a
    /// case-sensitive one, it creates `BUILD.bazel`. A `build` directory
    /// that `BUILD` opens is left to the write, which fails on it.
    #[test]
    fn stops_on_a_root_build_file_only_the_file_system_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "build.bazel", "");
        write(root, "build/x.go", "");
        write(
            root,
            "tools/BUILD.bazel",
            "gazelle(name = \"gazelle\", prefix = \"example.com/m\")\ngazelle(name = \"named\", prefix = \"example.com/m\", args = [\"-build_file_name=BUILD\"])\n",
        );
        let m = migrate_listing(root, "//tools:named").unwrap();
        assert!(m.unsupported.is_empty(), "{m:?}");
        let m = migrate_listing(root, "//tools:gazelle").unwrap();
        if root.join("BUILD.bazel").exists() {
            assert_eq!(
                m.unsupported,
                [
                    "the root holds build.bazel, which the file system opens as BUILD.bazel, but Gazelle and aspect generate match BUILD file names exactly, so neither reads it as the root BUILD file: rename it to BUILD.bazel"
                ]
            );
        } else {
            assert!(m.unsupported.is_empty(), "{m:?}");
            assert_eq!(root_build_file(root, &m.directives).unwrap(), "BUILD.bazel");
        }
        fs::rename(root.join("build.bazel"), root.join("BUILD.bazel")).unwrap();
        let m = migrate_listing(root, "//tools:gazelle").unwrap();
        assert!(m.unsupported.is_empty(), "{m:?}");
    }

    /// Setup stops rather than create a root `BUILD.bazel` that Bazel would
    /// read in place of the `BUILD` file it reads now: one the rule's
    /// `-build_file_name` leaves out, or, on a case-insensitive file system,
    /// a `build` file that `BUILD` opens. A `BUILD` directory is no BUILD
    /// file to Bazel.
    #[test]
    fn stops_rather_than_create_a_root_build_file_bazel_reads_in_place_of_its_own() {
        let rules = "gazelle(name = \"gazelle\", prefix = \"example.com/m\")\ngazelle(name = \"named\", prefix = \"example.com/m\", args = [\"-build_file_name=BUILD.bazel\"])\n";
        let message = |held: &str, it: &str| {
            format!(
                "Bazel reads {held} as the root BUILD file, but the root holds no BUILD.bazel, so setup would create BUILD.bazel, which Bazel reads in its place, and the root package would lose its targets: rename {it} to BUILD.bazel"
            )
        };
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "tools/BUILD.bazel", rules);
        write(root, "BUILD", "");
        let m = migrate_listing(root, "//tools:gazelle").unwrap();
        assert!(m.unsupported.is_empty(), "{m:?}");
        let m = migrate_listing(root, "//tools:named").unwrap();
        assert_eq!(m.unsupported, [message("BUILD", "BUILD")]);
        fs::remove_file(root.join("BUILD")).unwrap();
        fs::create_dir(root.join("BUILD")).unwrap();
        let m = migrate_listing(root, "//tools:named").unwrap();
        assert!(m.unsupported.is_empty(), "{m:?}");

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "tools/BUILD.bazel", rules);
        write(root, "build", "");
        let m = migrate_listing(root, "//tools:gazelle").unwrap();
        if root.join("BUILD").exists() {
            assert_eq!(
                m.unsupported,
                [message(
                    "build, which the file system opens as BUILD,",
                    "build"
                )]
            );
        } else {
            assert!(m.unsupported.is_empty(), "{m:?}");
        }
    }

    /// Every key a flag becomes a root directive of says what a root
    /// directive does to it.
    #[test]
    fn every_directive_key_says_what_a_root_directive_does_to_it() {
        let keys = FLAGS
            .iter()
            .filter_map(|(_, _, f)| match f {
                Flag::Directive { directive, .. } => Some(*directive),
                _ => None,
            })
            .chain(["exclude", "build_file_name", "lang"]);
        for key in keys {
            assert!(root_directive(key).is_some(), "{key}");
        }
    }

    /// A root directive of a key that holds one value replaces the rule's,
    /// so it is left out, with a note when the values differ; one that does
    /// not count leaves it in: of a key whose values add up, with a value
    /// Gazelle does not accept, of an Orion-only key under `# gazelle:`, or
    /// the root `prefix` beside `go_prefix`. The last directive of the key
    /// counts, a `directive_file`'s lines among them, which Gazelle reads
    /// only when a `# gazelle:` line names the file.
    #[test]
    fn leaves_out_what_the_root_build_file_replaces() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "conf/directives",
            "go_naming_convention import_alias\n",
        );
        let profile = bazel_starlark::profiles::default_profile();
        let rule = |k: &str, v: &str| vec![(k.to_owned(), v.to_owned())];
        let run = |text: &str, directives: Vec<(String, String)>| {
            not_overridden_by_root(root, "BUILD.bazel", text, &directives, &profile).unwrap()
        };
        let nc = rule("go_naming_convention", "go_default_library");

        let (kept, notes) = run("# gazelle:go_naming_convention import\n", nc.clone());
        assert!(kept.is_empty());
        assert_eq!(
            notes,
            [
                "BUILD.bazel sets `# gazelle:go_naming_convention import`, which takes the place of the rule's go_naming_convention \"go_default_library\" in Gazelle, so setup leaves that out"
            ]
        );
        let (kept, notes) = run("# aspect:go_naming_convention import\n", nc.clone());
        assert!(kept.is_empty());
        assert_eq!(
            notes,
            [
                "BUILD.bazel sets `# aspect:go_naming_convention import`, so setup leaves out the rule's go_naming_convention \"go_default_library\", which Gazelle runs with, as it reads no # aspect: directives; set the directive to \"go_default_library\" to keep that"
            ]
        );
        let same = "# gazelle:go_naming_convention import\n# aspect:go_naming_convention go_default_library\n";
        assert_eq!(run(same, nc.clone()), (vec![], vec![]));
        let (kept, notes) = run("# gazelle:directive_file conf/directives\n", nc.clone());
        assert!(kept.is_empty());
        assert_eq!(
            notes,
            [
                "conf/directives (a directive_file of BUILD.bazel) sets `# gazelle:go_naming_convention import_alias`, which takes the place of the rule's go_naming_convention \"go_default_library\" in Gazelle, so setup leaves that out"
            ]
        );
        let (kept, notes) = run("# aspect:directive_file conf/directives\n", nc.clone());
        assert!(kept.is_empty());
        assert_eq!(
            notes,
            [
                "conf/directives (a directive_file of BUILD.bazel) sets `# gazelle:go_naming_convention import_alias`, so setup leaves out the rule's go_naming_convention \"go_default_library\", which Gazelle runs with, as it reads no # aspect: directives; set the directive to \"go_default_library\" to keep that"
            ]
        );

        for (text, directives) in [
            ("", nc.clone()),
            ("# gazelle:go_naming_convention bogus\n", nc.clone()),
            ("# gazelle:exclude a\n", rule("exclude", "b")),
            ("# gazelle:build_tags a\n", rule("build_tags", "b")),
            ("# gazelle:go_prefix a\n", rule("go_prefix", "b")),
            ("# gazelle:prefix a\n", rule("go_prefix", "b")),
        ] {
            assert_eq!(
                run(text, directives.clone()),
                (directives, vec![]),
                "{text}"
            );
        }
        let (kept, notes) = run("# aspect:go_prefix a\n", rule("go_prefix", "b"));
        assert!(kept.is_empty() && notes.len() == 1, "{notes:?}");

        let mode = rule("go_repository_mode", "1");
        assert_eq!(
            run("# aspect:go_repository_mode true\n", mode.clone()),
            (vec![], vec![])
        );
        let (kept, notes) = run("# aspect:go_repository_mode F\n", mode.clone());
        assert!(kept.is_empty() && notes.len() == 1, "{notes:?}");
        let (kept, notes) = run("# aspect:go_prefix 1\n", rule("go_prefix", "true"));
        assert!(kept.is_empty() && notes.len() == 1, "{notes:?}");
        assert!(
            missing_directives(
                "BUILD.bazel",
                "# aspect:go_repository_mode T\n",
                &mode,
                &profile
            )
            .unwrap()
            .is_empty()
        );
        assert_eq!(
            missing_directives(
                "BUILD.bazel",
                "# aspect:exclude true\n",
                &rule("exclude", "1"),
                &profile
            )
            .unwrap(),
            rule("exclude", "1")
        );

        let missing = not_overridden_by_root(
            root,
            "BUILD.bazel",
            "# gazelle:directive_file nope\n",
            &nc,
            &profile,
        );
        assert!(
            missing
                .unwrap_err()
                .to_string()
                .starts_with("reading nope, a directive_file of BUILD.bazel: "),
        );
        let unknown =
            not_overridden_by_root(root, "BUILD.bazel", "", &rule("nonesuch", "x"), &profile);
        assert_eq!(
            unknown.unwrap_err().to_string(),
            "setup cannot tell whether a root nonesuch directive replaces the value the rule gives it or adds to it, so it cannot write nonesuch \"x\""
        );
    }

    #[test]
    fn notes_that_gitignore_files_apply_unless_the_target_turns_them_off() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "BUILD.bazel",
            r#"
gazelle(name = "gazelle")
gazelle(name = "off", args = ["-gitignore=false"])
aspect_gazelle(name = "aspect", languages = ["js"])
aspect_gazelle(name = "aspect_off", languages = ["js"], args = ["-gitignore=false"])
gazelle(name = "runner", gazelle = "@aspect_gazelle_runner//bin/gazelle", env = {"ENABLE_LANGUAGES": "js"})
"#,
        );
        let m = migrate(root, "//:gazelle").unwrap();
        assert_eq!(m.notes, [GITIGNORE_NOTE]);
        assert!(m.flags.is_empty());
        let m = migrate(root, "//:off").unwrap();
        assert!(m.notes.is_empty());
        assert_eq!(m.flags, ["--gitignore=false"]);
        let m = migrate(root, "//:aspect").unwrap();
        assert!(m.notes.is_empty() && m.flags.is_empty(), "{m:?}");
        let m = migrate(root, "//:aspect_off").unwrap();
        assert_eq!(m.flags, ["--gitignore=false"]);
        assert!(m.unsupported.is_empty(), "{m:?}");
        let m = migrate(root, "//:runner").unwrap();
        assert!(m.notes.is_empty() && m.flags.is_empty(), "{m:?}");
    }

    #[test]
    fn adds_directives_after_the_loads_once() {
        let profile = bazel_starlark::profiles::default_profile();
        let text = "load(\"@rules_go//go:def.bzl\", \"go_library\")\n\n# gazelle:exclude vendor\n\ngo_library(\n    name = \"m\",\n)\n";
        let directives = [
            ("exclude".to_owned(), "vendor".to_owned()),
            ("go_prefix".to_owned(), "example.com/m".to_owned()),
        ];
        let got = with_directives("BUILD.bazel", text, &directives, &profile)
            .unwrap()
            .unwrap();
        assert_eq!(
            got,
            "load(\"@rules_go//go:def.bzl\", \"go_library\")\n\n# aspect:go_prefix example.com/m\n\n# gazelle:exclude vendor\n\ngo_library(\n    name = \"m\",\n)\n"
        );
        assert_eq!(
            with_directives("BUILD.bazel", &got, &directives, &profile).unwrap(),
            None
        );
        assert_eq!(
            with_directives("BUILD.bazel", "", &directives[1..], &profile)
                .unwrap()
                .unwrap(),
            "# aspect:go_prefix example.com/m\n"
        );
        let crlf = text.replace('\n', "\r\n");
        let got = with_directives("BUILD.bazel", &crlf, &directives, &profile)
            .unwrap()
            .unwrap();
        assert_eq!(
            got,
            "load(\"@rules_go//go:def.bzl\", \"go_library\")\r\n\r\n# aspect:go_prefix example.com/m\r\n\r\n# gazelle:exclude vendor\r\n\r\ngo_library(\r\n    name = \"m\",\r\n)\r\n"
        );
        assert_eq!(
            with_directives("BUILD.bazel", &got, &directives, &profile).unwrap(),
            None
        );
    }

    /// `aspect generate` reads an Orion-only key under `# aspect:` alone, so
    /// a `# gazelle:` line of it does not have the directive; one of a
    /// Gazelle key does.
    #[test]
    fn a_gazelle_line_of_an_aspect_only_key_does_not_have_the_directive() {
        let profile = bazel_starlark::profiles::default_profile();
        let text = "# gazelle:go_prefix example.com/m\n# gazelle:exclude vendor\n";
        let directives = [
            ("go_prefix".to_owned(), "example.com/m".to_owned()),
            ("exclude".to_owned(), "vendor".to_owned()),
        ];
        assert_eq!(
            missing_directives("BUILD.bazel", text, &directives, &profile).unwrap(),
            directives[..1]
        );
        let got = with_directives("BUILD.bazel", text, &directives, &profile)
            .unwrap()
            .unwrap();
        assert_eq!(
            got,
            "# aspect:go_prefix example.com/m\n\n# gazelle:go_prefix example.com/m\n# gazelle:exclude vendor\n"
        );
        assert_eq!(
            missing_directives("BUILD.bazel", &got, &directives, &profile).unwrap(),
            []
        );
    }

    #[test]
    fn writes_the_language_order_call_once_replacing_one_that_differs() {
        let order = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let text =
            "use_generate_language(\"x.axl\", \"x\")\naxl_local_dep(name = \"y\", path = \"y\")";
        let got = with_language_order(text, &order(&["y", "x"]))
            .unwrap()
            .unwrap();
        assert_eq!(
            got,
            "use_generate_language(\"x.axl\", \"x\")\naxl_local_dep(name = \"y\", path = \"y\")\n\ngenerate_language_order([\n    \"y\",\n    \"x\",\n])\n"
        );
        assert_eq!(
            with_language_order(&got, &order(&["y", "x"])).unwrap(),
            None
        );
        let edited = format!("{got}# after\n");
        assert_eq!(
            with_language_order(&edited, &order(&["x", "y"]))
                .unwrap()
                .unwrap(),
            "use_generate_language(\"x.axl\", \"x\")\naxl_local_dep(name = \"y\", path = \"y\")\n\ngenerate_language_order([\n    \"x\",\n    \"y\",\n])\n# after\n"
        );
        assert_eq!(
            with_language_order("", &order(&["x"])).unwrap().unwrap(),
            "generate_language_order([\n    \"x\",\n])\n"
        );
    }

    /// The lines setup adds to a root `MODULE.aspect` end as the file's
    /// do: `\r\n` in a file whose first line ends so, appended or in
    /// place, with a call written either way, and `\n` otherwise.
    #[test]
    fn adds_lines_ending_as_the_file_does() {
        let order = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let crlf = "use_generate_language(\"x.axl\", \"x\")\r\n";
        let got = with_language_order(crlf, &order(&["x"])).unwrap().unwrap();
        assert_eq!(
            got,
            "use_generate_language(\"x.axl\", \"x\")\r\n\r\ngenerate_language_order([\r\n    \"x\",\r\n])\r\n"
        );
        assert_eq!(
            with_language_order(&got, &order(&["y", "x"]))
                .unwrap()
                .unwrap(),
            "use_generate_language(\"x.axl\", \"x\")\r\n\r\ngenerate_language_order([\r\n    \"y\",\r\n    \"x\",\r\n])\r\n"
        );
        for call in ["f(\n    a = 1,\n)", "f(\r\n    a = 1,\r\n)"] {
            assert_eq!(
                with_call_appended("g()\r\nh()", call),
                "g()\r\nh()\r\n\r\nf(\r\n    a = 1,\r\n)\r\n"
            );
            assert_eq!(
                with_call_appended("g()\n", call),
                "g()\n\nf(\n    a = 1,\n)\n"
            );
            assert_eq!(
                with_call_appended("g()", call),
                "g()\n\nf(\n    a = 1,\n)\n"
            );
        }
        assert_eq!(line_ending(""), "\n");
        assert_eq!(line_ending("a\nb\r\n"), "\n");
        assert_eq!(line_ending("a\r\nb\n"), "\r\n");
    }

    /// The flag goes into the call that declares the dependency and nowhere
    /// else: before a `)` on a line of its own, indented as the last
    /// argument (which gets the comma it lacks, and keeps its comment, but
    /// no second comma when one follows that comment), ending its line as
    /// the file does, or else after the last argument. A call that sets it
    /// `True` is left as it is.
    #[test]
    fn sets_auto_use_generate_languages_on_the_call_that_declares_the_dependency() {
        let set = |text: &str| with_auto_use_generate_languages(text, "go").unwrap();
        assert_eq!(
            set(
                "axl_local_dep(name = \"py\", path = \"py\")\naxl_local_dep(name = \"go\", path = \"go\")\n"
            ),
            "axl_local_dep(name = \"py\", path = \"py\")\naxl_local_dep(name = \"go\", path = \"go\", auto_use_generate_languages = True)\n"
        );
        assert_eq!(
            set(
                "axl_archive_dep(\n    name = \"go\",\n    urls = [\"https://x/go.tar.gz\"],\n    dev = True,  # pinned\n)\n"
            ),
            "axl_archive_dep(\n    name = \"go\",\n    urls = [\"https://x/go.tar.gz\"],\n    dev = True,  # pinned\n    auto_use_generate_languages = True,\n)\n"
        );
        assert_eq!(
            set("axl_local_dep(\n  name = \"go\",\n  path = \"go\"  # here\n)\n"),
            "axl_local_dep(\n  name = \"go\",\n  path = \"go\",  # here\n  auto_use_generate_languages = True,\n)\n"
        );
        assert_eq!(
            set("axl_local_dep(\n    name = \"go\",\n    path = \"go\")\n"),
            "axl_local_dep(\n    name = \"go\",\n    path = \"go\", auto_use_generate_languages = True)\n"
        );
        assert_eq!(
            set("axl_local_dep(\n    name = \"go\",\n    path = \"go\"  # a, b\n    ,\n)\n"),
            "axl_local_dep(\n    name = \"go\",\n    path = \"go\"  # a, b\n    ,\n    auto_use_generate_languages = True,\n)\n"
        );
        assert_eq!(
            set("axl_local_dep(\r\n    name = \"go\",\r\n    path = \"go\"\r\n)\r\n"),
            "axl_local_dep(\r\n    name = \"go\",\r\n    path = \"go\",\r\n    auto_use_generate_languages = True,\r\n)\r\n"
        );
        let on =
            "axl_local_dep(name = \"go\", path = \"go\", auto_use_generate_languages = True)\n";
        assert_eq!(set(on), on);
    }

    /// Setup sets the flag only where it can say exactly what the call
    /// declares: not on a dependency no top-level call names literally, nor
    /// over an explicit `False`, a value it cannot read, or arguments that
    /// may set it.
    #[test]
    fn leaves_auto_use_generate_languages_it_cannot_set_exactly_to_the_user() {
        let refused = |text: &str| {
            with_auto_use_generate_languages(text, "go")
                .unwrap_err()
                .to_string()
        };
        for text in [
            "def deps():\n    axl_local_dep(name = \"go\", path = \"go\")\n\ndeps()\n",
            "NAME = \"go\"\naxl_local_dep(name = NAME, path = \"go\")\n",
            "axl_local_dep(name = \"py\", path = \"py\")\n",
        ] {
            assert!(
                refused(text).starts_with("MODULE.aspect declares the dependency `go` other than with a top-level axl_local_dep or axl_archive_dep call whose name is written out"),
                "{text}"
            );
        }
        assert_eq!(
            refused(
                "axl_local_dep(name = \"go\", path = \"go\", auto_use_generate_languages = False)\n"
            ),
            "the axl_local_dep of `go` in MODULE.aspect sets auto_use_generate_languages = False, which setup does not overturn; set it to True to run its languages"
        );
        assert!(
            refused(
                "axl_local_dep(name = \"go\", path = \"go\", auto_use_generate_languages = ON)\n"
            )
            .contains("sets auto_use_generate_languages to a value that is not written out"),
        );
        assert!(
            refused("axl_local_dep(name = \"go\", path = \"go\", **FLAGS)\n")
                .contains("not passed by keyword may set auto_use_generate_languages"),
        );
    }

    /// Module versions compare as Bazel orders them: identifiers in turn,
    /// numbers by value, a pre-release before its release, build metadata
    /// ignored, and a BCR suffix after the release it patches.
    #[test]
    fn compares_module_versions_as_bazel_does() {
        for (v, floor, is_below) in [
            ("0.45.0", "0.46.0", Some(true)),
            ("0.46.0-rc2", "0.46.0", Some(true)),
            ("0.46.0", "0.46.0", Some(false)),
            ("0.46.0+build", "0.46.0", Some(false)),
            ("0.46.0.bcr.1", "0.46.0", Some(false)),
            ("0.54.0", "0.46.0", Some(false)),
            ("0.0.8", "0.0.9", Some(true)),
            ("0.0.10", "0.0.9", Some(false)),
            ("1", "0.46.0", Some(false)),
            ("", "0.46.0", None),
            ("0..1", "0.46.0", None),
        ] {
            assert_eq!(below(v, floor), is_below, "{v} below {floor}");
        }
    }

    /// The problem `aspect setup generate //:gazelle` reports, if any, about
    /// the release whose default languages the rule runs, with `build` the
    /// root BUILD file and `module` the root MODULE.bazel (none for None).
    fn defaults_stop(build: &str, module: Option<&str>) -> Option<String> {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "BUILD.bazel", build);
        if let Some(module) = module {
            write(root, "MODULE.bazel", module);
        }
        let m = migrate(root, "//:gazelle").unwrap();
        let found: Vec<&String> = m
            .unsupported
            .iter()
            .filter(|u| u.contains("which change across"))
            .collect();
        assert!(found.len() <= 1, "{found:?}");
        found.first().map(|s| s.to_string())
    }

    /// A rule that runs bazel-gazelle's defaults, through its own binary or a
    /// `gazelle_binary` naming `DEFAULT_LANGUAGES`, needs the root module to
    /// take bazel-gazelle at v0.46.0 or later, the first release with
    /// visibility among them: by its repository name, through an include
    /// (which may include itself), in a call written over several lines with
    /// comments and keywords in any order, and with no override that
    /// replaces the version.
    #[test]
    fn bazel_gazelle_defaults_need_a_release_that_has_them() {
        let own = "load(\"@gazelle//:def.bzl\", \"gazelle\")\ngazelle(name = \"gazelle\")\n";
        let dep = |v: &str| format!("bazel_dep(name = \"gazelle\", version = \"{v}\")\n");
        assert_eq!(defaults_stop(own, Some(&dep("0.46.0"))), None);
        for v in ["0.54.0", "0.55.0", "1.0.0-beta.2", "2.0.0-beta.3"] {
            assert_eq!(defaults_stop(own, Some(&dep(v))), None, "{v}");
        }
        assert_eq!(
            defaults_stop(own, Some(&dep("0.45.0"))).as_deref(),
            Some(
                "//:gazelle runs bazel-gazelle's own binary, built with its DEFAULT_LANGUAGES, which change across bazel-gazelle's releases, and MODULE.bazel depends on gazelle 0.45.0, before 0.46.0; setup knows those of 0.46.0 and later: name a gazelle_binary that lists the language labels in the rule's gazelle"
            )
        );
        assert_eq!(
            defaults_stop(own, None).as_deref(),
            Some(
                "//:gazelle runs bazel-gazelle's own binary, built with its DEFAULT_LANGUAGES, which change across bazel-gazelle's releases, and the repository has no MODULE.bazel to say which release it uses; setup knows those of 0.46.0 and later: name a gazelle_binary that lists the language labels in the rule's gazelle"
            )
        );
        assert!(
            defaults_stop(own, Some("bazel_dep(name = \"rules_go\", version = \"0.59.0\")\n"))
                .unwrap()
                .contains("and MODULE.bazel has no bazel_dep whose repository is @gazelle to say which release it uses;")
        );
        for (overridden, says) in [
            (
                "git_override(module_name = \"gazelle\", remote = \"https://x\", commit = \"abc\")\n",
                "and MODULE.bazel takes gazelle from a git_override, whose release setup cannot tell;",
            ),
            (
                "local_path_override(module_name = \"gazelle\", path = \"../gazelle\")\n",
                "and MODULE.bazel takes gazelle from a local_path_override, whose release setup cannot tell;",
            ),
            (
                "single_version_override(module_name = \"gazelle\", version = \"0.45.0\")\n",
                "and MODULE.bazel pins gazelle to 0.45.0 with a single_version_override, before 0.46.0;",
            ),
            (
                "single_version_override(module_name = \"gazelle\", version = V)\n",
                "and MODULE.bazel pins gazelle with a single_version_override whose version is not written out;",
            ),
        ] {
            let module = format!("{}{overridden}", dep("0.54.0"));
            assert!(
                defaults_stop(own, Some(&module)).unwrap().contains(says),
                "{overridden}"
            );
        }
        for patched in [
            "single_version_override(module_name = \"gazelle\", patches = [\"//:p.patch\"])\n",
            "single_version_override(module_name = \"gazelle\", version = \"\", patches = [\"//:p.patch\"])\n",
        ] {
            let module = format!("{}{patched}", dep("0.54.0"));
            assert_eq!(defaults_stop(own, Some(&module)), None, "{patched}");
        }
        // A nodep bazel_dep (repo_name = None) makes no repository, so the
        // one that does is the one compared.
        let nodep = format!(
            "bazel_dep(name = \"gazelle\", version = \"0.40.0\", repo_name = None)\n{}",
            dep("0.54.0")
        );
        assert_eq!(defaults_stop(own, Some(&nodep)), None);
        assert!(
            defaults_stop(
                own,
                Some("bazel_dep(name = \"gazelle_fork\", version = \"1.0.0\", repo_name = \"gazelle\")\n")
            )
            .unwrap()
            .contains("and MODULE.bazel takes @gazelle from the module gazelle_fork, not gazelle, whose releases setup knows;")
        );

        let renamed = "load(\"@bazel_gazelle//:def.bzl\", \"DEFAULT_LANGUAGES\", \"gazelle\", \"gazelle_binary\")\ngazelle_binary(name = \"bin\", languages = DEFAULT_LANGUAGES + [\"@rules_python_gazelle_plugin//python\"])\ngazelle(name = \"gazelle\", gazelle = \":bin\")\n";
        let module = "include(\"//tools:deps.MODULE.bazel\")\n";
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "BUILD.bazel", renamed);
        write(root, "MODULE.bazel", module);
        write(
            root,
            "tools/deps.MODULE.bazel",
            "include(\"//tools:deps.MODULE.bazel\")\nbazel_dep(\n    # Pinned.\n    version = \"0.44.0\",\n    repo_name = \"bazel_gazelle\",\n    name = \"gazelle\",\n)\n",
        );
        let m = migrate(root, "//:gazelle").unwrap();
        assert!(
            m.unsupported.contains(&"//:gazelle runs a gazelle_binary whose languages name bazel-gazelle's DEFAULT_LANGUAGES, which change across bazel-gazelle's releases, and MODULE.bazel depends on gazelle 0.44.0, before 0.46.0; setup knows those of 0.46.0 and later: list the language labels in the gazelle_binary's languages in place of DEFAULT_LANGUAGES".to_owned()),
            "{:?}",
            m.unsupported
        );

        let listed = "gazelle_binary(name = \"bin\", languages = [\"@gazelle//language/go\"])\ngazelle(name = \"gazelle\", gazelle = \":bin\")\n";
        assert_eq!(defaults_stop(listed, None), None);
    }

    /// An `aspect_gazelle` rule that runs aspect-gazelle's defaults (no
    /// `languages`, an empty one, or its `DEFAULT_LANGUAGES`) needs the root
    /// module to take the module it loads the macro from at v0.0.9 or later:
    /// before, the list was visibility, proto and Go, or the runner's own.
    #[test]
    fn aspect_gazelle_defaults_need_a_release_that_has_them() {
        let dep =
            |v: &str| format!("bazel_dep(name = \"aspect_gazelle_prebuilt\", version = \"{v}\")\n");
        let load = "load(\"@aspect_gazelle_prebuilt//:def.bzl\", \"DEFAULT_LANGUAGES\", \"aspect_gazelle\")\n";
        for (rule, relies) in [
            (
                "aspect_gazelle()\n",
                "is an aspect_gazelle rule that sets no languages, so it runs aspect-gazelle's default languages",
            ),
            (
                "aspect_gazelle(languages = [])\n",
                "is an aspect_gazelle rule whose languages are empty, so it runs aspect-gazelle's default languages",
            ),
            (
                "aspect_gazelle(languages = DEFAULT_LANGUAGES + [\"go\"], repo_config = \"@bazel_gazelle_go_repository_config//:WORKSPACE\")\n",
                "is an aspect_gazelle rule whose languages name aspect-gazelle's DEFAULT_LANGUAGES",
            ),
        ] {
            let build = format!("{load}{rule}");
            assert_eq!(defaults_stop(&build, Some(&dep("0.0.9"))), None, "{rule}");
            assert_eq!(
                defaults_stop(&build, Some(&dep("0.0.8"))),
                Some(format!(
                    "//:gazelle {relies}, which change across aspect-gazelle's releases, and MODULE.bazel depends on aspect_gazelle_prebuilt 0.0.8, before 0.0.9; setup knows those of 0.0.9 and later: list them in the rule's languages"
                )),
                "{rule}"
            );
        }
        let listed = format!("{load}aspect_gazelle(languages = [\"js\"])\n");
        assert_eq!(defaults_stop(&listed, None), None);
        // The source runner module's releases are not the prebuilt module's.
        assert!(
            defaults_stop(
                "load(\"@aspect_gazelle_runner//:def.bzl\", \"aspect_gazelle\")\naspect_gazelle()\n",
                Some("bazel_dep(name = \"aspect_gazelle_runner\", version = \"0.0.30\")\n")
            )
            .unwrap()
            .contains("and MODULE.bazel takes @aspect_gazelle_runner from the module aspect_gazelle_runner, not aspect_gazelle_prebuilt, whose releases setup knows;")
        );
        assert!(
            defaults_stop("aspect_gazelle()\n", Some(&dep("0.0.30")))
                .unwrap()
                .contains("and its BUILD file does not load aspect_gazelle, so setup cannot tell which module's release it uses;")
        );
    }
}
