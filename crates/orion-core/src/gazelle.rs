//! What a repository's Gazelle target runs, and the one-time migration of it
//! to `aspect generate`'s configuration.
//!
//! Orion reads its configuration from directives, never from a `gazelle`
//! rule. A repository that passes Gazelle arguments through its rule (`args`,
//! `extra_args`, `prefix`, `external`, `build_tags`, `command`) or picks its
//! languages with a `gazelle_binary` moves them once, with [`migrate`]:
//!
//! - [`find_rule`] reads the target's rule from its package's BUILD file: a
//!   `gazelle` or `gazelle_test` rule of bazel-gazelle, or an `aspect_gazelle`
//!   macro (whose `<name>.check` sibling is the same rule in diff mode),
//!   following a local `alias`. Only literal attribute values are read;
//!   [`GazelleRule::opaque`] names the rest, and [`migrate`] reports each it
//!   would read as having no equivalent rather than read it as its default.
//! - [`languages`] are the Orion languages it runs: an `aspect_gazelle` rule's
//!   `languages`, an `ENABLE_LANGUAGES` entry in the rule's `env`, or the
//!   `languages` of the local `gazelle_binary` its `gazelle` attribute names
//!   (bazel-gazelle's `DEFAULT_LANGUAGES` when it names none), and
//!   [`Migration::extension_files`] the aspect-gazelle orion extension files
//!   it runs, which the languages ported in place replace.
//! - [`runner_args`] are its arguments as bazel-gazelle's runner script
//!   builds them.
//! - [`FLAGS`] says what each Gazelle flag is in Orion: a run option, the root
//!   value of a directive, or nothing Orion has.
//!
//! [`migrate`] turns the arguments into `# aspect:` directives for the root
//! BUILD file, the `aspect generate` flags that stay on the command line,
//! what has no equivalent, and notes where `aspect generate` behaves
//! otherwise than the target's generator; [`with_directives`] adds the
//! directives to the root BUILD file, and [`with_language_order`] writes the
//! run order into the root `MODULE.aspect`. The parity harness derives its
//! reference invocations from the same reading.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use starlark_cst::{CallExpr, Expr};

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
    ("custom-load", Arity::Value, Flag::Foreign),
    ("gitignore", Arity::Bool, Flag::Core),
];

const fn directive(name: &'static str) -> Flag {
    Flag::Directive {
        directive: name,
        join: None,
    }
}

/// The flag `name`: how it takes its value and what it is.
pub fn flag(name: &str) -> Option<(Arity, Flag)> {
    FLAGS
        .iter()
        .find(|(n, ..)| *n == name)
        .map(|(_, a, f)| (*a, *f))
}

/// Gazelle's spelling of a boolean flag value, as Go's `strconv.ParseBool`.
pub fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// The commands bazel-gazelle's runner recognizes as a first argument.
pub const COMMANDS: &[&str] = &["fix", "update", "help", "update-repos"];

/// A rule's attribute values, as far as they are literal.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GazelleRule {
    pub kind: String,
    pub strings: BTreeMap<String, String>,
    pub lists: BTreeMap<String, Vec<String>>,
    /// The literal entries of each dict.
    pub dicts: BTreeMap<String, BTreeMap<String, String>>,
    /// What is not literal: the name of an attribute, `<dict> <key>` for a
    /// dict entry with a literal key, the dict's name for one without, or
    /// [`UNNAMED`] for arguments not passed by keyword.
    pub opaque: BTreeSet<String>,
}

/// The [`GazelleRule::opaque`] entry for arguments not passed by keyword,
/// such as `**kwargs`, which may set any attribute.
pub const UNNAMED: &str = "*";

/// `//pkg:name` as its package and name; `//pkg` names `pkg`'s last segment.
pub fn split_label(label: &str) -> Result<(String, String)> {
    let Some(rest) = label.strip_prefix("//") else {
        bail!("target {label:?} is not an absolute label");
    };
    Ok(match rest.split_once(':') {
        Some((p, n)) => (p.to_owned(), n.to_owned()),
        None => (
            rest.to_owned(),
            rest.rsplit('/').next().unwrap_or(rest).to_owned(),
        ),
    })
}

