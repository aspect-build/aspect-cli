//! What a callback says while it runs: the lines it prints and the messages
//! it reports with `ctx.report(severity, message, path = None)`, in the order
//! it said them.
//!
//! A [`Log`] is a worker's print handler and its evaluator's `extra`, so
//! `print()` and `ctx.report` land in one list and keep their relative order.
//! The worker takes the list after each call and returns it with the result.
//!
//! Severities follow Gazelle's (see `docs/orion/plan.md`, "Errors"):
//!
//! | severity | Gazelle's counterpart | effect |
//! | --- | --- | --- |
//! | `info` | a line `log.Print` writes | none |
//! | `warning` | an error of severity Warning | the run continues, even under `--strict` |
//! | `error` | an error of severity Error | best-effort output; the run fails under `--strict` |
//!
//! A critical error is `fail()`, never a report.

use std::cell::RefCell;

use starlark::PrintHandler;
use starlark::any::ProvidesStaticType;
use starlark::eval::Evaluator;

/// How serious a reported message is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    /// The severity `ctx.report` names `name`.
    pub fn parse(name: &str) -> anyhow::Result<Severity> {
        Ok(match name {
            "info" => Severity::Info,
            "warning" => Severity::Warning,
            "error" => Severity::Error,
            _ => anyhow::bail!(
                "unknown severity {name:?}: use \"info\", \"warning\" or \"error\", and fail() for a critical error"
            ),
        })
    }
}

/// One thing a callback said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// A line `print()` wrote.
    Print(String),
    /// A message `ctx.report` reported. `path` is relative to the
    /// repository root; the core prints it absolute before the message, as
    /// Gazelle prints a file's path.
    Report {
        severity: Severity,
        message: String,
        path: Option<String>,
    },
}

/// Collects what callbacks say, in order.
#[derive(Default, ProvidesStaticType)]
pub struct Log(RefCell<Vec<Message>>);

impl Log {
    /// What was said since the last take.
    pub fn take(&self) -> Vec<Message> {
        std::mem::take(&mut *self.0.borrow_mut())
    }

    pub fn push(&self, message: Message) {
        self.0.borrow_mut().push(message);
    }
}

impl PrintHandler for Log {
    fn println(&self, text: &str) -> starlark::Result<()> {
        self.push(Message::Print(text.to_owned()));
        Ok(())
    }
}

/// `ctx.report` on any ctx: checks the severity and appends the message to
/// the log of the worker running the call.
pub(crate) fn report(
    eval: &Evaluator,
    severity: &str,
    message: &str,
    path: Option<String>,
) -> anyhow::Result<()> {
    let severity = Severity::parse(severity)?;
    let log = eval
        .extra
        .and_then(|e| e.downcast_ref::<Log>())
        .ok_or_else(|| anyhow::anyhow!("ctx.report is available only while a callback runs"))?;
    log.push(Message::Report {
        severity,
        message: message.to_owned(),
        path,
    });
    Ok(())
}

/// The lines among `messages` that `print()` wrote.
pub fn printed(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|m| match m {
            Message::Print(t) => Some(t.clone()),
            Message::Report { .. } => None,
        })
        .collect()
}
