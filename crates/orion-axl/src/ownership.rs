//! Who manages an attribute of an existing rule, and the `# keep` marks that
//! decide it: the types of the ownership query, which orion-core computes from
//! the same verdict its merge acts on (`orion_core::merge::ownership`), and
//! which callbacks read as `rule.ownership(key)`.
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

/// Why the merge leaves an attribute's value as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeptBy {
    /// The attribute's assignment is marked `# keep`. Reported even when the
    /// rule is marked too, so the attribute's own mark is never hidden.
    Attr,
    /// The rule is marked `# keep`.
    Rule,
    /// Neither is marked, but the merge cannot merge the value with a
    /// generated list, such as a `glob()` or another call, a `select()`
    /// keyed by anything but platforms, a list plus either, or two lists.
    Value,
}

/// How the merge treats an existing attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The generator manages the value: a generated value replaces it, and
    /// without one it goes. Scalars and names such as `SRCS` are owned: the
    /// merge replaces them, and drops a name from `[...] + SRCS`.
    Owned,
    /// The generator manages the value except its entries marked `# keep`,
    /// which survive the merge.
    Partial,
    /// The merge leaves the value as it is.
    Kept(KeptBy),
}

/// The answer of the ownership query for one attribute of an existing rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ownership {
    pub state: State,
    /// The entries marked `# keep`, in file order: those of the value's list
    /// and of its `select()` branches. Reported whatever the state.
    pub kept: Vec<ExprValue>,
}

impl Ownership {
    /// The attribute the generator manages entirely, with no kept entries.
    pub const OWNED: Ownership = Ownership {
        state: State::Owned,
        kept: Vec::new(),
    };

    /// `state` as a callback reads it: `"owned"`, `"partial"` or `"kept"`.
    pub fn state_name(&self) -> &'static str {
        match self.state {
            State::Owned => "owned",
            State::Partial => "partial",
            State::Kept(_) => "kept",
        }
    }

    /// Why the value is kept, as a callback reads it: `"attr"`, `"rule"` or
    /// `"value"`, or `None` unless the state is kept.
    pub fn kept_by_name(&self) -> Option<&'static str> {
        match self.state {
            State::Kept(KeptBy::Attr) => Some("attr"),
            State::Kept(KeptBy::Rule) => Some("rule"),
            State::Kept(KeptBy::Value) => Some("value"),
            _ => None,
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
