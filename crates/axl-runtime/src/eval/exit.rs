//! The error a task raises to end early with a message and no traceback.
//!
//! Four producers: AXL calls `ctx.std.process.exit(code, message)`, a Rust
//! builtin refusing a request returns [`TaskExit::error`] as its
//! `anyhow::Error`, AXL raises an error value whose type was declared with
//! `traceback = False`, which carries its exit inside a
//! [`RaisedError`](crate::engine::error::RaisedError), and a `bazel.Bazelrc`
//! builtin meets an rc Bazel itself would refuse ([`BazelrcError`]), which,
//! unless AXL `catch`es it, ends the task as Bazel would: its message and
//! Bazel's exit code for it ([`rc_exit_code`]). Each unwinds through
//! the evaluator like any other error, so `ctx.defer` callbacks still run, and
//! arrives wrapped in a `starlark::Error`. Two consumers downcast it: the task
//! runner in `MultiPhaseEval::execute_tasks_with_args`, which reports it
//! exactly like a returned `TaskConclusion` with the same code and message, and
//! the CLI's top-level error arm, for an exit raised from a feature or config
//! impl.
//! Neither prints a traceback unless `ASPECT_DEBUG` is set.
//!
//! The downcast walks the whole anyhow chain, context wrappers included, so
//! an exit stays findable however a phase wrapped it: the CLI's top-level arm
//! finds a `config.axl`'s exit through the `ConfigError` context `main`
//! attaches to it. [`TaskExit::from_anyhow`] additionally follows
//! [`EvalError`] links and opens the `io::Error` a cancelled wait arrives in.
//!
//! Code 0 is an early success. Like any exit it skips whatever the body had
//! yet to run, including a status surface's final update, so a task that
//! reports to a surface ends through its final `phases.update` instead.

use std::fmt;

use bazel::rc::BazelrcError;

use crate::engine::cancellation::{Signals, is_cancelled_error};
use crate::engine::error::RaisedError;
use crate::errln;
use crate::eval::EvalError;
use crate::eval::outcome::Outcome;

/// Bazel's exit code for a command line or rc file it refuses.
const BAD_ARGV: u8 = 2;

/// Bazel's exit code for an rc file it cannot read: its client's `INTERNAL_ERROR`.
const INTERNAL_ERROR: u8 = 37;

/// The exit code Bazel ends with on `err`: [`INTERNAL_ERROR`] for
/// an rc file it cannot read, [`BAD_ARGV`] for every other rc it refuses.
fn rc_exit_code(err: &BazelrcError) -> u8 {
    match err {
        BazelrcError::Io { .. } => INTERNAL_ERROR,
        _ => BAD_ARGV,
    }
}

/// A task ending early: the exit code it wants and, optionally, why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskExit {
    pub code: u8,
    pub message: Option<String>,
}

impl TaskExit {
    pub fn new(code: u8, message: Option<String>) -> Self {
        Self { code, message }
    }

    /// A refusal with exit code 1.
    pub fn error(message: impl Into<String>) -> Self {
        Self::new(1, Some(message.into()))
    }

    /// The exit carried by `err`, if that is what it is. `Native` is how a
    /// builtin's error arrives; `Other` is how [`EvalError`] re-wraps one,
    /// and how the evaluator reports the bytecode cancel check firing, which
    /// is the same exit a cancelled blocking builtin would have raised.
    pub fn from_starlark(err: &starlark::Error, signals: &Signals) -> Option<TaskExit> {
        if is_cancelled_error(err, signals) {
            return Some(signals.exit_for());
        }
        match err.kind() {
            starlark::ErrorKind::Native(e) | starlark::ErrorKind::Other(e) => {
                Self::from_anyhow(e, signals)
            }
            _ => None,
        }
    }

    /// The exit carried by `err`, whichever variant a phase wrapped it in.
    ///
    /// Only the two variants that can carry one are opened; every other
    /// answers `None`, `IOError` included — which nothing constructs: the
    /// filesystem errors a startup phase can hit are wrapped as
    /// `UnknownError`. A cancelled wait, which does carry a [`TaskExit`]
    /// inside an `io::Error`, arrives the same way and is opened by
    /// [`Self::from_anyhow`].
    pub fn from_eval_error(err: &EvalError, signals: &Signals) -> Option<TaskExit> {
        match err {
            EvalError::StarlarkError(e) => Self::from_starlark(e, signals),
            EvalError::UnknownError(e) => Self::from_anyhow(e, signals),
            _ => None,
        }
    }

