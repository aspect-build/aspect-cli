//! The kind-change step: reconciling an existing rule with a generated rule
//! of the same name that a language emits with `change_kind` or `lacks`
//! (`ctx.targets.add`), or an empty rule it marks with `change_kind`
//! (`ctx.targets.empty`), before the merge.
//!
//! Gazelle's merge refuses a generated rule whose name an existing rule of
//! another kind has. A language that turns one kind into another, as JS turns
//! a `ts_project` with no transpiled sources into a `js_library`, asks the
//! core to change the existing rule's kind first. Values of attributes the
//! new kind does not have would then stay on the rule, where Bazel rejects
//! them, so the step removes them first, as the merge removes a value the
//! generator owns, and fails when the user owns one:
//!
//! 1. The attributes the new kind lacks are the ones the language names in
//!    `lacks`, and on a kind change also those the old kind's merge info
//!    merges (before or after resolution) and the new kind's does not.
//! 2. Each such attribute fares as the ownership query's kind-change answer
//!    says ([`crate::merge::ownership`], [`Phase::KindChange`]): as the merge
//!    before resolution fares with an attribute it merges and the generated
//!    rule lacks. An owned value goes: a list none of whose entries is marked
//!    `# keep`, a value itself marked `# keep` (a `# keep` line between `=`
//!    and the value, which the merge drops with its entries), a scalar, a
//!    name, a tuple or a dict, and a value holding a `glob()` the generator
//!    owns (`glob_ownership generator`). Any other value survives: one under
//!    an attribute `# keep`, a list with a kept entry, or a value the merge
//!    can't merge, such as a `glob()` the user owns, a `select()` not keyed
//!    by platform, a list plus either, or two lists. A migration run's step
//!    reads globs as the user's, as its ownership query does.
//! 3. A surviving value fails the step, naming the rule and the attribute,
//!    and leaves the rule as it was: the step works on a copy and keeps it
//!    only when every value could go, so a failed generation leaves nothing
//!    half-changed (and a failed run writes nothing).
//! 4. Otherwise the rule takes the new kind.
//!
//! A rule marked `# keep` is left as it is, as the merge leaves it: it keeps
//! its kind and every attribute, and the generated rule then meets a rule of
//! its name and another kind, which the merge leaves alone.
//!
//! The comparison of the two kinds and the old kind's merge info come from the
//! caller, which looks them up as the ownership query does.

use orion_axl::ownership::{KeptBy, Phase, State};

use crate::merge::GlobMode;
use crate::rule::{KindInfo, Rule};

/// Why a value of an attribute the new kind lacks survives the step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Survives {
    /// The attribute is marked `# keep`.
    KeptAttr,
    /// An entry of the list is marked `# keep`.
    KeptEntry,
    /// The merge can't merge the value.
    Unmergeable,
}

impl Survives {
    /// The reason and the way out, as the error states them.
    fn reason(self) -> (&'static str, &'static str) {
        match self {
            Survives::KeptAttr => (
                "the attribute is marked # keep",
                "remove its # keep, or the attribute",
            ),
            Survives::KeptEntry => (
                "an entry of it is marked # keep",
                "remove the entry's # keep, or the attribute",
            ),
            Survives::Unmergeable => (
                "its value is not a plain list",
                "make it a plain list, or remove the attribute",
            ),
        }
    }
}

/// A value the step could not remove.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub attr: String,
    pub why: Survives,
}

/// What the step does to one existing rule.
#[derive(Debug, Clone, Copy)]
pub struct Change<'a> {
    /// The generated rule's kind, as declared (before `map_kind`).
    pub kind: &'a str,
    /// Whether the existing rule merges as another kind, so its kind
    /// changes to `kind`.
    pub changes_kind: bool,
    /// The merge info of the existing rule's kind, `None` for a kind no
    /// language declares.
    pub old: Option<&'a KindInfo>,
    /// The merge info of `kind`.
    pub new: &'a KindInfo,
    /// The attributes the language says `kind` lacks.
    pub lacks: &'a [String],
    /// Whom the run's merge gives a value holding a glob.
    pub globs: GlobMode,
}

/// Applies `change` to `existing`: the rule with every value of an attribute
/// the new kind lacks removed and its kind changed, `Ok(None)` when nothing
/// changes (as for a rule marked `# keep`), or every value that survives, in
/// attribute name order, when the rule cannot be reconciled. See the module
/// docs.
pub fn reconcile(existing: &Rule, change: Change<'_>) -> Result<Option<Rule>, Vec<Refusal>> {
    if existing.should_keep() {
        return Ok(None);
    }
    let lacked = lacked_attrs(existing, &change);
    let refusals: Vec<Refusal> = lacked
        .iter()
        .filter_map(|a| {
            survives(existing, a, change.globs).map(|why| Refusal {
                attr: a.clone(),
                why,
            })
        })
        .collect();
    if !refusals.is_empty() {
        return Err(refusals);
    }
    if lacked.is_empty() && !change.changes_kind {
        return Ok(None);
    }
    let mut r = existing.clone();
    for a in &lacked {
        r.del_attr(a);
    }
    if change.changes_kind {
        r.set_kind(change.kind);
    }
    Ok(Some(r))
}

