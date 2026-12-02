//! How the pinned reference runs on a tier-2 repository: its own generator
//! arguments, translated.
//!
//! `orion/parity/tier2/invocations.json` records, per repository, the one thing
//! that is not structured data: which target its CI runs and the arguments after
//! `--`, transcribed from the CI command in `repos.json`. Everything else is
//! derived from the repository at its pinned commit:
//!
//! - The target's rule, read from its package's BUILD file with
//!   `bazel-starlark`: a `gazelle` or `gazelle_test` rule of bazel-gazelle, or an
//!   `aspect_gazelle` macro (whose `<name>.check` sibling is the same rule in diff
//!   mode). A local `alias` is followed. A repository whose rule is not in a BUILD
//!   file records the rule's attributes in `invocations.json` instead.
//! - The languages: an `aspect_gazelle` rule's `languages`, an `ENABLE_LANGUAGES`
//!   entry in the rule's `env`, or the `languages` of the local `gazelle_binary`
//!   its `gazelle` attribute names (bazel-gazelle's `DEFAULT_LANGUAGES` when it
//!   names none).
//! - The arguments, as bazel-gazelle's runner script builds them: the rule's
//!   `command`, `-external`, `-go_prefix` (from `prefix`), `-build_tags` and
//!   `extra_args`, then its `args` and the command-line arguments, which replace
//!   all of the former when they start with a command. Under Bzlmod (a
//!   `MODULE.bazel` at the root), a `fix` or `update` run also gets `-bzlmod` and
//!   `-repo_config` with the Go repository configuration the `go_deps` extension
//!   generates ([`super::inputs`]).
//! - Translated to settle: every `-mode` flag is dropped, so the run fixes the
//!   tree in place, which is the default mode.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use bazel_starlark::starlark_cst::{CallExpr, Expr};
use serde::{Deserialize, Serialize};

/// `invocations.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Invocations {
    pub version: u32,
    pub repos: BTreeMap<String, Recorded>,
}

/// What a repository's CI command runs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Recorded {
    /// The generator target, as an absolute label.
    pub target: String,
    /// Arguments after `--` on the command line.
    #[serde(default)]
    pub args: Vec<String>,
    /// The rule, when it is not in a BUILD file: its kind and attributes, as
    /// the BUILD file would give them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<RecordedRule>,
    /// Why the target or rule is recorded as it is, when the CI command does
    /// not name it directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RecordedRule {
    pub kind: String,
    #[serde(default)]
    pub languages: Vec<String>,
    #[serde(default)]
    pub attrs: BTreeMap<String, serde_json::Value>,
}

impl Invocations {
    pub fn load(path: &Path) -> Result<Invocations> {
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }
}

/// The derived invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    /// Orion languages, in the generator's order.
    pub languages: Vec<String>,
    /// Gazelle arguments, starting with the command.
    pub arguments: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// Whether the run gets the `go_deps` repository configuration.
    pub repo_config: bool,
}

/// The path, relative to the case root, that `-repo_config` names.
pub const REPO_CONFIG_ARG: &str = "../inputs/go_repository_config";

const COMMANDS: &[&str] = &["fix", "update", "help", "update-repos"];

/// A rule's attribute values, as far as they are literal.
#[derive(Debug, Default)]
struct Rule {
    kind: String,
    strings: BTreeMap<String, String>,
    lists: BTreeMap<String, Vec<String>>,
    dicts: BTreeMap<String, BTreeMap<String, String>>,
}

/// Derives the invocation for the repository checked out at `root`.
pub fn derive(root: &Path, rec: &Recorded) -> Result<Invocation> {
    let (pkg, name) = split_label(&rec.target)?;
    let rule = match &rec.rule {
        Some(r) => recorded_rule(r)?,
        None => find_rule(root, &pkg, &name)?,
    };
    let languages = match &rec.rule {
        Some(r) if !r.languages.is_empty() => r.languages.clone(),
        _ => languages(root, &pkg, &rule)?,
    };
    let bzlmod = root.join("MODULE.bazel").is_file();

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
    dollar_at.extend(rec.args.iter().cloned());
    let mut args = if dollar_at
        .first()
        .is_some_and(|a| COMMANDS.contains(&a.as_str()))
    {
        dollar_at
    } else {
        generated.extend(dollar_at);
        generated
    };
    let repo_config = bzlmod && matches!(args[0].as_str(), "fix" | "update");
    if repo_config {
        args.splice(
            1..1,
            [
                "-bzlmod".to_string(),
                "-repo_config".into(),
                REPO_CONFIG_ARG.into(),
            ],
        );
    }
    let mut env = rule.dicts.get("env").cloned().unwrap_or_default();
    if rule.kind == "aspect_gazelle" {
        let names: Vec<String> = languages
            .iter()
            .map(|l| aspect_name(l).to_string())
            .collect();
        env.insert("ENABLE_LANGUAGES".into(), names.join(","));
    }
    Ok(Invocation {
        languages,
        arguments: drop_mode(&args),
        env,
        repo_config,
    })
}