/// The BUILD file of package `pkg`, by path from the root and parsed, or None
/// when it has none. Fails when it does not parse.
fn read_package(root: &Path, pkg: &str) -> Result<Option<(String, bazel_starlark::BazelFile)>> {
    for name in ["BUILD.bazel", "BUILD"] {
        let rel = if pkg.is_empty() {
            name.to_owned()
        } else {
            format!("{pkg}/{name}")
        };
        let path = root.join(&rel);
        if path.is_file() {
            let text = fs::read_to_string(&path)?;
            let f =
                bazel_starlark::parse(&rel, &text).map_err(|e| anyhow::anyhow!("{rel}: {e}"))?;
            return Ok(Some((rel, f)));
        }
    }
    Ok(None)
}

/// The rule named `name` in package `pkg` of the repository at `root`,
/// following a local alias, or the `aspect_gazelle` macro whose `.check`
/// sibling `name` is. An `aspect_gazelle` macro without a `name` is named
/// `gazelle`, its default; a rule whose `name` is not literal is none.
pub fn find_rule(root: &Path, pkg: &str, name: &str) -> Result<GazelleRule> {
    let Some((rel, f)) = read_package(root, pkg)? else {
        bail!("package //{pkg} has no BUILD file");
    };
    let default_languages = default_languages_name(&f.file);
    let literal_rule = |call| literal_rule(call, default_languages);
    let calls: Vec<&CallExpr> = f.file.calls().collect();
    let named = |n: &str| {
        calls.iter().copied().find(|c| match c.kwarg("name") {
            Some(given) => given.as_str() == Some(n),
            None => c.function_name().as_deref() == Some("aspect_gazelle") && n == "gazelle",
        })
    };
    if let Some(call) = named(name) {
        let rule = literal_rule(call);
        if rule.kind == "alias" {
            let actual = rule.strings.get("actual").context("alias without actual")?;
            let local = actual.strip_prefix(':').map(str::to_owned).or_else(|| {
                actual
                    .strip_prefix("//")
                    .and_then(|r| r.split_once(':'))
                    .filter(|(p, _)| *p == pkg)
                    .map(|(_, n)| n.to_owned())
            });
            let Some(target) = local else {
                bail!("{rel}: {name} is an alias of {actual}, outside the package");
            };
            return find_rule(root, pkg, &target);
        }
        return Ok(rule);
    }
    if let Some(base) = name.strip_suffix(".check")
        && let Some(call) = named(base)
        && call.function_name().as_deref() == Some("aspect_gazelle")
    {
        return Ok(literal_rule(call));
    }
    bail!("{rel}: no rule named {name:?}")
}

/// The name `file` loads bazel-gazelle's `DEFAULT_LANGUAGES` under, from the
/// `def.bzl` of a repository named `gazelle` or `bazel_gazelle`, the names
/// its module and its WORKSPACE setup give it.
fn default_languages_name(file: &starlark_cst::File) -> Option<&str> {
    file.stmts.iter().find_map(|s| {
        let Expr::Load(l) = s else { return None };
        if !matches!(
            l.module.value.as_slice(),
            b"@gazelle//:def.bzl" | b"@bazel_gazelle//:def.bzl"
        ) {
            return None;
        }
        l.from
            .iter()
            .zip(&l.to)
            .find(|(from, _)| from.as_str() == Some("DEFAULT_LANGUAGES"))
            .and_then(|(_, to)| to.as_str())
    })
}

