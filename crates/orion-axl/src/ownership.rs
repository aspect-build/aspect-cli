//! Who manages an attribute of an existing rule, and the `# keep` marks that
//! decide it: the types of the ownership query, which orion-core computes for
//! each merge, before and after resolution, and for the kind-change step,
//! from the rule's kind info and the same verdict its merge acts on
//! (`orion_core::merge::ownership`), and which callbacks read as
//! `rule.ownership(key, phase = "generate")`.
//!
//! A `# keep` mark is a comment `# keep` or `# keep: <reason>` that the parser
//! attached to a node: a whole-line comment before it, or an end-of-line
//! comment after it. Where a comment lands follows buildtools, so the position
//! as written decides what it marks:
//!
//! | Written | Marks |
//! | --- | --- |
//! | `# keep` on the line above a rule, or `)  # keep` | the rule |
//! | `x(  # keep` | the first argument, not the rule |
//! | `# keep` on the line above `srcs = ...`, or `srcs = [...],  # keep` | the attribute |
//! | `srcs = glob([...]),  # keep` | the attribute |
//! | `srcs = [  # keep` | the list's first entry, not the attribute |
//! | `"a",  # keep`, `# keep` on the line above an entry | that entry, a label or a non-string entry alike |
//! | `srcs =` then `# keep` on its own line, then the value | the value itself, which the merge does not honour |
//!
//! An end-of-line comment after an opening bracket is read as a whole-line
//! comment of the next line, so it marks the first node after it.

use starlark_cst::{Comment, Comments};

use crate::view::ExprValue;

/// Whether a comment is a `# keep` comment.
pub fn is_keep_comment(c: &Comment) -> bool {
    let text = c.token.strip_prefix('#').unwrap_or(&c.token).trim();
    text == "keep" || text.starts_with("keep: ")
}

/// Whether a node with these comments is marked `# keep`, before it or at the
/// end of its line: Gazelle's `rule.ShouldKeep`.
pub fn is_kept(comments: &Comments) -> bool {
    comments
        .before
        .iter()
        .chain(&comments.suffix)
        .any(is_keep_comment)
}

/// `comments` without its `# keep` comments.
pub fn remove_keep(comments: &Comments) -> Comments {
    let keep = |cs: &[Comment]| -> Vec<Comment> {
        cs.iter().filter(|c| !is_keep_comment(c)).cloned().collect()
    };
    Comments::new(
        keep(&comments.before),
        keep(&comments.suffix),
        comments.after.clone(),
    )
}

/// The merge an ownership answer is about: the one before resolution, which
/// merges a kind's `mergeable` attributes as platform strings, the one after
/// it, which merges its `resolve` attributes as its `select_merge` says, or
/// the kind-change step (`orion_core::kind_change`), which merges an
/// attribute the new kind lacks as the merge before resolution merges an
/// attribute only the existing rule has, whatever the rule's kind merges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Generate,
    Resolve,
    KindChange,
}

impl Phase {
    /// The phase a callback names: `"generate"`, `"resolve"` or
    /// `"kind_change"`.
    pub fn parse(name: &str) -> Option<Phase> {
        match name {
            "generate" => Some(Phase::Generate),
            "resolve" => Some(Phase::Resolve),
            "kind_change" => Some(Phase::KindChange),
            _ => None,
        }
    }
}

/// Why the merge leaves an attribute's value as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeptBy {
    /// The attribute's assignment is marked `# keep`. Reported even when the
    /// rule is marked too or the phase does not merge the attribute, so the
    /// attribute's own mark is never hidden.
    Attr,
    /// The rule is marked `# keep`.
    Rule,
    /// Neither is marked, but the merge cannot merge the value with a
    /// generated list: with platform strings, a `glob()` the user owns (in
    /// a repository without the `glob_ownership` directive, or in the run
    /// that writes it) or another call, a
    /// `select()` keyed by anything but platforms, a list plus either, or two
    /// lists; with `select_merge = "any"`, anything but a list plus at most
    /// one `select()`, such as a name or a list plus a name.
    Value,
}