/// `args` without `-mode`/`--mode` flags and their values.
fn drop_mode(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut skip = false;
    for a in args {
        if skip {
            skip = false;
            continue;
        }
        let bare = a.trim_start_matches('-');
        if a.starts_with('-') && bare == "mode" {
            skip = true;
            continue;
        }
        if a.starts_with('-') && bare.starts_with("mode=") {
            continue;
        }
        out.push(a.clone());
    }
    out
}

fn split_label(label: &str) -> Result<(String, String)> {
    let Some(rest) = label.strip_prefix("//") else {
        bail!("target {label:?} is not an absolute label");
    };
    Ok(match rest.split_once(':') {
        Some((p, n)) => (p.to_string(), n.to_string()),
        None => (
            rest.to_string(),
            rest.rsplit('/').next().unwrap_or(rest).to_string(),
        ),
    })
}

fn read_package(root: &Path, pkg: &str) -> Result<(String, bazel_starlark::BazelFile)> {
    for name in ["BUILD.bazel", "BUILD"] {
        let rel = if pkg.is_empty() {
            name.to_string()
        } else {
            format!("{pkg}/{name}")
        };
        let path = root.join(&rel);
        if path.is_file() {
            let text = fs::read_to_string(&path)?;
            let f =
                bazel_starlark::parse(&rel, &text).map_err(|e| anyhow::anyhow!("{rel}: {e}"))?;
            return Ok((rel, f));
        }
    }
    bail!("package //{pkg} has no BUILD file")
}

/// The rule named `name` in package `pkg`, following a local alias, or the
/// `aspect_gazelle` macro whose `.check` sibling `name` is.
fn find_rule(root: &Path, pkg: &str, name: &str) -> Result<Rule> {
    let (rel, f) = read_package(root, pkg)?;
    let calls: Vec<&CallExpr> = f.file.calls().collect();
    let named = |n: &str| {
        calls.iter().copied().find(|c| {
            let fname = c.function_name().unwrap_or_default();
            let default = (fname == "aspect_gazelle").then_some("gazelle");
            c.kwarg("name").and_then(Expr::as_str).or(default) == Some(n)
        })
    };
    if let Some(call) = named(name) {
        let rule = literal_rule(call)?;
        if rule.kind == "alias" {
            let actual = rule.strings.get("actual").context("alias without actual")?;
            let local = actual.strip_prefix(':').map(str::to_string).or_else(|| {
                actual
                    .strip_prefix("//")
                    .and_then(|r| r.split_once(':'))
                    .filter(|(p, _)| *p == pkg)
                    .map(|(_, n)| n.to_string())
            });
            let Some(target) = local else {
                bail!(
                    "{rel}: {name} is an alias of {actual}, outside the package; record the rule in invocations.json"
                );
            };
            return find_rule(root, pkg, &target);
        }
        return Ok(rule);
    }
    if let Some(base) = name.strip_suffix(".check")
        && let Some(call) = named(base)
        && call.function_name().as_deref() == Some("aspect_gazelle")
    {
        return literal_rule(call);
    }
    bail!("{rel}: no rule named {name:?}")
}

fn literal_rule(call: &CallExpr) -> Result<Rule> {
    let mut rule = Rule {
        kind: call.function_name().unwrap_or_default(),
        ..Rule::default()
    };
    for arg in &call.list {
        let Some(key) = arg.kwarg_name() else {
            continue;
        };
        let Expr::Assign(a) = arg else { continue };
        if let Some(s) = eval_string(&a.rhs) {
            rule.strings.insert(key.to_string(), s);
        } else if let Some(l) = eval_list(&a.rhs) {
            rule.lists.insert(key.to_string(), l);
        } else if let Expr::Dict(d) = &a.rhs {
            let mut map = BTreeMap::new();
            for kv in &d.list {
                if let Expr::KeyValue(kv) = kv
                    && let (Some(k), Some(v)) = (kv.key.as_str(), eval_string(&kv.value))
                {
                    map.insert(k.to_string(), v);
                }
            }
            rule.dicts.insert(key.to_string(), map);
        }
    }
    Ok(rule)
}