    /// Search an `anyhow` chain for an exit, following [`EvalError`] links
    /// however deeply the phases have wrapped one another. A cancelled wait
    /// in a std-shaped helper arrives as an `io::Error` carrying the exit, so
    /// those are opened too.
    pub fn from_anyhow(err: &anyhow::Error, signals: &Signals) -> Option<TaskExit> {
        if let Some(exit) = err.downcast_ref::<TaskExit>() {
            return Some(exit.clone());
        }
        if let Some(raised) = err.downcast_ref::<RaisedError>() {
            return raised.exit().cloned();
        }
        if let Some(rc) = err.downcast_ref::<BazelrcError>() {
            return Some(Self::new(rc_exit_code(rc), Some(rc.to_string())));
        }
        if let Some(io) = err.downcast_ref::<std::io::Error>() {
            return io
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<TaskExit>())
                .cloned();
        }
        err.downcast_ref::<EvalError>()
            .and_then(|e| Self::from_eval_error(e, signals))
    }

    /// Print the message the way the task runner would have, then the
    /// traceback under `ASPECT_DEBUG`. For the consumer that has no task
    /// runner: an exit raised from a feature or config impl. `full` is the
    /// error as the evaluator raised it.
    pub fn report(&self, full: &dyn fmt::Display) {
        self.report_message();
        Self::debug_traceback(full);
    }

    /// Print the message the way the task runner would have, and nothing
    /// more: for an exit no evaluator raised, which has no traceback.
    pub fn report_message(&self) {
        Outcome::from_exit(self).report_message();
    }

    /// Print the evaluator's full rendering of the error, traceback
    /// included, when `ASPECT_DEBUG` is set. Nothing otherwise.
    pub fn debug_traceback(full: &dyn fmt::Display) {
        if std::env::var_os("ASPECT_DEBUG").is_some_and(|v| !v.is_empty()) {
            errln!("{full}");
        }
    }
}

impl fmt::Display for TaskExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.message {
            Some(message) => f.write_str(message),
            None => write!(f, "exit {}", self.code),
        }
    }
}

