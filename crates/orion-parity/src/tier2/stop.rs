//! Stops of `aspect setup generate` that a tier-2 repository is recorded to
//! meet, and how [`super::generate`] gets past one as a user would.
//!
//! Setup stops, writing nothing, on what it can detect but not migrate
//! faithfully. A repository whose Gazelle target meets such a stop at its
//! pinned commit records it as `setup_stop` in `invocations.json`
//! ([`super::invocation::Recorded`]), by a [`SetupStop`] key. The check then
//! holds setup to the stop and follows the stop's advice in its copy
//! ([`SetupStop::follow_advice`]), so `aspect generate` is still checked on
//! the repository.
//!
//! The advice is followed by editing the copy's BUILD file and running setup
//! again, rather than by calling [`orion_core::gazelle::migrate`] with the
//! check skipped: `migrate` has no such seam (the stop is one entry of
//! [`orion_core::gazelle::Migration::unsupported`]), and what setup writes once
//! nothing stops it, the root directives and the language order in
//! `MODULE.aspect`, is worked out in the CLI from the declared languages.
//! Writing those in the harness would be a second implementation of setup that
//! the check then holds to itself; following the advice runs setup's own, and
//! checks that the advice gets past the stop.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use bazel_starlark::Profile;
use serde::{Deserialize, Serialize};
use starlark_cst::Expr;

/// What setup prints when it stops before writing anything.
const NOTHING_WRITTEN: &str = "Nothing was written";

/// Holds a run of `aspect setup generate`, which exited `code` and printed
/// `printed`, to the stop `recorded` for its repository: with none, it must
/// run through (exit 0), and the result is None; with one, it must stop,
/// printing the stop's reason and that nothing was written, and the result
/// is the stop. A run that fails without saying nothing was written is no
/// stop: it fails as setup failing, with what setup printed, whatever is
/// recorded. Otherwise fails, saying which and with what setup printed,
/// when setup stops without a recorded stop, runs through despite one, or
/// stops for another reason than recorded.
pub fn held_to(recorded: Option<SetupStop>, code: i32, printed: &str) -> Result<Option<SetupStop>> {
    if code != 0 && !printed.contains(NOTHING_WRITTEN) {
        bail!("aspect setup generate failed:\n{printed}");
    }
    let Some(stop) = recorded else {
        if code == 0 {
            return Ok(None);
        }
        bail!(
            "aspect setup generate stopped, and invocations.json records no setup_stop for the repository; record one if the stop is by design:\n{printed}"
        );
    };
    let reason = stop.reason();
    if code == 0 {
        bail!(
            "invocations.json records that aspect setup generate stops ({reason:?}), but it ran through; remove the setup_stop if the stop is gone on purpose:\n{printed}"
        );
    }
    if !printed.contains(reason) {
        bail!(
            "aspect setup generate stopped otherwise than invocations.json records ({reason:?}):\n{printed}"
        );
    }
    Ok(Some(stop))
}

/// A stop of `aspect setup generate` on a repository's Gazelle target.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SetupStop {
    /// The target's `gazelle` or `gazelle_test` rule names no `gazelle`, so
    /// it runs bazel-gazelle's own binary, built with the `DEFAULT_LANGUAGES`
    /// of the release the repository takes, and the root module does not
    /// take one whose defaults setup knows (bazel-gazelle 0.46.0 or later),
    /// or there is no `MODULE.bazel` to say which it takes.
    OwnBinaryDefaultLanguages,
}