fn recorded_rule(r: &RecordedRule) -> Result<Rule> {
    let mut rule = Rule {
        kind: r.kind.clone(),
        ..Rule::default()
    };
    for (k, v) in &r.attrs {
        match v {
            serde_json::Value::String(s) => {
                rule.strings.insert(k.clone(), s.clone());
            }
            serde_json::Value::Array(items) => {
                let l = items
                    .iter()
                    .map(|i| i.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
                    .with_context(|| format!("attribute {k} is not a string list"))?;
                rule.lists.insert(k.clone(), l);
            }
            _ => bail!("attribute {k} must be a string or a string list"),
        }
    }
    Ok(rule)
}

/// A string literal, or `"sep".join(<list>)`.
fn eval_string(x: &Expr) -> Option<String> {
    if let Some(s) = x.as_str() {
        return Some(s.to_string());
    }
    let call = x.as_call()?;
    let Expr::Dot(d) = &call.x else { return None };
    if d.name != "join" || call.list.len() != 1 {
        return None;
    }
    let sep = d.x.as_str()?;
    Some(eval_list(&call.list[0])?.join(sep))
}

/// A list of string literals, `DEFAULT_LANGUAGES`, or a `+` of those.
fn eval_list(x: &Expr) -> Option<Vec<String>> {
    match x {
        Expr::List(l) => l
            .list
            .iter()
            .map(|e| e.as_str().map(str::to_string))
            .collect(),
        Expr::Ident(i) if i.name == "DEFAULT_LANGUAGES" => Some(
            [
                "@bazel_gazelle//language/bazel/visibility",
                "@bazel_gazelle//language/proto",
                "@bazel_gazelle//language/go",
            ]
            .map(String::from)
            .to_vec(),
        ),
        Expr::Binary(b) if b.op == "+" => {
            let mut l = eval_list(&b.x)?;
            l.extend(eval_list(&b.y)?);
            Some(l)
        }
        _ => None,
    }
}

/// The Orion languages of a rule.
fn languages(root: &Path, pkg: &str, rule: &Rule) -> Result<Vec<String>> {
    if rule.kind == "aspect_gazelle" {
        let names = rule.lists.get("languages").cloned().unwrap_or_else(|| {
            ["visibility_extension", "proto", "starlark", "python", "js"]
                .map(String::from)
                .to_vec()
        });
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
        None => eval_list(&Expr::ident("DEFAULT_LANGUAGES")).expect("constant"),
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
            bin_rule
                .lists
                .get("languages")
                .cloned()
                .context("gazelle_binary languages are not a literal list")?
        }
    };
    labels.iter().map(|l| from_language_label(l)).collect()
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
    .to_string())
}

fn from_aspect_name(name: &str) -> Result<String> {
    Ok(match name {
        "starlark" => "bzl",
        "visibility_extension" => "visibility",
        "js" | "kotlin" | "orion" | "proto" | "go" | "python" | "cc" | "buf" => name,
        _ => bail!("unknown aspect-gazelle language {name:?}"),
    }
    .to_string())
}

fn aspect_name(lang: &str) -> &str {
    match lang {
        "bzl" => "starlark",
        "visibility" => "visibility_extension",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(target: &str, args: &[&str]) -> Recorded {
        Recorded {
            target: target.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            rule: None,
            note: None,
        }
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    #[test]
    fn derives_gazelle_rules_like_the_runner_script() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "MODULE.bazel", "module(name = \"m\")\n");
        write(
            root,
            "BUILD.bazel",
            r#"
gazelle_binary(name = "bin", languages = DEFAULT_LANGUAGES + ["@rules_python_gazelle_plugin//python"])
gazelle(name = "gazelle", gazelle = ":bin", prefix = "example.com/m", extra_args = ["-exclude", "x"])
gazelle(name = "gazelle.check", gazelle = ":bin", mode = "diff", args = ["-index=false"])
alias(name = "g", actual = ":gazelle")
"#,
        );
        let inv = derive(root, &rec("//:gazelle", &["-mode=diff"])).unwrap();
        assert_eq!(inv.languages, ["visibility", "proto", "go", "python"]);
        assert_eq!(
            inv.arguments,
            [
                "update",
                "-bzlmod",
                "-repo_config",
                REPO_CONFIG_ARG,
                "-go_prefix",
                "example.com/m",
                "-exclude",
                "x"
            ]
        );
        assert!(inv.repo_config);
        let inv = derive(root, &rec("//:gazelle.check", &[])).unwrap();
        assert_eq!(
            inv.arguments,
            [
                "update",
                "-bzlmod",
                "-repo_config",
                REPO_CONFIG_ARG,
                "-index=false"
            ]
        );
        let inv = derive(root, &rec("//:g", &["update", "-mode", "diff", "pkg"])).unwrap();
        assert_eq!(
            inv.arguments,
            ["update", "-bzlmod", "-repo_config", REPO_CONFIG_ARG, "pkg"]
        );
    }

    #[test]
    fn derives_aspect_gazelle_and_workspace_repos() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            root,
            "tools/gazelle/BUILD.bazel",
            "aspect_gazelle(languages = [\"starlark\", \"js\"], command = \"fix\", with_check = True)\n",
        );
        write(
            root,
            "BUILD",
            "gazelle(name = \"gazelle\", env = {\"ENABLE_LANGUAGES\": \",\".join([\"go\", \"python\"])})\n",
        );
        let inv = derive(root, &rec("//tools/gazelle:gazelle.check", &[])).unwrap();
        assert_eq!(inv.languages, ["bzl", "js"]);
        assert_eq!(inv.arguments, ["fix"]);
        assert!(!inv.repo_config);
        assert_eq!(
            inv.env.get("ENABLE_LANGUAGES").map(String::as_str),
            Some("starlark,js")
        );
        let inv = derive(root, &rec("//:gazelle", &[])).unwrap();
        assert_eq!(inv.languages, ["go", "python"]);
        assert!(derive(root, &rec("//:nope", &[])).is_err());
    }
}
