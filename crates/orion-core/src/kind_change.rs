//! The kind-change step: reconciling an existing rule with a generated rule
//! of the same name that a language emits with `change_kind` or `lacks`
//! (`ctx.targets.add`), before the merge.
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
//! 2. Each such attribute of the existing rule goes when the generator owns
//!    its value: a plain list none of whose entries is marked `# keep`, or a
//!    string, a number, `True`, `False` or `None`. A value marked `# keep`
//!    itself, on a line of its own between `=` and the value, goes as the
//!    merge drops it. Everything else is the user's and survives: a value
//!    under a rule or attribute `# keep`, a list with a kept entry, and any
//!    other value (a name, a `glob()`, a `select()`, a concatenation, a
//!    dict), which the generator cannot have written.
//! 3. A surviving value fails the step, naming the rule and the attribute,
//!    and leaves the rule as it was: the step works on a copy and keeps it
//!    only when every value could go, so a failed generation leaves nothing
//!    half-changed (and a failed run writes nothing).
//! 4. Otherwise the rule takes the new kind, unless it is marked `# keep`:
//!    a kept rule keeps its kind, and the generated rule then meets a rule of
//!    its name and another kind, which the merge leaves alone.
//!
//! The comparison of the two kinds and the old kind's merge info come from the
//! caller, which looks them up as the ownership query does.

use orion_axl::ownership::is_kept;
use starlark_cst::Expr;

use crate::rule::{KindInfo, Rule};

/// Why a value of an attribute the new kind lacks survives the step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Survives {
    /// The rule is marked `# keep`.
    KeptRule,
    /// The attribute is marked `# keep`.
    KeptAttr,
    /// An entry of the list is marked `# keep`.
    KeptEntry,
    /// The value is neither a plain list nor a literal scalar.
    NotAList,
}

impl Survives {
    /// The reason and the way out, as the error states them.
    fn reason(self) -> (&'static str, &'static str) {
        match self {
            Survives::KeptRule => (
                "the rule is marked # keep",
                "remove the rule's # keep, or the attribute",
            ),
            Survives::KeptAttr => (
                "the attribute is marked # keep",
                "remove its # keep, or the attribute",
            ),
            Survives::KeptEntry => (
                "an entry of it is marked # keep",
                "remove the entry's # keep, or the attribute",
            ),
            Survives::NotAList => (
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
}

/// Applies `change` to `existing`: the rule with every value of an attribute
/// the new kind lacks removed and its kind changed, `Ok(None)` when nothing
/// changes, or every value that survives, in attribute name order, when the
/// rule cannot be reconciled. See the module docs.
pub fn reconcile(existing: &Rule, change: Change<'_>) -> Result<Option<Rule>, Vec<Refusal>> {
    let lacked = lacked_attrs(existing, &change);
    let refusals: Vec<Refusal> = lacked
        .iter()
        .filter_map(|a| {
            survives(existing, a).map(|why| Refusal {
                attr: a.clone(),
                why,
            })
        })
        .collect();
    if !refusals.is_empty() {
        return Err(refusals);
    }
    let retype = change.changes_kind && !existing.should_keep();
    if lacked.is_empty() && !retype {
        return Ok(None);
    }
    let mut r = existing.clone();
    for a in &lacked {
        r.del_attr(a);
    }
    if retype {
        r.set_kind(change.kind);
    }
    Ok(Some(r))
}

/// The attributes of `existing` the new kind lacks, in name order.
fn lacked_attrs(existing: &Rule, change: &Change<'_>) -> Vec<String> {
    let merged =
        |info: &KindInfo, a: &str| info.mergeable.iter().chain(&info.resolve).any(|m| m == a);
    existing
        .attr_names()
        .into_iter()
        .filter(|a| {
            change.lacks.iter().any(|l| l == a)
                || (change.changes_kind
                    && change.old.is_some_and(|old| merged(old, a))
                    && !merged(change.new, a))
        })
        .collect()
}

/// Why the value of attribute `key` of `r` survives the step, or `None` when
/// the generator owns it and it goes.
fn survives(r: &Rule, key: &str) -> Option<Survives> {
    if r.should_keep() {
        return Some(Survives::KeptRule);
    }
    let assign = r.attr_assign(key)?;
    if is_kept(&assign.comments) {
        return Some(Survives::KeptAttr);
    }
    match &assign.rhs {
        Expr::List(l) => (!is_kept(&l.comments) && l.list.iter().any(|e| is_kept(e.comments())))
            .then_some(Survives::KeptEntry),
        Expr::String(_) | Expr::Literal(_) => None,
        Expr::Ident(i) if matches!(i.name.as_str(), "True" | "False" | "None") => None,
        _ => Some(Survives::NotAList),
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
            ("assets = glob([\"*.svg\"]),", Survives::NotAList),
            (
                "assets = [\"a.svg\"] + select({\"//conditions:default\": []}),",
                Survives::NotAList,
            ),
            ("assets = ASSETS,", Survives::NotAList),
            ("tsconfig = {\"compilerOptions\": {}},", Survives::NotAList),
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

    #[test]
    fn owned_values_of_every_literal_shape_go() {
        let (old, new) = (ts(), js());
        for attr in [
            "assets = [],",
            "assets =\n        # keep\n        [\"a.svg\"],",
            "tsconfig = \":tsconfig\",",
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

    #[test]
    fn a_kept_rule_keeps_its_kind_and_refuses_lacked_values() {
        let (old, new) = (ts(), js());
        let bare = rule("# keep\nts_project(name = \"lib\", srcs = [\"a.ts\"], data = [\"d\"])\n");
        assert!(reconcile(&bare, change(&old, &new, &[])).unwrap().is_none());
        let r =
            rule("# keep\nts_project(name = \"lib\", srcs = [\"a.ts\"], assets = [\"a.svg\"])\n");
        assert_eq!(
            reconcile(&r, change(&old, &new, &[])).unwrap_err(),
            vec![Refusal {
                attr: "assets".into(),
                why: Survives::KeptRule
            }]
        );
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
