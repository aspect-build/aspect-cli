//! How the pinned reference runs on a tier-2 repository: its own generator
//! arguments, translated.
//!
//! `orion/parity/tier2/invocations.json` records, per repository, the one thing
//! that is not structured data: which target its CI runs and the arguments after
//! `--`, transcribed from the CI command in `repos.json`, and, for `tier2
//! generate`, a stop `aspect setup generate` makes on that target by design
//! ([`super::stop`]). Everything else is derived from the repository at its
//! pinned commit:
//!
//! - The target's rule and its languages, read as `aspect setup generate`
//!   reads them ([`orion_core::gazelle`]). A repository whose rule is not in a
//!   BUILD file records the rule's attributes in `invocations.json` instead.
//! - The arguments, as bazel-gazelle's runner script builds them
//!   ([`orion_core::gazelle::runner_args`]), with the command-line arguments
//!   after the rule's. Under Bzlmod (a
//!   `MODULE.bazel` at the root), a `fix` or `update` run also gets `-bzlmod` and
//!   `-repo_config` with the Go repository configuration the `go_deps` extension
//!   generates ([`super::inputs`]).
//! - Translated to settle: every `-mode` flag is dropped, so the run fixes the
//!   tree in place, which is the default mode.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use orion_core::gazelle::{self, GazelleRule};
use serde::{Deserialize, Serialize};

use super::stop::SetupStop;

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
    /// The stop `aspect setup generate` makes on the target by design, which
    /// `tier2 generate` holds it to before following the stop's advice
    /// ([`super::stop`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup_stop: Option<SetupStop>,
    /// Why the target, rule or setup stop is recorded as it is, when the CI
    /// command does not name it directly.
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

/// Derives the invocation for the repository checked out at `root`.
pub fn derive(root: &Path, rec: &Recorded) -> Result<Invocation> {
    let (pkg, name) = gazelle::split_label(root, &rec.target)?;
    let rule = match &rec.rule {
        Some(r) => recorded_rule(r)?,
        None => gazelle::find_rule(root, &pkg, &name).map_err(|e| {
            e.context("record the rule in invocations.json when it is not in the package")
        })?,
    };
    let languages = match &rec.rule {
        Some(r) if !r.languages.is_empty() => r.languages.clone(),
        _ => gazelle::languages(root, &pkg, &rule)?,
    };
    let bzlmod = root.join("MODULE.bazel").is_file();
    let mut args = gazelle::runner_args(&rule, &rec.args);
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
            .map(|l| gazelle::aspect_name(l).to_string())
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

fn recorded_rule(r: &RecordedRule) -> Result<GazelleRule> {
    let mut rule = GazelleRule {
        kind: r.kind.clone(),
        ..GazelleRule::default()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(target: &str, args: &[&str]) -> Recorded {
        Recorded {
            target: target.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            rule: None,
            setup_stop: None,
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
load("@bazel_gazelle//:def.bzl", "DEFAULT_LANGUAGES")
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
            "gazelle(name = \"gazelle\", gazelle = \"@multitool//tools/gazelle\", env = {\"ENABLE_LANGUAGES\": \",\".join([\"go\", \"python\"])})\n",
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
