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
//!
//! [`crate::Output::diagnostics`] holds every coded message a run reported,
//! warnings and coded `info` messages included, each as a [`Diagnostic`]
//! per code with its [`Level`] and, where the reporter knew it, the
//! directory it is about; a message reported twice is listed twice. The core codes its own messages that mirror a line a reference
//! generator logs, such as [`UNMERGEABLE_EXPRESSION`], so the parity harness
//! can hold a run's messages to the reference's by cause rather than by
//! wording.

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
/// A generated rule sets an attribute its kind merges to a `generate.Glob`,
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
/// A merged attribute whose existing value is an expression the merge
/// cannot combine with the generated one, so it is left as it is: Gazelle's
/// `could not merge expression` error (a log line in Gazelle v1).
pub const UNMERGEABLE_EXPRESSION: &str = "core/unmergeable-expression";
/// A second rule of a label the index already holds, which the index drops:
/// Gazelle's `multiple rules found with label` line.
pub const DUPLICATE_LABEL: &str = "core/duplicate-label";
/// A language's rule whose name an existing rule of a kind no extension
/// declares holds, which aspect-gazelle's host refused: `<lang>/name-clash`.
pub const NAME_CLASH: &str = "name-clash";
/// The name, under a language, of a callback failure without a code.
pub const CALLBACK_ERROR: &str = "callback-error";
/// The name, under a language, of an error a callback reported without a
/// code.
pub const REPORT_ERROR: &str = "report-error";
/// A language's rule that the merge appended beside another rule of its
/// name, a package Bazel rejects: `<lang>/duplicate-rule`.
pub const DUPLICATE_RULE: &str = "duplicate-rule";

/// `name`, a code an extension gave, under `owner`, the language that gave
/// it (`driver` for the driver).
pub fn qualified(owner: &str, name: &str) -> String {
    format!("{owner}/{name}")
}

/// How serious a reported message is, for [`Diagnostic`]: an error of
/// severity error, failing or critical; a warning; or an `info` message,
/// a line the run logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    Error,
    Warning,
    Info,
}

/// A coded message a run reported: its level, its code, and the directory
/// it is about, relative to the repository root (`""` for the root), when
/// the reporter knew it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Diagnostic {
    pub level: Level,
    pub code: String,
    pub subject: Option<String>,
}

/// The directory a message about the path `rel` (relative to the
/// repository root `root`, a file or a directory) is about: `rel` when it
/// is a directory, else the directory holding it.
pub fn subject_of(root: &std::path::Path, rel: &str) -> String {
    if rel.is_empty() || root.join(rel).is_dir() {
        return rel.to_owned();
    }
    rel.rsplit_once('/').map_or("", |(dir, _)| dir).to_owned()
}

/// A line a stage logs, with the code of what it is about when it mirrors a
/// line a reference generator logs, and the directory it is about, when the
/// stage knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub text: String,
    pub code: Option<&'static str>,
    pub subject: Option<String>,
}

impl Note {
    /// A line that mirrors a reference generator's line of cause `code`.
    pub fn coded(code: &'static str, text: String) -> Note {
        Note {
            text,
            code: Some(code),
            subject: None,
        }
    }
}

impl From<String> for Note {
    fn from(text: String) -> Note {
        Note {
            text,
            code: None,
            subject: None,
        }
    }
}

/// An error and the codes of its causes: one, or several when it joins
/// several errors into one message; and the directory it is about, when
/// known (see [`Diagnostic`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Coded {
    pub codes: Vec<String>,
    pub text: String,
    pub subject: Option<String>,
}

impl Coded {
    pub fn new(code: &str, text: impl Into<String>) -> Coded {
        Coded {
            codes: vec![code.to_owned()],
            text: text.into(),
            subject: None,
        }
    }

    /// This error, about the directory `rel`.
    pub fn about(self, rel: &str) -> Coded {
        Coded {
            subject: Some(rel.to_owned()),
            ..self
        }
    }

    /// `errors` as one error, their texts joined by newlines, about the
    /// directory they are all about, if they are about one; None when there
    /// are none.
    pub fn joined(errors: Vec<Coded>) -> Option<Coded> {
        let subject = errors.first()?.subject.clone();
        let subject = subject.filter(|s| errors.iter().all(|e| e.subject.as_ref() == Some(s)));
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
            subject,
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
        assert_eq!(joined.subject, None);
        let about = Coded::joined(vec![
            Coded::new(BUILD_FILE, "a").about("x"),
            Coded::new(DIRECTIVE_FILE, "b").about("x"),
        ])
        .unwrap();
        assert_eq!(about.subject.as_deref(), Some("x"));
        assert_eq!(Coded::joined(Vec::new()), None);
        assert_eq!(
            qualified("js", "unknown-dependency"),
            "js/unknown-dependency"
        );
    }
}