impl std::error::Error for TaskExit {}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(body: &str) -> anyhow::Result<Option<u8>> {
        crate::test::eval(&format!(
            r#"
def _refuse(ctx):
    {body}

def _impl(ctx):
    _refuse(ctx)
    return 0

t = task(implementation = _impl)
"#
        ))
        .run_task(0)
    }

    #[test]
    fn nested_exit_becomes_the_exit_code() {
        let exit = run(r#"ctx.std.process.exit(3, "boom")"#).expect("run_task");
        assert_eq!(exit, Some(3));
    }

    #[test]
    fn exit_requires_a_code() {
        let err = run("ctx.std.process.exit()").expect_err("a bare exit() is a bug");
        let msg = err.to_string();
        assert!(
            msg.contains("code"),
            "error should name the missing parameter: {msg}"
        );
        assert!(
            msg.contains("Traceback"),
            "a bad call keeps its trace: {msg}"
        );
    }

    #[test]
    fn exit_without_a_message_prints_nothing_but_the_bookend() {
        let exit = run("ctx.std.process.exit(1)").expect("run_task");
        assert_eq!(exit, Some(1));
    }

    #[test]
    fn exit_zero_is_an_early_success() {
        let exit = run(r#"ctx.std.process.exit(0, "nothing to do")"#).expect("run_task");
        assert_eq!(exit, Some(0));
    }

    #[test]
    fn exit_rejects_out_of_range_codes() {
        for code in ["256", "-1"] {
            let err = run(&format!("ctx.std.process.exit({code})")).expect_err(code);
            let msg = err.to_string();
            assert!(msg.contains("exit code must be 0..=255"), "{code}: {msg}");
            assert!(
                msg.contains("Traceback"),
                "{code}: a bad code is a bug, so it keeps its trace: {msg}"
            );
        }
    }

    #[test]
    fn deferred_callbacks_still_run() {
        let dir = tempfile::tempdir().expect("temp dir");
        let marker = dir.path().join("deferred");
        let exit = run(&format!(
            r#"ctx.defer(lambda: ctx.std.fs.write("{}", "ran"))
    ctx.std.process.exit(2, "stop")"#,
            marker.display()
        ))
        .expect("run_task");
        assert_eq!(exit, Some(2));
        assert!(
            marker.exists(),
            "ctx.defer did not run before the exit was reported"
        );
    }

    #[test]
    fn native_task_exit_downcasts_but_plain_errors_do_not() {
        let exit = starlark::Error::new_native(anyhow::Error::new(TaskExit::error("x")));
        assert_eq!(
            TaskExit::from_starlark(&exit, &Signals::new()),
            Some(TaskExit::error("x"))
        );
        let plain = starlark::Error::new_native(anyhow::anyhow!("x"));
        assert_eq!(TaskExit::from_starlark(&plain, &Signals::new()), None);

        let wrapped: anyhow::Error = EvalError::from(exit).into();
        assert_eq!(
            TaskExit::from_anyhow(&wrapped, &Signals::new()).map(|e| e.code),
            Some(1)
        );
        let context = wrapped.context("outer");
        assert_eq!(
            TaskExit::from_anyhow(&context, &Signals::new()).map(|e| e.code),
            Some(1)
        );
    }

    /// An rc Bazel would refuse ends the task with Bazel's message and exit
    /// code, whichever `bazel.Bazelrc` builtin meets it.
    #[test]
    fn an_rc_bazel_refuses_exits_as_bazel_does() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join(".bazelrc"), "build:ci --jobs=4\n").expect(".bazelrc");
        let exit = run(&format!(
            r#"ctx.bazel.parse_rc(root = "{}", startup_flags = ["--nosystem_rc", "--nohome_rc"], flags = ["--config=nope"]).expand_all(command = "build")"#,
            dir.path().display()
        ))
        .expect("run_task");
        assert_eq!(exit, Some(BAD_ARGV));

        let err = anyhow::Error::new(BazelrcError::UndefinedConfig {
            name: "nope".to_string(),
            requested_by: Vec::new(),
        })
        .context("outer");
        assert_eq!(
            TaskExit::from_anyhow(&err, &Signals::new()),
            Some(TaskExit::new(
                BAD_ARGV,
                Some("Config value 'nope' is not defined in any .rc file".to_string())
            ))
        );
    }

    /// An rc file that cannot be read is Bazel's exit 37, not a refusal.
    #[test]
    fn an_unreadable_rc_exits_37() {
        let err = anyhow::Error::new(BazelrcError::Io {
            file: "/x/.bazelrc".into(),
            source: std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        });
        assert_eq!(
            TaskExit::from_anyhow(&err, &Signals::new()).map(|e| e.code),
            Some(INTERNAL_ERROR)
        );
    }

    /// A feature impl runs before the task runner is involved, so its exit
    /// reaches the caller as the eval error the CLI's top-level arm inspects.
    #[test]
    fn exit_from_a_feature_impl_is_found_in_the_eval_error() {
        let err = crate::test::eval(
            r#"
def _feature(ctx):
    ctx.std.process.exit(4, "not here")

def _impl(ctx):
    return 0

Guard = feature(implementation = _feature)
t = task(implementation = _impl)
"#,
        )
        .with_features(&["Guard"])
        .run_task(0)
        .expect_err("a feature impl exit is an error to the task runner");
        assert_eq!(
            TaskExit::from_anyhow(&err, &Signals::new()).map(|e| e.code),
            Some(4)
        );
    }

    /// A task body that raises `error_type` from a helper, declared at the top
    /// of the module like any error type.
    fn raise(error_type: &str, raise: &str) -> anyhow::Result<Option<u8>> {
        crate::test::eval(&format!(
            r#"
Raised = {error_type}

def _refuse(ctx):
    {raise}

def _impl(ctx):
    _refuse(ctx)
    return 0

t = task(implementation = _impl)
"#
        ))
        .run_task(0)
    }

    #[test]
    fn a_traceback_free_error_ends_the_task_with_code_one() {
        let exit = raise(
            "error.type(traceback = False)",
            r#"fail(Raised("run `aspect auth login` first"))"#,
        )
        .expect("a refusal is reported, not propagated");
        assert_eq!(exit, Some(1));
    }

    #[test]
    fn an_error_with_a_traceback_stays_a_failure() {
        let err = raise(
            r#"error.type(fields = {"deployment": str})"#,
            r#"fail(Raised("no ack", deployment = "prod"))"#,
        )
        .expect_err("an error that keeps its traceback propagates");
        let msg = format!("{err:#}");
        assert!(msg.contains("Raised: no ack"), "{msg}");
        assert!(msg.contains("Traceback"), "{msg}");
        assert_eq!(TaskExit::from_anyhow(&err, &Signals::new()), None);
    }

    #[test]
    fn a_traceback_free_error_from_a_feature_impl_is_found_in_the_eval_error() {
        let err = crate::test::eval(
            r#"
Refusal = error.type(traceback = False)

def _feature(ctx):
    fail(Refusal("not here"))

def _impl(ctx):
    return 0

Guard = feature(implementation = _feature)
t = task(implementation = _impl)
"#,
        )
        .with_features(&["Guard"])
        .run_task(0)
        .expect_err("a feature impl refusal is an error to the task runner");
        let exit = TaskExit::from_anyhow(&err, &Signals::new()).expect("the refusal's exit");
        assert_eq!((exit.code, exit.message.as_deref()), (1, Some("not here")));
    }

    #[test]
    fn display_is_the_message_or_the_code() {
        assert_eq!(TaskExit::error("nope").to_string(), "nope");
        assert_eq!(TaskExit::new(7, None).to_string(), "exit 7");
    }
}
