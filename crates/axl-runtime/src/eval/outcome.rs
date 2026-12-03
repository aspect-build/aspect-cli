//! How a task ended, resolved to one shape whichever way `_impl` finished.
//!
//! `_impl` can return a bare `int`, return a `TaskConclusion`, raise a
//! [`TaskExit`], or fail outright. Everything the runtime does afterwards,
//! from printing the message and calling the post-task hooks to choosing the
//! bookend verdict, reads an [`Outcome`], so the endings cannot drift apart in
//! how they render. The [`Ending`] beside it keeps what only the error itself
//! can provide: the traceback, and whether the error still has to propagate.

use starlark::values::Value;
use starlark::values::ValueLike;

use crate::diag;
use crate::engine::cancellation::Signals;
use crate::engine::task_info::TaskConclusion;
use crate::eval::TaskExit;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Outcome {
    /// `None` when `_impl` returned neither an `int` nor a `TaskConclusion`;
    /// the runtime renders that as a pass.
    pub(crate) exit_code: Option<u8>,
    pub(crate) flagged: bool,
    /// Bookend suffix, rendered as `· <text>` when non-empty.
    pub(crate) text: String,
    /// Why the task ended, printed on its own line before the bookend.
    pub(crate) message: Option<String>,
    /// An error ended the body ([`Self::from_error`]); the task history
    /// records it as `error`, never `cancelled`.
    pub(crate) errored: bool,
}

/// How the body stopped.
pub(crate) enum Ending {
    Returned,
    /// A [`TaskExit`]; the error is kept so `ASPECT_DEBUG` can show its trace.
    Exited(starlark::Error),
    /// Anything else. Propagated once the post-task hooks and defers have run.
    Failed(starlark::Error),
}

impl Outcome {
    /// Resolve the body's result into an outcome and how it ended.
    pub(crate) fn resolve(
        result: Result<Value<'_>, starlark::Error>,
        signals: &Signals,
    ) -> (Self, Ending) {
        match result {
            Ok(ret) => (Self::from_return(ret), Ending::Returned),
            Err(e) => match TaskExit::from_starlark(&e, signals) {
                Some(exit) => (Self::from_exit(&exit), Ending::Exited(e)),
                None => (Self::from_error(&e), Ending::Failed(e)),
            },
        }
    }

    /// The outcome of `_impl` returning `ret`: a `TaskConclusion` verbatim, a
    /// bare `int` as the exit code, anything else a pass with nothing to say.
    pub(crate) fn from_return(ret: Value<'_>) -> Self {
        if let Some(tc) = ret.downcast_ref::<TaskConclusion>() {
            Self {
                exit_code: Some(tc.exit_code as u8),
                flagged: tc.flagged,
                text: tc.text.clone(),
                message: tc.message.clone(),
                errored: false,
            }
        } else {
            Self {
                exit_code: ret.unpack_i32().map(|code| code as u8),
                flagged: false,
                text: String::new(),
                message: None,
                errored: false,
            }
        }
    }

    pub(crate) fn from_exit(exit: &TaskExit) -> Self {
        Self {
            exit_code: Some(exit.code),
            flagged: false,
            text: String::new(),
            message: exit.message.clone(),
            errored: false,
        }
    }

    /// The outcome of the body failing with `err`: exit code 1 and the error's
    /// one-line summary, without the traceback, as the message.
    pub(crate) fn from_error(err: &starlark::Error) -> Self {
        Self {
            exit_code: Some(1),
            flagged: false,
            text: String::new(),
            message: Some(err.without_diagnostic().to_string()),
            errored: true,
        }
    }

    /// Whether the run reads as cancelled: it was cancelled
    /// (`root_cancelled`, `TaskInfo::cancelled_reading`: the reading its last
    /// terminal status update went out with, or the token as the body ended
    /// if none did or a status surface was still open) and it failed,
    /// whatever the exit code, other than by an error. A cancelled run that
    /// exits 0 passed. The verdict and the post-task hooks' conclusion apply
    /// this copy of the rule; the task history stores the raw reading and
    /// `std::history`'s `outcome_of` applies its own.
    ///
    /// An error raised after a terminal status update cannot retract what
    /// that update told its surfaces: one that went out cancelled still
    /// says so, while this reads false and the history says `error`. So a
    /// builtin task that refuses to go on after its terminal update ends
    /// with `ctx.std.process.exit`, never `fail`.
    pub(crate) fn cancelled(&self, root_cancelled: bool) -> bool {
        root_cancelled && !self.errored && matches!(self.exit_code, Some(code) if code != 0)
    }