impl SetupStop {
    /// The text setup's message for the stop holds.
    pub fn reason(self) -> &'static str {
        match self {
            SetupStop::OwnBinaryDefaultLanguages => {
                "runs bazel-gazelle's own binary, built with its DEFAULT_LANGUAGES"
            }
        }
    }

    /// Follows the stop's advice in the repository at `root`, for the
    /// Gazelle target `target`, with the Orion extensions `extensions` the
    /// corpus records for it: for [`SetupStop::OwnBinaryDefaultLanguages`],
    /// names in the rule's `gazelle` a new `gazelle_binary` that lists their
    /// language labels ([`with_listed_binary`]), formatted as the run
    /// formats BUILD files when the file is.
    pub fn follow_advice(self, root: &Path, target: &str, extensions: &[&str]) -> Result<()> {
        match self {
            SetupStop::OwnBinaryDefaultLanguages => {
                let profile = orion_core::config::pinned_profile(
                    root,
                    &["BUILD.bazel".to_owned(), "BUILD".to_owned()],
                    &bazel_starlark::profiles::default_profile(),
                )
                .map_err(anyhow::Error::msg)?;
                let (pkg, name) = orion_core::gazelle::split_label(root, target)?;
                let rel = ["BUILD.bazel", "BUILD"]
                    .iter()
                    .map(|f| {
                        if pkg.is_empty() {
                            (*f).to_owned()
                        } else {
                            format!("{pkg}/{f}")
                        }
                    })
                    .find(|rel| root.join(rel).is_file())
                    .with_context(|| format!("package //{pkg} has no BUILD file"))?;
                let path = root.join(&rel);
                let text = fs::read_to_string(&path)
                    .with_context(|| format!("reading {}", path.display()))?;
                let edited = with_listed_binary(&rel, &text, &name, extensions, &profile)?;
                fs::write(&path, edited).with_context(|| format!("writing {}", path.display()))
            }
        }
    }
}