/// The literal attributes of the rule `call`, and the names of the rest (see
/// [`GazelleRule`]). `default_languages` is the name its file loads
/// bazel-gazelle's `DEFAULT_LANGUAGES` under, read as that list only in a
/// `gazelle_binary`'s `languages`.
fn literal_rule(call: &CallExpr, default_languages: Option<&str>) -> GazelleRule {
    let mut rule = GazelleRule {
        kind: call.function_name().unwrap_or_default(),
        ..GazelleRule::default()
    };
    for arg in &call.list {
        let (Some(key), Expr::Assign(a)) = (arg.kwarg_name(), arg) else {
            rule.opaque.insert(UNNAMED.to_owned());
            continue;
        };
        let named = (rule.kind == "gazelle_binary" && key == "languages")
            .then_some(default_languages)
            .flatten();
        if let Some(s) = eval_string(&a.rhs) {
            rule.strings.insert(key.to_owned(), s);
        } else if let Some(l) = eval_list(&a.rhs, named) {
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

/// bazel-gazelle's `DEFAULT_LANGUAGES`.
const DEFAULT_LANGUAGES: [&str; 3] = [
    "@bazel_gazelle//language/bazel/visibility",
    "@bazel_gazelle//language/proto",
    "@bazel_gazelle//language/go",
];

/// aspect-gazelle's `DEFAULT_LANGUAGES`, which an `aspect_gazelle` rule runs
/// when it sets no `languages`.
const ASPECT_DEFAULT_LANGUAGES: [&str; 5] =
    ["visibility_extension", "proto", "starlark", "python", "js"];

/// A list of string literals, the name `default_languages` for
/// bazel-gazelle's `DEFAULT_LANGUAGES`, or a `+` of those.
fn eval_list(x: &Expr, default_languages: Option<&str>) -> Option<Vec<String>> {
    match x {
        Expr::List(l) => l
            .list
            .iter()
            .map(|e| e.as_str().map(str::to_owned))
            .collect(),
        Expr::Ident(i) if Some(i.name.as_str()) == default_languages => {
            Some(DEFAULT_LANGUAGES.map(String::from).to_vec())
        }
        Expr::Binary(b) if b.op == "+" => {
            let mut l = eval_list(&b.x, default_languages)?;
            l.extend(eval_list(&b.y, default_languages)?);
            Some(l)
        }
        _ => None,
    }
}

/// The Orion extensions a rule of package `pkg` runs, in its order, each
/// named as its module under `orion/extensions/` (see [`language_name`]).
/// Fails when the attribute they come from is not written out literally
/// (see [`unread_languages`]).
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
    if let Some(langs) = rule
        .dicts
        .get("env")
        .and_then(|e| e.get("ENABLE_LANGUAGES"))
    {
        return langs.split(',').map(from_aspect_name).collect();
    }
    let labels = match rule.strings.get("gazelle") {
        None => DEFAULT_LANGUAGES.map(String::from).to_vec(),
        Some(bin) => {
            let name = bin
                .strip_prefix(':')
                .or_else(|| bin.strip_prefix(&format!("//{pkg}:")))
                .or_else(|| (!bin.contains(':') && !bin.starts_with('@')).then_some(bin.as_str()))
                .with_context(|| format!("gazelle binary {bin} is not in package //{pkg}"))?;
            let bin_rule = find_rule(root, pkg, name)?;
            if bin_rule.kind != "gazelle_binary" {
                bail!("{bin} is a {}, not a gazelle_binary", bin_rule.kind);
            }
            bin_rule.lists.get("languages").cloned().with_context(|| {
                format!("{bin}: languages is not written out literally, so setup cannot tell which languages the rule runs; write the labels out (bazel-gazelle's DEFAULT_LANGUAGES, loaded from its def.bzl, may stay)")
            })?
        }
    };
    labels.iter().map(|l| from_language_label(l)).collect()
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
    let enabled = rule
        .dicts
        .get("env")
        .is_some_and(|e| e.contains_key("ENABLE_LANGUAGES"));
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

/// What has no equivalent when the attribute `opaque` of `rule` (a
/// [`GazelleRule::opaque`] entry) is not written out literally, and how to
/// fix it; None when setup does not read it, such as `data`, or an
/// `aspect_gazelle` rule's `ENABLE_LANGUAGES`, which its macro replaces.
fn unread_message(rule: &GazelleRule, opaque: &str) -> Option<String> {
    let aspect = rule.kind == "aspect_gazelle";
    let enabled = rule
        .dicts
        .get("env")
        .is_some_and(|e| e.contains_key("ENABLE_LANGUAGES"));
    Some(match opaque {
        UNNAMED => "arguments not passed by keyword (such as **kwargs): setup cannot tell which attributes they set; pass each attribute by keyword, written out".to_owned(),
        "env" => "env: not a literal dict of strings, so setup cannot read it; write it out".to_owned(),
        "extensions" if aspect => "extensions: not a literal list of labels, so setup cannot tell which files the rule runs; write the labels out".to_owned(),
        "languages" if aspect => format!(
            "languages: not a literal list of language names, so setup cannot tell which languages the rule runs; write the names out (aspect-gazelle's DEFAULT_LANGUAGES is {})",
            ASPECT_DEFAULT_LANGUAGES.map(|l| format!("\"{l}\"")).join(", ")
        ),
        "gazelle" if !aspect && !enabled => "gazelle: not written out literally, so setup cannot tell which languages the rule runs; write the gazelle_binary's label out".to_owned(),
        a if RUNNER_ATTRIBUTES.contains(&a) => {
            format!("{a}: not written out literally, so setup cannot read it; write it out")
        }
        a => {
            let key = a.strip_prefix("env ")?;
            if !READ_ENV.contains(&key) {
                format!("env {key}: aspect generate reads no environment")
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
///   its macro sets `ORION_EXTENSIONS` from them alone;
/// - for another rule, the comma-separated entries of an `ORION_EXTENSIONS`
///   entry in its `env`: each a path from the repository root, or a
///   `$(rootpath <label>)`, `$(execpath <label>)` or `$(location <label>)`
///   that aspect-gazelle's prebuilt runner expands to the file of the label,
///   which for a source file of the main repository is its path.
///
/// Each label is read by [`label_file`]: one of another repository, or that
/// names a rule setup cannot follow to one file, is
/// [`Migration::unsupported`], as is an entry that makes other use of `$(`.
/// Any of those, or a list not written out literally (which [`migrate`]
/// reports), makes the migration [`Migration::incomplete`]. Fails when an
/// extension is no label.
fn add_extension_files(
    root: &Path,
    pkg: &str,
    rule: &GazelleRule,
    m: &mut Migration,
) -> Result<()> {
    let mut main_names = None;
    let opaque = |a: &str| rule.opaque.contains(a);
    if rule.kind != "aspect_gazelle" {
        m.extension_files_from = "ORION_EXTENSIONS";
        if opaque(UNNAMED) || opaque("env") || opaque("env ORION_EXTENSIONS") {
            m.incomplete = true;
        }
        let Some(v) = rule
            .dicts
            .get("env")
            .and_then(|e| e.get("ORION_EXTENSIONS"))
        else {
            return Ok(());
        };
        for entry in v.split(',').map(str::trim).filter(|f| !f.is_empty()) {
            match location_label(entry) {
                Some(label) => add_label_file(root, pkg, label, entry, m, &mut main_names)?,
                None if entry.contains("$(") => {
                    m.incomplete = true;
                    m.unsupported.push(format!(
                        "ORION_EXTENSIONS {entry}: setup expands only an entry that is all one $(rootpath <label>), $(execpath <label>) or $(location <label>); write the path, or one of those"
                    ));
                }
                None => m.extension_files.push(entry.to_owned()),
            }
        }
        return Ok(());
    }
    m.extension_files_from = "extensions";
    if opaque(UNNAMED) || opaque("extensions") {
        m.incomplete = true;
    }
    for label in rule.lists.get("extensions").into_iter().flatten() {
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
    let file = if in_main_repo(root, &l, main_names)? {
        label_file(root, l, main_names)?
    } else {
        LabelFile::OtherRepository
    };
    if !matches!(file, LabelFile::Path(_)) {
        m.incomplete = true;
    }
    match file {
        LabelFile::Path(path) => m.extension_files.push(path),
        LabelFile::OtherRepository => m.unsupported.push(format!(
            "{from} {written}: a file of another repository, which no module can port in place; port it into this repository, declare its languages with use_generate_language in MODULE.aspect and list the port in {from} instead"
        )),
        LabelFile::Unknown => m.unsupported.push(format!(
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

/// What file an extension label names (see [`label_file`]).
enum LabelFile {
    /// The file's path from the repository root.
    Path(String),
    /// It is a file of another repository.
    OtherRepository,
    /// It names a rule setup cannot follow to one file.
    Unknown,
}

/// The file the main-repository label `l` names, as the runner's
/// `$(rootpath)` reads it. A rule of that name in its package's BUILD file
/// (`BUILD.bazel`, else `BUILD`, as Bazel reads them) comes before a file of
/// that name, as in Bazel: an `alias`, or a `filegroup` of one source, is
/// followed to its target, as far as they are literal; any other rule, or a
/// cycle, is [`LabelFile::Unknown`]. With no such rule, the label names the
/// source file at its package's path joined with its name, whether or not
/// it exists. `main_names` is as [`in_main_repo`] caches it. Fails when a
/// BUILD file it reads does not parse.
fn label_file(
    root: &Path,
    mut l: Label,
    main_names: &mut Option<Vec<String>>,
) -> Result<LabelFile> {
    let mut seen = Vec::new();
    loop {
        let rule = read_package(root, &l.pkg)?.and_then(|(_, f)| {
            f.file
                .calls()
                .find(|c| c.kwarg("name").and_then(Expr::as_str) == Some(l.name.as_str()))
                .map(|c| literal_rule(c, None))
        });
        let Some(rule) = rule else {
            return Ok(LabelFile::Path(if l.pkg.is_empty() {
                l.name
            } else {
                format!("{}/{}", l.pkg, l.name)
            }));
        };
        let next = match rule.kind.as_str() {
            "alias" => rule.strings.get("actual"),
            "filegroup" => rule
                .lists
                .get("srcs")
                .filter(|s| s.len() == 1)
                .map(|s| &s[0]),
            _ => None,
        };
        let Some(next) = next.and_then(|n| Label::parse_unchecked(n).ok()) else {
            return Ok(LabelFile::Unknown);
        };
        if seen.contains(&l) {
            return Ok(LabelFile::Unknown);
        }
        let next = next.abs("", &l.pkg);
        if !in_main_repo(root, &next, main_names)? {
            return Ok(LabelFile::OtherRepository);
        }
        seen.push(std::mem::replace(&mut l, next));
    }
}

/// The Orion language of a Gazelle language package label.
fn from_language_label(label: &str) -> Result<String> {
    let pkg = label
        .split_once("//")
        .map(|(_, r)| r)
        .unwrap_or(label)
        .split(':')
        .next()
        .unwrap_or("");
    Ok(match pkg {
        "language/go" => "go",
        "language/proto" => "proto",
        "language/bazel/visibility" | "language/defaults" => "visibility",
        "language/cc" => "cc",
        "bzl" if label.contains("skylib") => "bzl",
        "python" if label.contains("python") => "python",
        _ => bail!("unknown Gazelle language {label:?}"),
    }
    .to_owned())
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

/// The Orion extension of an aspect-gazelle language name.
pub fn from_aspect_name(name: &str) -> Result<String> {
    Ok(match name {
        "starlark" => "bzl",
        "visibility_extension" => "visibility",
        "js" | "kotlin" | "orion" | "proto" | "go" | "python" | "cc" | "buf" => name,
        _ => bail!("unknown aspect-gazelle language {name:?}"),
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
/// `command`, `-external`, `-go_prefix` (from `prefix`), `-build_tags` and
/// `extra_args`, then its `args` and `extra`, which replace all of the former
/// when they start with a command. The first argument is the command.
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
    generated.extend(rule.lists.get("extra_args").cloned().unwrap_or_default());
    let mut dollar_at = rule.lists.get("args").cloned().unwrap_or_default();
    dollar_at.extend(extra.iter().cloned());
    if dollar_at
        .first()
        .is_some_and(|a| COMMANDS.contains(&a.as_str()))
    {
        dollar_at
    } else {
        generated.extend(dollar_at);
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
    /// either, or could not follow an extension to a file of this
    /// repository. Each such cause is [`Self::unsupported`]. A configured
    /// language may then be one the target runs.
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

/// The note for a Gazelle target, whose generator reads the files
/// `.gitignore` files match, which `aspect generate` leaves out by default.
pub const GITIGNORE_NOTE: &str = "aspect generate leaves out what .gitignore files match and git does not track, which Gazelle reads; add --gitignore=false to generate for those files too";

/// The migration of the Gazelle target `target` (an absolute label) of the
/// repository at `root`: what [`runner_args`] gives for its rule, as
/// directives, flags and what has no equivalent, and, for a rule that runs
/// Gazelle rather than aspect-gazelle (which honours `.gitignore` files by
/// default too), [`GITIGNORE_NOTE`] unless its arguments turn `-gitignore`
/// off. An attribute setup reads that is not written out literally has no
/// equivalent (see [`unread_message`]), which leaves the languages unread
/// when it is the one they come from ([`Migration::incomplete`]); so has an
/// `env` entry other than `ENABLE_LANGUAGES` and `ORION_EXTENSIONS`. Fails
/// when the target's rule or its `gazelle_binary` cannot be read, an
/// extension is no label, or a BUILD file an extension label is looked up
/// in, or the `MODULE.bazel` its repository is, does not parse.
pub fn migrate(root: &Path, target: &str) -> Result<Migration> {
    let (pkg, name) = split_label(target)?;
    let rule = find_rule(root, &pkg, &name)?;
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
    }
    add_extension_files(root, &pkg, &rule, &mut m)?;
    for key in rule.dicts.get("env").into_iter().flat_map(BTreeMap::keys) {
        if !READ_ENV.contains(&key.as_str()) {
            m.unsupported
                .push(format!("env {key}: aspect generate reads no environment"));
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
    translate(root, rest, &mut m);
    if rule.kind != "aspect_gazelle" && !m.flags.iter().any(|f| f == "--gitignore=false") {
        m.notes.push(GITIGNORE_NOTE.to_owned());
    }
    Ok(m)
}

/// Adds what Gazelle flags `args` (after the command) become to `m`.
fn translate(root: &Path, args: &[String], m: &mut Migration) {
    let mut i = 0;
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
        let Some((arity, kind)) = flag(name) else {
            m.unsupported.push(format!(
                "-{name}: not a flag Gazelle or `aspect generate` defines"
            ));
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
        let on = || parse_bool(&value);
        match (name, kind) {
            (_, Flag::Foreign) => m
                .unsupported
                .push(format!("-{name}: no generate language reads it")),
            (_, Flag::Directive { directive, join }) => {
                if value.is_empty() {
                    continue;
                }
                match join.and_then(|sep| {
                    m.directives
                        .iter_mut()
                        .find(|(d, _)| d == directive)
                        .map(|e| (e, sep))
                }) {
                    Some((e, sep)) => {
                        e.1.push_str(sep);
                        e.1.push_str(&value);
                    }
                    None => m.directives.push((directive.to_owned(), value)),
                }
            }
            ("mode" | "cpuprofile" | "memprofile", _) => {}
            ("exclude" | "build_file_name" | "lang", _) => {
                m.directives.push((name.to_owned(), value));
            }
            ("index", _) => match value.as_str() {
                "lazy" => {}
                v => match parse_bool(v) {
                    Some(true) => m.flags.push("--index=all".into()),
                    Some(false) => m.flags.push("--index=none".into()),
                    None => m
                        .unsupported
                        .push(format!("-index={v}: not a value of -index")),
                },
            },
            ("r", _) if on() == Some(false) => m.flags.push("--recursive=false".into()),
            ("strict", _) if on() == Some(true) => m.flags.push("--strict".into()),
            ("fix", _) if on() == Some(true) => {
                if !m.flags.iter().any(|f| f == "--fix") {
                    m.flags.push("--fix".into());
                }
            }
            ("gitignore", _) if on() == Some(false) => m.flags.push("--gitignore=false".into()),
            ("r" | "strict" | "fix" | "gitignore", _) => {}
            ("bzlmod", _) => {
                if on() != Some(root.join("MODULE.bazel").is_file()) {
                    m.unsupported.push(format!(
                        "-bzlmod={value}: aspect generate takes Bzlmod from whether MODULE.bazel exists"
                    ));
                }
            }
            _ => m
                .unsupported
                .push(format!("-{name}: aspect generate has no equivalent")),
        }
    }
    m.flags.extend(args[i.min(args.len())..].iter().cloned());
}

/// The root BUILD file `text` with `# aspect:` lines for those of
/// `directives` it does not have yet under either prefix, after its last
/// top-level `load`, or first when it has none; None when it has them all.
/// When `text` is formatted under `profile`, so is the result. Fails when
/// `text` does not parse.
pub fn with_directives(
    path: &str,
    text: &str,
    directives: &[(String, String)],
    profile: &bazel_starlark::Profile,
) -> Result<Option<String>> {
    let parsed = starlark_cst::parse_with(path, text, profile.features)
        .map_err(|e| anyhow::anyhow!("{path}: {e}"))?;
    let existing = crate::directive::parse_stmts(&parsed.stmts);
    let missing: Vec<&(String, String)> = directives
        .iter()
        .filter(|(k, v)| !existing.iter().any(|d| d.key == *k && d.value == *v))
        .collect();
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
    let mut block = String::new();
    for (k, v) in missing {
        block.push_str(&format!("# aspect:{k} {v}\n"));
    }
    let mut out = String::new();
    let mut lines = text.split_inclusive('\n');
    for _ in 0..after_line {
        out.push_str(lines.next().unwrap_or(""));
    }
    if after_line > 0 {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str(&block);
    let rest: String = lines.collect();
    if !rest.is_empty() && !rest.starts_with('\n') {
        out.push('\n');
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
/// the end. None when the call lists `order` already. Fails when `text` does
/// not parse. The names are generate language names, which
/// `generate.language` holds to `[a-z][a-z0-9_]*`, so each is written between
/// plain double quotes.
pub fn with_language_order(text: &str, order: &[String]) -> Result<Option<String>> {
    let parsed = starlark_cst::parse("MODULE.aspect", text)
        .map_err(|e| anyhow::anyhow!("MODULE.aspect: {e}"))?;
    let mut call = format!("{LANGUAGE_ORDER_CALL}([\n");
    for name in order {
        call.push_str(&format!("    \"{name}\",\n"));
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
    let mut out = text.to_owned();
    if !out.is_empty() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str(&call);
    out.push('\n');
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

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
gazelle(name = "replaced", args = ["fix", "-index=false"])
alias(name = "g", actual = ":gazelle")
"#,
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
        let rule = find_rule(root, "", "replaced").unwrap();
        assert_eq!(runner_args(&rule, &[]), ["fix", "-index=false"]);
        assert!(find_rule(root, "", "nope").is_err());
    }

    #[test]
    fn reads_aspect_gazelle_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "tools/BUILD.bazel",
            "aspect_gazelle(languages = [\"starlark\", \"js\"], command = \"fix\")\n",
        );
        write(
            root,
            "BUILD",
            "gazelle(name = \"gazelle\", env = {\"ENABLE_LANGUAGES\": \",\".join([\"go\", \"python\"])})\n",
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
        write(root, "MODULE.bazel", "module(name = \"m\")\n");
        write(
            root,
            "tools/BUILD.bazel",
            "aspect_gazelle(name = \"gazelle\", languages = [\"js\"], extensions = [\"//ext:a.axl\", \":b.axl\", \"c.axl\", \"//:d.axl\", \"@//ext:e.axl\", \"@@//ext:f.axl\", \"@other//:g.axl\"])\n",
        );
        write(
            root,
            "BUILD.bazel",
            "gazelle(name = \"gazelle\", env = {\"ENABLE_LANGUAGES\": \"js\", \"ORION_EXTENSIONS\": \"ext/a.axl, ext/b.axl,\"})\n",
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
        write(root, "MODULE.bazel", "module(name = \"m\")\n");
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
    /// sources or a `glob`, another rule, a cycle) has no equivalent, and so
    /// has an alias into another repository, rather than naming the path of
    /// the label.
    #[test]
    fn extension_labels_name_rules_before_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "MODULE.bazel", "module(name = \"m\")\n");
        for f in ["ext/h.axl", "ext/shadowed.axl", "plain/p.axl"] {
            write(root, f, "");
        }
        write(
            root,
            "ext/BUILD",
            "filegroup(name = \"shadowed.axl\", srcs = [\":h.axl\"])\nfilegroup(name = \"many\", srcs = [\"h.axl\", \"i.axl\"])\nfilegroup(name = \"globbed\", srcs = glob([\"*.axl\"]))\nalias(name = \"picked\", actual = select({\"//conditions:default\": \":h.axl\"}))\ngenrule(name = \"gen\", outs = [\"gen.axl\"], cmd = \"touch $@\")\nalias(name = \"a\", actual = \":b\")\nalias(name = \"b\", actual = \"//ext:a\")\nalias(name = \"far\", actual = \"@other//:x.axl\")\n",
        );
        write(root, "plain/BUILD.bazel", "");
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
        write(root, "MODULE.bazel", "module(name = \"m\")\n");
        write(
            root,
            "ext/BUILD.bazel",
            "alias(name = \"al\", actual = \":h.axl\")\n",
        );
        write(
            root,
            "tools/BUILD.bazel",
            "aspect_gazelle_runner(name = \"gazelle\", env = {\"ENABLE_LANGUAGES\": \"js\", \"ORION_EXTENSIONS\": \"$(rootpath //ext:al),$(location :a.axl), $(execpath @m//:b.axl),c.axl,$(rootpath @x//:d.axl)\"})\ngazelle(name = \"opaque\", env = {\"ENABLE_LANGUAGES\": \"js\", \"ORION_EXTENSIONS\": EXTS, \"GOPROXY\": PROXY})\ngazelle(name = \"opaque_env\", env = ENV)\naspect_gazelle(name = \"opaque_extensions\", languages = [\"js\"], extensions = EXTS, env = {\"ORION_EXTENSIONS\": EXTS})\n",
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
    /// `gazelle_binary`'s `languages`, and only when the BUILD file loads it
    /// from bazel-gazelle's `def.bzl`, under any name.
    #[test]
    fn reads_default_languages_only_as_bazel_gazelle_defines_it() {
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
            err.starts_with(":bin: languages is not written out literally"),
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
        write(root, "MODULE.bazel", "module(name = \"m\")\n");
        write(
            root,
            "BUILD.bazel",
            r#"
load("@aspect_gazelle_runner//:def.bzl", "DEFAULT_LANGUAGES", "aspect_gazelle")
aspect_gazelle(name = "defaults", languages = DEFAULT_LANGUAGES, env = {"ENABLE_LANGUAGES": X}, data = DATA)
aspect_gazelle(name = "plus", languages = ["js"] + MORE)
gazelle(name = "runner", command = CMD, external = EXT, prefix = PREFIX, build_tags = TAGS, extra_args = ARGS, data = DATA)
gazelle(name = "args", args = ["-exclude", X])
gazelle(name = "binary", gazelle = BIN)
gazelle(name = "binary_enabled", gazelle = BIN, env = {"ENABLE_LANGUAGES": "go"})
gazelle(name = "kwargs", **COMMON)
"#,
        );
        let languages_message = "languages: not a literal list of language names, so setup cannot tell which languages the rule runs; write the names out (aspect-gazelle's DEFAULT_LANGUAGES is \"visibility_extension\", \"proto\", \"starlark\", \"python\", \"js\")";
        let m = migrate(root, "//:defaults").unwrap();
        assert_eq!(m.unsupported, [languages_message]);
        assert!(m.languages.is_empty() && m.incomplete, "{m:?}");
        let rule = find_rule(root, "", "defaults").unwrap();
        assert_eq!(
            languages(root, "", &rule).unwrap_err().to_string(),
            languages_message
        );
        let m = migrate(root, "//:plus").unwrap();
        assert_eq!(m.unsupported, [languages_message]);

        let m = migrate(root, "//:runner").unwrap();
        assert_eq!(
            m.unsupported,
            ["build_tags", "command", "external", "extra_args", "prefix"].map(|a| format!(
                "{a}: not written out literally, so setup cannot read it; write it out"
            ))
        );
        assert_eq!(m.languages, ["visibility", "proto", "go"]);
        assert!(!m.incomplete, "{m:?}");
        let m = migrate(root, "//:args").unwrap();
        assert_eq!(
            m.unsupported,
            ["args: not written out literally, so setup cannot read it; write it out"]
        );

        let m = migrate(root, "//:binary").unwrap();
        assert_eq!(
            m.unsupported,
            [
                "gazelle: not written out literally, so setup cannot tell which languages the rule runs; write the gazelle_binary's label out"
            ]
        );
        assert!(m.languages.is_empty() && m.incomplete, "{m:?}");
        let m = migrate(root, "//:binary_enabled").unwrap();
        assert!(m.unsupported.is_empty(), "{m:?}");
        assert_eq!(m.languages, ["go"]);

        let m = migrate(root, "//:kwargs").unwrap();
        assert_eq!(
            m.unsupported,
            [
                "arguments not passed by keyword (such as **kwargs): setup cannot tell which attributes they set; pass each attribute by keyword, written out"
            ]
        );
        assert!(m.languages.is_empty() && m.incomplete, "{m:?}");
    }

    /// An extension label setup cannot follow to a file of this repository,
    /// or an `ORION_EXTENSIONS` entry it cannot expand, leaves the migration
    /// incomplete; a BUILD file a label is looked up in that does not parse
    /// fails it, rather than reading the label as a file.
    #[test]
    fn extension_files_out_of_reach_leave_the_migration_incomplete() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "MODULE.bazel", "module(name = \"m\")\n");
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
gazelle(name = "runfiles", env = {"ENABLE_LANGUAGES": "js", "ORION_EXTENSIONS": "ext/a.axl,$(rlocationpath //ext:b.axl)"})
gazelle(name = "opaque_env", env = {"ENABLE_LANGUAGES": "js", "ORION_EXTENSIONS": EXTS})
"#,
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
        let err = migrate(root, "//:bad").unwrap_err().to_string();
        assert!(err.starts_with("bad/BUILD.bazel:"), "{err}");
    }

    #[test]
    fn migrates_arguments_to_directives_and_flags() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "MODULE.bazel", "module(name = \"m\")\n");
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
}