/// How one phase's merge treats an existing attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The generator manages the value: a generated value replaces it, and
    /// without one it goes. Scalars and names such as `SRCS` are owned where
    /// the merge merges platform strings: it replaces them, and drops a name
    /// from `[...] + SRCS`.
    Owned,
    /// The generator manages the value except its entries marked `# keep`,
    /// which survive the merge.
    Partial,
    /// The merge leaves the value as it is.
    Kept(KeptBy),
    /// The rule's kind does not merge the attribute in this phase, so the
    /// merge leaves it as it is, whatever it holds: a hand-written `assets`
    /// on a `js_library`, `deps` before resolution, or any attribute of a
    /// kind no language declares. Never the kind-change step's answer.
    Unmanaged,
}

impl State {
    /// The state as a callback reads it: `"owned"`, `"partial"`, `"kept"` or
    /// `"unmanaged"`.
    pub fn name(self) -> &'static str {
        match self {
            State::Owned => "owned",
            State::Partial => "partial",
            State::Kept(_) => "kept",
            State::Unmanaged => "unmanaged",
        }
    }

    /// Why a kept value is kept, as a callback reads it: `"attr"`, `"rule"`
    /// or `"value"`; `None` for any other state.
    pub fn kept_by_name(self) -> Option<&'static str> {
        match self {
            State::Kept(k) => Some(k.name()),
            _ => None,
        }
    }

    /// Why a kept value is kept; `None` for any other state.
    pub fn kept_by(self) -> Option<KeptBy> {
        match self {
            State::Kept(k) => Some(k),
            _ => None,
        }
    }
}

impl KeptBy {
    /// The reason as a callback reads it: `"attr"`, `"rule"` or `"value"`.
    pub fn name(self) -> &'static str {
        match self {
            KeptBy::Attr => "attr",
            KeptBy::Rule => "rule",
            KeptBy::Value => "value",
        }
    }
}

/// The answer of the ownership query for one attribute of an existing rule:
/// what each phase's merge does with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ownership {
    pub generate: State,
    pub resolve: State,
    pub kind_change: State,
    /// The entries marked `# keep`, in file order: those of the value's list
    /// and of its `select()` branches. Reported whatever the state.
    pub kept_entries: Vec<ExprValue>,
}

impl Ownership {
    /// An attribute no merge touches and with no kept entries.
    pub const UNMANAGED: Ownership = Ownership {
        generate: State::Unmanaged,
        resolve: State::Unmanaged,
        kind_change: State::Unmanaged,
        kept_entries: Vec::new(),
    };

    /// What `phase`'s merge does with the attribute.
    pub fn state(&self, phase: Phase) -> State {
        match phase {
            Phase::Generate => self.generate,
            Phase::Resolve => self.resolve,
            Phase::KindChange => self.kind_change,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starlark_cst::Position;

    fn comment(token: &str) -> Comment {
        Comment {
            start: Position::default(),
            token: token.into(),
        }
    }

    #[test]
    fn keep_comments_are_keep_alone_or_keep_with_a_reason() {
        for c in [
            "# keep",
            "#keep",
            "#   keep  ",
            "# keep: generated elsewhere",
        ] {
            assert!(is_keep_comment(&comment(c)), "{c}");
        }
        for c in ["# keeper", "# keep it", "# do not keep", "# keep:x"] {
            assert!(!is_keep_comment(&comment(c)), "{c}");
        }
    }

    #[test]
    fn removing_keep_leaves_other_comments() {
        let c = Comments::new(
            vec![comment("# why"), comment("# keep")],
            vec![comment("# keep: x")],
            vec![comment("# after")],
        );
        assert!(is_kept(&c));
        let r = remove_keep(&c);
        assert!(!is_kept(&r));
        assert_eq!(r.before, vec![comment("# why")]);
        assert!(r.suffix.is_empty());
        assert_eq!(r.after, vec![comment("# after")]);
    }
}
