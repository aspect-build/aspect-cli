//! Failure codes: a stable name for the cause of each error a run reports,
//! so a caller can tell two causes of one failed run apart without reading
//! its messages, whose wording follows the reference's and may change.
//!
//! A code is `<owner>/<name>`: the owner is `core` for the core's own
//! errors and the language's name for an extension's, the name lowercase
//! words joined by `-`. An extension names the cause of a `fail()` with its
//! `code` argument and of a reported error with `ctx.report`'s; the core
//! prefixes it with the language. A callback that fails without a code gets
//! [`CALLBACK_ERROR`] under its language, and an error it reports without
//! one [`REPORT_ERROR`].
//!
//! [`crate::Output::failure_codes`] holds the codes of a run's errors of
//! severity error, failing or critical and of whatever else failed it. The
//! codes are listed in `docs/orion/plan.md`, "Errors".

/// The run cannot be set up: an option, `MODULE.bazel` or a directory to
/// update is invalid.
pub const SETUP: &str = "core/setup";
/// An extension does not load.
pub const LOAD: &str = "core/load";
/// A command-line flag is unknown or malformed.
pub const INVALID_FLAG: &str = "core/invalid-flag";
/// A directory cannot be listed.
pub const UNREADABLE_DIR: &str = "core/unreadable-dir";
/// A BUILD file cannot be read or parsed.
pub const BUILD_FILE: &str = "core/build-file";
/// A `directive_file` cannot be read or parsed, or names another.
pub const DIRECTIVE_FILE: &str = "core/directive-file";
/// A directive no language reads.
pub const UNKNOWN_DIRECTIVE: &str = "core/unknown-directive";
/// A directive whose value the core or a language's typed directive
/// refuses, or one set where it does not apply.
pub const INVALID_DIRECTIVE: &str = "core/invalid-directive";
/// A directive aspect-gazelle's runner removed.
pub const REMOVED_DIRECTIVE: &str = "core/removed-directive";
/// A `map_kind` or `alias_kind` chain cannot be followed.
pub const MAP_KIND: &str = "core/map-kind";
/// An extraction fails on a file.
pub const EXTRACT: &str = "core/extract";
/// A `fix` callback's edit cannot be applied.
pub const FIX_EDIT: &str = "core/fix-edit";
/// A generated rule sets an attribute its kind merges to an `orion.Glob`,
/// from a language not declared with `generates_globs`.
pub const UNDECLARED_GLOB: &str = "core/undeclared-glob";
/// A callback names an invalid label.
pub const INVALID_LABEL: &str = "core/invalid-label";
/// An existing rule cannot take a generated rule's kind.
pub const KIND_CHANGE_REFUSED: &str = "core/kind-change-refused";
/// A file cannot be written.
pub const EMIT: &str = "core/emit";
/// Diff mode found a BUILD file to change.
pub const DIFF: &str = "core/diff";
/// The driver failed.
pub const DRIVER: &str = "core/driver";
/// The name, under a language, of a callback failure without a code.
pub const CALLBACK_ERROR: &str = "callback-error";
/// The name, under a language, of an error a callback reported without a
/// code.
pub const REPORT_ERROR: &str = "report-error";

/// `name`, a code an extension gave, under `owner`, the language that gave
/// it (`driver` for the driver).
pub fn qualified(owner: &str, name: &str) -> String {
    format!("{owner}/{name}")
}

/// An error and the codes of its causes: one, or several when it joins
/// several errors into one message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coded {
    pub codes: Vec<String>,
    pub text: String,
}

impl Coded {
    pub fn new(code: &str, text: impl Into<String>) -> Coded {
        Coded {
            codes: vec![code.to_owned()],
            text: text.into(),
        }
    }

    /// `errors` as one error, their texts joined by newlines, or None when
    /// there are none.
    pub fn joined(errors: Vec<Coded>) -> Option<Coded> {
        if errors.is_empty() {
            return None;
        }
        let mut codes = Vec::new();
        let mut texts = Vec::with_capacity(errors.len());
        for e in errors {
            for c in e.codes {
                if !codes.contains(&c) {
                    codes.push(c);
                }
            }
            texts.push(e.text);
        }
        Some(Coded {
            codes,
            text: texts.join("\n"),
        })
    }
}

impl std::fmt::Display for Coded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joined_errors_keep_each_code_once() {
        let joined = Coded::joined(vec![
            Coded::new(BUILD_FILE, "a"),
            Coded::new(DIRECTIVE_FILE, "b"),
            Coded::new(BUILD_FILE, "c"),
        ])
        .unwrap();
        assert_eq!(joined.text, "a\nb\nc");
        assert_eq!(joined.codes, [BUILD_FILE, DIRECTIVE_FILE]);
        assert_eq!(Coded::joined(Vec::new()), None);
        assert_eq!(
            qualified("js", "unknown-dependency"),
            "js/unknown-dependency"
        );
    }
}