/// The attributes of `existing` the new kind lacks, in name order.
fn lacked_attrs(existing: &Rule, change: &Change<'_>) -> Vec<String> {
    existing
        .attr_names()
        .into_iter()
        .filter(|a| {
            change.lacks.iter().any(|l| l == a)
                || (change.changes_kind
                    && change.old.is_some_and(|old| old.merges(a))
                    && !change.new.merges(a))
        })
        .collect()
}

/// Why the value of attribute `key` of `r`, a rule not marked `# keep`,
/// survives the step, or `None` when the generator owns it and it goes: the
/// ownership query's kind-change answer, whatever the kind merges.
fn survives(r: &Rule, key: &str, globs: GlobMode) -> Option<Survives> {
    match r
        .ownership(key, &KindInfo::default(), globs)?
        .state(Phase::KindChange)
    {
        State::Kept(KeptBy::Attr) => Some(Survives::KeptAttr),
        State::Kept(KeptBy::Value) => Some(Survives::Unmergeable),
        State::Partial => Some(Survives::KeptEntry),
        State::Kept(KeptBy::Rule) | State::Owned | State::Unmanaged => None,
    }
}

/// The error for the values that `refusals` say survive, one line per
/// attribute: `label` is the rule's label, `kind` the generated rule's kind
/// as `map_kind` names it, and `changes_kind` whether the rule takes it.
pub fn refusal_message(
    label: &str,
    kind: &str,
    changes_kind: bool,
    refusals: &[Refusal],
) -> String {
    let verb = if changes_kind { "becomes" } else { "is" };
    refusals
        .iter()
        .map(|r| {
            let (why, fix) = r.why.reason();
            format!(
                "rule {label} {verb} a {kind}, which has no attribute {:?}, and its {:?} can't be removed because {why}; {fix}",
                r.attr, r.attr
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::rule::File;

    fn info(mergeable: &[&str], resolve: &[&str]) -> KindInfo {
        KindInfo {
            mergeable: mergeable.iter().map(|s| s.to_string()).collect(),
            resolve: resolve.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn rule(src: &str) -> Rule {
        let f = File::from_data(Path::new("BUILD.bazel"), "", src.as_bytes().to_vec()).unwrap();
        f.rules[0].clone()
    }

    fn ts() -> KindInfo {
        info(&["srcs", "assets", "tsconfig", "declaration"], &["deps"])
    }

    fn js() -> KindInfo {
        info(&["srcs"], &["deps"])
    }

    fn change<'a>(old: &'a KindInfo, new: &'a KindInfo, lacks: &'a [String]) -> Change<'a> {
        Change {
            kind: "js_library",
            changes_kind: true,
            old: Some(old),
            new,
            lacks,
            globs: GlobMode::User,
        }
    }

    #[test]
    fn a_kind_change_drops_what_the_generator_owns() {
        let (old, new) = (ts(), js());
        let r = rule(
            r#"ts_project(
    name = "lib",
    srcs = ["a.ts"],
    assets = ["logo.svg"],
    tsconfig = "//:tsconfig",
    declaration = True,
    data = ["d.txt"],
    deps = [":x"],
)
"#,
        );
        let got = reconcile(&r, change(&old, &new, &[])).unwrap().unwrap();
        assert_eq!(got.kind(), "js_library");
        assert_eq!(got.attr_names(), ["data", "deps", "name", "srcs"]);
    }

    #[test]
    fn nothing_changes_without_a_lacked_attribute_or_kind_change() {
        let (old, new) = (js(), js());
        let r = rule("js_library(name = \"lib\", srcs = [\"a.js\"])\n");
        let c = Change {
            changes_kind: false,
            ..change(&old, &new, &[])
        };
        assert!(reconcile(&r, c).unwrap().is_none());
    }

    #[test]
    fn lacks_applies_without_a_kind_change() {
        let (old, new) = (js(), js());
        let lacks = ["assets".to_string()];
        let r = rule("js_library(name = \"lib\", srcs = [\"a.js\"], assets = [\"a.svg\"])\n");
        let c = Change {
            changes_kind: false,
            ..change(&old, &new, &lacks)
        };
        let got = reconcile(&r, c).unwrap().unwrap();
        assert_eq!(got.kind(), "js_library");
        assert!(!got.has_attr("assets"));
    }

    #[test]
    fn an_undeclared_old_kind_only_drops_what_lacks_names() {
        let new = js();
        let lacks = ["assets".to_string()];
        let r = rule(
            "my_rule(name = \"lib\", srcs = [\"a.js\"], assets = [\"a.svg\"], tsconfig = \"t\")\n",
        );
        let c = Change {
            old: None,
            ..change(&new, &new, &lacks)
        };
        let got = reconcile(&r, c).unwrap().unwrap();
        assert_eq!(got.kind(), "js_library");
        assert_eq!(got.attr_names(), ["name", "srcs", "tsconfig"]);
    }

    #[test]
    fn user_owned_values_survive_and_leave_the_rule_as_it_was() {
        let (old, new) = (ts(), js());
        let cases = [
            ("assets = [\"a.svg\"],  # keep", Survives::KeptAttr),
            ("# keep\n    assets = [\"a.svg\"],", Survives::KeptAttr),
            (
                "assets = [\n        \"a.svg\",  # keep\n        \"b.svg\",\n    ],",
                Survives::KeptEntry,
            ),
            ("assets = glob([\"*.svg\"]),", Survives::Unmergeable),
            (
                "assets = [\"a.svg\"] + select({\":cfg\": []}),",
                Survives::Unmergeable,
            ),
            ("assets = [\"a.svg\"] + [\"b.svg\"],", Survives::Unmergeable),
            (
                "tsconfig = select({\":cfg\": \":a\"}),",
                Survives::Unmergeable,
            ),
        ];
        for (attr, why) in cases {
            let r = rule(&format!(
                "ts_project(\n    name = \"lib\",\n    srcs = [\"a.ts\"],\n    {attr}\n)\n"
            ));
            let key = if attr.contains("tsconfig") {
                "tsconfig"
            } else {
                "assets"
            };
            assert_eq!(
                reconcile(&r, change(&old, &new, &[])).unwrap_err(),
                vec![Refusal {
                    attr: key.into(),
                    why
                }],
                "{attr}"
            );
        }
    }

    /// What the merge owns goes, as the merge removes it: a list with no
    /// kept entry, a value marked `# keep` itself with its kept entries, and
    /// any value the merge reads as platform strings, such as a scalar, a
    /// name, a tuple or a dict.
    #[test]
    fn owned_values_go() {
        let (old, new) = (ts(), js());
        for attr in [
            "assets = [],",
            "assets =\n        # keep\n        [\n            \"a.svg\",\n            \"b.svg\",  # keep\n        ],",
            "assets = ASSETS,",
            "assets = (\"a.svg\",),",
            "tsconfig = \":tsconfig\",",
            "tsconfig = TS,",
            "tsconfig = {\"compilerOptions\": {}},",
            "declaration = False,",
            "declaration = None,",
            "declaration = 1,",
        ] {
            let r = rule(&format!(
                "ts_project(\n    name = \"lib\",\n    srcs = [\"a.ts\"],\n    {attr}\n)\n"
            ));
            let got = reconcile(&r, change(&old, &new, &[])).unwrap().unwrap();
            assert_eq!(got.attr_names(), ["name", "srcs"], "{attr}");
        }
    }

    /// A kept rule keeps its kind and every attribute, even one `lacks`
    /// names, so nothing is refused.
    #[test]
    fn a_kept_rule_is_left_as_it_is() {
        let (old, new) = (ts(), js());
        let lacks = ["assets".to_string()];
        let r = rule(
            "# keep\nts_project(name = \"lib\", srcs = [\"a.ts\"], assets = [\"a.svg\"], declaration = True)\n",
        );
        assert!(reconcile(&r, change(&old, &new, &lacks)).unwrap().is_none());
        let c = Change {
            changes_kind: false,
            ..change(&old, &new, &lacks)
        };
        assert!(reconcile(&r, c).unwrap().is_none());
    }

    #[test]
    fn every_surviving_attribute_is_reported() {
        let (old, new) = (ts(), js());
        let r = rule(
            "ts_project(\n    name = \"lib\",\n    assets = glob([\"*\"]),\n    tsconfig = \":t\",  # keep\n)\n",
        );
        let refusals = reconcile(&r, change(&old, &new, &[])).unwrap_err();
        assert_eq!(
            refusal_message("//pkg:lib", "js_library", true, &refusals),
            "rule //pkg:lib becomes a js_library, which has no attribute \"assets\", and its \"assets\" can't be removed because its value is not a plain list; make it a plain list, or remove the attribute\n\
             rule //pkg:lib becomes a js_library, which has no attribute \"tsconfig\", and its \"tsconfig\" can't be removed because the attribute is marked # keep; remove its # keep, or the attribute"
        );
    }
}