/// The BUILD file `text` (at `rel`) with its bazel-gazelle `gazelle` or
/// `gazelle_test` rule `name`, which names no `gazelle`, running a new
/// `gazelle_binary` `<name>_binary` that lists the language labels of
/// `extensions`, by the repository name the rule's kind is loaded by.
/// Besides the lines it adds, at most the line of the rule's last argument
/// (of its parentheses, with none) changes: the `gazelle` argument follows
/// that argument and its comma, ahead of any comment, on a line of its own
/// when the rule closes on a later line. With a `*args` or `**kwargs`
/// argument, which no keyword argument may follow, it goes ahead of the
/// first of those instead, on a line of its own when that starts its line,
/// and that line changes. The `gazelle_binary` load goes on
/// a line of its own after the rule's load, and the `gazelle_binary` after
/// the rule. When `text` is formatted under `profile`, as setup's own edits
/// keep it, so is the result, which then loads both symbols in one `load`
/// and spreads the rule over lines. Fails
/// when the rule is not such a rule, when `<name>_binary` exists or
/// `gazelle_binary` is bound to another symbol, and for an extension that is
/// no language of bazel-gazelle's.
pub fn with_listed_binary(
    rel: &str,
    text: &str,
    name: &str,
    extensions: &[&str],
    profile: &Arc<Profile>,
) -> Result<String> {
    let parsed = bazel_starlark::parse_with(rel, text, profile.clone())
        .map_err(|e| anyhow::anyhow!("{rel}: {e}"))?;
    let file = &parsed.file;
    let named = |n: &str| {
        file.calls()
            .find(|c| c.kwarg("name").and_then(Expr::as_str) == Some(n))
    };
    let rule = named(name).with_context(|| format!("{rel}: no rule named {name:?}"))?;
    let kind = rule.function_name().unwrap_or_default();
    if !matches!(kind.as_str(), "gazelle" | "gazelle_test") {
        bail!("{rel}: {name} is a {kind}, not a gazelle or gazelle_test rule");
    }
    if rule.kwarg("gazelle").is_some() {
        bail!("{rel}: {name} names a gazelle already");
    }
    let binary = format!("{name}_binary");
    if named(&binary).is_some() {
        bail!("{rel}: a rule named {binary:?} exists already");
    }
    let loads = file.stmts.iter().filter_map(|s| match s {
        Expr::Load(l) => Some(l),
        _ => None,
    });
    let bound = |symbol: &str| {
        loads.clone().find_map(|l| {
            l.from
                .iter()
                .zip(&l.to)
                .find(|(_, to)| to.as_str() == Some(symbol))
                .map(|(from, _)| (l, from.as_str().unwrap_or_default().to_owned()))
        })
    };
    let (load, _) = bound(&kind)
        .filter(|(_, from)| *from == kind)
        .with_context(|| format!("{rel}: {kind} is not loaded under its own name"))?;
    let module = String::from_utf8_lossy(&load.module.value).into_owned();
    let repo = module
        .strip_prefix('@')
        .and_then(|m| m.split_once("//"))
        .map(|(r, _)| r)
        .filter(|r| ["gazelle", "bazel_gazelle"].contains(r))
        .with_context(|| format!("{rel}: {kind} is loaded from {module}, not bazel-gazelle's"))?;
    let new_load = match bound("gazelle_binary") {
        None => true,
        Some((l, from)) if from == "gazelle_binary" && l.module.value == load.module.value => false,
        Some(_) => bail!("{rel}: gazelle_binary is bound to another symbol"),
    };
    let mut labels = Vec::new();
    for ext in extensions {
        let pkg = match *ext {
            "visibility" => "language/bazel/visibility",
            "proto" => "language/proto",
            "go" => "language/go",
            other => bail!("{other} is no language of bazel-gazelle's, which its own binary runs"),
        };
        labels.push(format!("@{repo}//{pkg}"));
    }

    let line_end = |at: usize| text[at..].find('\n').map_or(text.len(), |i| at + i + 1);
    let mut edits: Vec<(usize, String)> = Vec::new();
    if new_load {
        let end = line_end(load.rparen.pos.byte as usize);
        let sep = if text[..end].ends_with('\n') {
            ""
        } else {
            "\n"
        };
        edits.push((
            end,
            format!("{sep}load(\"{module}\", \"gazelle_binary\")\n"),
        ));
    }
    let paren = rule.end.pos.byte as usize;
    let arg = format!("gazelle = \":{binary}\"");
    let star = rule
        .list
        .iter()
        .find(|a| matches!(a, Expr::Unary(u) if u.op == "*" || u.op == "**"));
    edits.push(match (star, rule.list.last()) {
        (Some(star), _) => {
            let at = star.span().0.byte as usize;
            let lead = &text[text[..at].rfind('\n').map_or(0, |i| i + 1)..at];
            if lead.trim().is_empty() {
                (at, format!("{arg},\n{lead}"))
            } else {
                (at, format!("{arg}, "))
            }
        }
        (None, None) => (paren, arg),
        (None, Some(last)) => {
            let after = last.span().1.byte as usize;
            let gap = &text[after..paren];
            let comma = after + gap.len() - gap.trim_start().len();
            if !gap.trim_start().starts_with(',') {
                (after, format!(", {arg}"))
            } else if !text[comma..paren].contains('\n') {
                (comma + 1, format!(" {arg},"))
            } else {
                (line_end(comma), format!("    {arg},\n"))
            }
        }
    });
    let end = line_end(paren);
    let sep = if text[..end].ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let mut call = format!("{sep}\ngazelle_binary(\n    name = \"{binary}\",\n    languages = [\n");
    for l in &labels {
        call.push_str(&format!("        \"{l}\",\n"));
    }
    call.push_str("    ],\n)\n");
    edits.push((end, call));

    edits.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    let mut out = text.to_owned();
    for (at, insert) in edits {
        out.insert_str(at, &insert);
    }
    let format = |t: &str| bazel_starlark::format_with(rel, t.as_bytes(), profile.as_ref());
    if format(text).ok().as_deref() == Some(text.as_bytes()) {
        let formatted = format(&out).map_err(|e| anyhow::anyhow!("{rel}: {e}"))?;
        out = String::from_utf8(formatted).expect("the formatter writes UTF-8");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edited(text: &str, extensions: &[&str]) -> Result<String> {
        let profile = bazel_starlark::profiles::default_profile();
        with_listed_binary("BUILD.bazel", text, "gazelle", extensions, &profile)
    }

    #[test]
    fn lists_the_languages_in_a_new_gazelle_binary_formatted() {
        let text = "load(\"@gazelle//:def.bzl\", \"gazelle\")\nload(\"@rules_go//go:def.bzl\", \"go_library\")\n\n# gazelle:prefix example.com/m\ngazelle(name = \"gazelle\")\n\ngo_library(name = \"m\")\n";
        assert_eq!(
            edited(text, &["visibility", "proto", "go"]).unwrap(),
            "load(\"@gazelle//:def.bzl\", \"gazelle\", \"gazelle_binary\")\nload(\"@rules_go//go:def.bzl\", \"go_library\")\n\n# gazelle:prefix example.com/m\ngazelle(\n    name = \"gazelle\",\n    gazelle = \":gazelle_binary\",\n)\n\ngazelle_binary(\n    name = \"gazelle_binary\",\n    languages = [\n        \"@gazelle//language/bazel/visibility\",\n        \"@gazelle//language/proto\",\n        \"@gazelle//language/go\",\n    ],\n)\n\ngo_library(name = \"m\")\n"
        );
    }

    #[test]
    fn edits_an_unformatted_file_only_where_it_must() {
        let one_line = "load(\"@gazelle//:def.bzl\",  \"gazelle\")\ngazelle(name = \"gazelle\", prefix = \"example.com/m\")";
        assert_eq!(
            edited(one_line, &["go"]).unwrap(),
            "load(\"@gazelle//:def.bzl\",  \"gazelle\")\nload(\"@gazelle//:def.bzl\", \"gazelle_binary\")\ngazelle(name = \"gazelle\", prefix = \"example.com/m\", gazelle = \":gazelle_binary\")\n\ngazelle_binary(\n    name = \"gazelle_binary\",\n    languages = [\n        \"@gazelle//language/go\",\n    ],\n)\n"
        );
        let multi_line = "load(\"@bazel_gazelle//:def.bzl\", \"gazelle\", \"gazelle_binary\")\ngazelle(\n    name = \"gazelle\",\n    prefix = \"example.com/m\",\n)";
        let got = edited(multi_line, &["go"]).unwrap();
        assert_eq!(
            got,
            "load(\"@bazel_gazelle//:def.bzl\", \"gazelle\", \"gazelle_binary\")\ngazelle(\n    name = \"gazelle\",\n    prefix = \"example.com/m\",\n    gazelle = \":gazelle_binary\",\n)\n\ngazelle_binary(\n    name = \"gazelle_binary\",\n    languages = [\n        \"@bazel_gazelle//language/go\",\n    ],\n)\n"
        );
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("BUILD.bazel"), &got).unwrap();
        let m = orion_core::gazelle::migrate(dir.path(), "//:gazelle").unwrap();
        assert_eq!(m.extensions, ["go"]);
        let reason = SetupStop::OwnBinaryDefaultLanguages.reason();
        assert!(
            !m.unsupported.iter().any(|u| u.contains(reason)),
            "{:?}",
            m.unsupported
        );
    }

    #[test]
    fn names_the_binary_past_comments_before_the_closing_parenthesis() {
        let load = "load(\"@gazelle//:def.bzl\", \"gazelle\")\n";
        for (rule, want) in [
            (
                "gazelle(\n    name = \"gazelle\",  # the CI target\n)\n",
                "gazelle(\n    name = \"gazelle\",  # the CI target\n    gazelle = \":gazelle_binary\",\n)\n",
            ),
            (
                "gazelle(\n    name = \"gazelle\"  # the CI target\n)\n",
                "gazelle(\n    name = \"gazelle\", gazelle = \":gazelle_binary\"  # the CI target\n)\n",
            ),
            (
                "gazelle(\n    name = \"gazelle\",\n    # prefix = \"example.com/m\",\n)\n",
                "gazelle(\n    name = \"gazelle\",\n    gazelle = \":gazelle_binary\",\n    # prefix = \"example.com/m\",\n)\n",
            ),
            (
                "gazelle(\n    name = \"gazelle\"  # the CI target, by name\n)\n",
                "gazelle(\n    name = \"gazelle\", gazelle = \":gazelle_binary\"  # the CI target, by name\n)\n",
            ),
            (
                "gazelle(name = \"gazelle\",)\n",
                "gazelle(name = \"gazelle\", gazelle = \":gazelle_binary\",)\n",
            ),
        ] {
            let got = edited(&format!("{load}{rule}"), &["go"]).unwrap();
            assert!(got.contains(want), "{rule}\n=>\n{got}");
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join("BUILD.bazel"), &got).unwrap();
            let m = orion_core::gazelle::migrate(dir.path(), "//:gazelle").unwrap();
            let reason = SetupStop::OwnBinaryDefaultLanguages.reason();
            assert!(
                !m.unsupported.iter().any(|u| u.contains(reason)),
                "{got}\n{:?}",
                m.unsupported
            );
        }
    }

    #[test]
    fn names_the_binary_ahead_of_star_arguments() {
        let load = "load(\"@gazelle//:def.bzl\", \"gazelle\")\n";
        for (rule, want) in [
            (
                "gazelle(name = \"gazelle\", **kwargs)\n",
                "gazelle(name = \"gazelle\", gazelle = \":gazelle_binary\", **kwargs)\n",
            ),
            (
                "gazelle(name = \"gazelle\", *args, **kwargs)\n",
                "gazelle(name = \"gazelle\", gazelle = \":gazelle_binary\", *args, **kwargs)\n",
            ),
            (
                "gazelle(\n    name = \"gazelle\",\n    **kwargs\n)\n",
                "gazelle(\n    name = \"gazelle\",\n    gazelle = \":gazelle_binary\",\n    **kwargs\n)\n",
            ),
            (
                "\ngazelle(\n    name = \"gazelle\",\n    **kwargs\n)\n",
                "load(\"@gazelle//:def.bzl\", \"gazelle\", \"gazelle_binary\")\n\ngazelle(\n    name = \"gazelle\",\n    gazelle = \":gazelle_binary\",\n    **kwargs\n)\n",
            ),
        ] {
            let got = edited(&format!("{load}{rule}"), &["go"]).unwrap();
            assert!(got.contains(want), "{rule}\n=>\n{got}");
            bazel_starlark::parse_with(
                "BUILD.bazel",
                &got,
                bazel_starlark::profiles::default_profile(),
            )
            .unwrap();
        }
    }

    #[test]
    fn refuses_what_the_advice_does_not_cover() {
        let load = "load(\"@gazelle//:def.bzl\", \"gazelle\")\n";
        let refused = |text: &str, exts: &[&str]| edited(text, exts).unwrap_err().to_string();
        let named = format!("{load}gazelle(name = \"gazelle\", gazelle = \":bin\")\n");
        assert!(refused(&named, &["go"]).contains("names a gazelle already"));
        let plain = format!("{load}gazelle(name = \"gazelle\")\n");
        assert!(refused(&plain, &["python"]).contains("no language of bazel-gazelle's"));
        let taken = format!("{plain}filegroup(name = \"gazelle_binary\")\n");
        assert!(refused(&taken, &["go"]).contains("exists already"));
        let unloaded = "gazelle(name = \"gazelle\")\n";
        assert!(refused(unloaded, &["go"]).contains("not loaded under its own name"));
        let other = "load(\"//:defs.bzl\", \"gazelle\")\ngazelle(name = \"gazelle\")\n";
        assert!(refused(other, &["go"]).contains("not bazel-gazelle's"));
    }

    #[test]
    fn holds_setup_to_the_recorded_stop() {
        let stop = SetupStop::OwnBinaryDefaultLanguages;
        let stopped = format!(
            "ERROR: //:gazelle {}, which change across bazel-gazelle's releases\nERROR: Nothing was written; fix the above and run it again.\n",
            stop.reason()
        );
        assert_eq!(held_to(None, 0, "").unwrap(), None);
        assert_eq!(held_to(Some(stop), 1, &stopped).unwrap(), Some(stop));
        let failed = |recorded, code, printed: &str| {
            held_to(recorded, code, printed).unwrap_err().to_string()
        };
        assert!(failed(None, 1, &stopped).contains("records no setup_stop"));
        let crashed = failed(None, 101, "thread 'main' panicked at src/main.rs:1:1\n");
        assert!(
            crashed.starts_with("aspect setup generate failed"),
            "{crashed}"
        );
        assert!(!crashed.contains("setup_stop"), "{crashed}");
        assert!(failed(Some(stop), 0, "").contains("but it ran through"));
        let other = "ERROR: //:gazelle is a filegroup\nERROR: Nothing was written; fix the above and run it again.\n";
        assert!(failed(Some(stop), 1, other).contains("stopped otherwise than"));
        for printed in [
            "thread 'main' panicked at src/main.rs:1:1\n".to_owned(),
            stopped.replace(NOTHING_WRITTEN, "Wrote to MODULE.aspect"),
        ] {
            let crashed = failed(Some(stop), 101, &printed);
            assert_eq!(crashed, format!("aspect setup generate failed:\n{printed}"));
        }
    }

    #[test]
    fn reads_the_recorded_key() {
        let stop: SetupStop = serde_json::from_str("\"own-binary-default-languages\"").unwrap();
        assert_eq!(stop, SetupStop::OwnBinaryDefaultLanguages);
    }
}