    /// The `TaskConclusion` handed to post-task hooks; `root_cancelled` is
    /// as for [`Self::cancelled`].
    pub(crate) fn to_conclusion(&self, root_cancelled: bool) -> TaskConclusion {
        TaskConclusion {
            exit_code: i32::from(self.exit_code.unwrap_or(0)),
            text: self.text.clone(),
            flagged: self.flagged,
            message: self.message.clone(),
            cancelled: self.cancelled(root_cancelled),
        }
    }

    /// The severity `message` is printed with, following the verdict the
    /// bookend will show: `ERROR` for a failure, `WARNING` when flagged,
    /// `INFO` for a clean pass.
    pub(crate) fn severity(&self) -> diag::Severity {
        match self.exit_code {
            Some(code) if code != 0 => diag::Severity::Error,
            _ if self.flagged => diag::Severity::Warning,
            _ => diag::Severity::Info,
        }
    }

    /// Print `message`, if any, at [`Self::severity`].
    pub(crate) fn report_message(&self) {
        if let Some(message) = &self.message {
            diag::emit(self.severity(), message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diag::Severity;

    fn outcome(exit_code: Option<u8>, flagged: bool) -> Outcome {
        Outcome {
            exit_code,
            flagged,
            text: String::new(),
            message: Some("why".to_string()),
            errored: false,
        }
    }

    /// A run reads as cancelled only when its root was cancelled and it
    /// failed, whatever the code.
    #[test]
    fn cancelled_needs_a_cancel_and_a_failure() {
        assert!(outcome(Some(8), false).cancelled(true));
        assert!(outcome(Some(143), false).cancelled(true));
        assert!(!outcome(Some(0), false).cancelled(true));
        assert!(!outcome(None, false).cancelled(true));
        assert!(!outcome(Some(130), false).cancelled(false));
        assert!(outcome(Some(8), false).to_conclusion(true).cancelled);
        assert!(!outcome(Some(0), false).to_conclusion(true).cancelled);
    }

    /// An error that ends a cancelled run is an error, as the task history
    /// records it, not a cancel.
    #[test]
    fn an_error_is_never_cancelled() {
        let err = crate::test::eval("fail('boom')")
            .check()
            .expect_err("fail() errors");
        let errored = Outcome::from_error(&err);
        assert!(errored.errored);
        assert!(!errored.cancelled(true));
        assert!(!errored.to_conclusion(true).cancelled);
    }

    fn from_return_of(expr: &str) -> Outcome {
        crate::test::eval(&format!("x = {expr}")).with_value("x", Outcome::from_return)
    }

    #[test]
    fn message_severity_follows_the_verdict() {
        assert_eq!(outcome(Some(1), false).severity(), Severity::Error);
        // Failure dominates the flag, as it does on the bookend.
        assert_eq!(outcome(Some(1), true).severity(), Severity::Error);
        assert_eq!(outcome(Some(0), true).severity(), Severity::Warning);
        assert_eq!(outcome(Some(0), false).severity(), Severity::Info);
        assert_eq!(outcome(None, false).severity(), Severity::Info);
    }

    #[test]
    fn a_returned_conclusion_is_taken_verbatim() {
        assert_eq!(
            from_return_of(
                r#"TaskConclusion(exit_code = 2, text = "t", flagged = True, message = "m")"#
            ),
            Outcome {
                exit_code: Some(2),
                flagged: true,
                text: "t".to_string(),
                message: Some("m".to_string()),
                errored: false,
            }
        );
    }

    #[test]
    fn a_returned_int_is_the_exit_code() {
        assert_eq!(
            from_return_of("7"),
            Outcome {
                exit_code: Some(7),
                flagged: false,
                text: String::new(),
                message: None,
                errored: false,
            }
        );
    }

    #[test]
    fn any_other_return_is_a_pass_with_nothing_to_say() {
        assert_eq!(from_return_of("None").exit_code, None);
        assert_eq!(from_return_of(r#""done""#).exit_code, None);
    }

    #[test]
    fn an_exit_carries_its_code_and_message() {
        assert_eq!(
            Outcome::from_exit(&TaskExit::new(3, Some("stop".to_string()))),
            Outcome {
                exit_code: Some(3),
                flagged: false,
                text: String::new(),
                message: Some("stop".to_string()),
                errored: false,
            }
        );
    }
}
