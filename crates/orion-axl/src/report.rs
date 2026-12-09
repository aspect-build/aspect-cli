//! What a callback says while it runs: the lines it prints and the messages
//! it reports with `ctx.report(severity, message, path = None, code = None,
//! plain = False)`, in the order it said them, and how it fails:
//! `fail(*args, code = None)`.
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
//! | `failing` | an error a language collects and exits 1 for after Gazelle v2 writes, as gazelle_cc's `cc_unresolved_deps error` | best-effort output, all of it written; the run then exits non-zero, with or without `--strict`; the core holds them back and logs a language's together after its `on_finish` |
//!
//! A critical error is `fail()`, never a report: the run fails and writes
//! nothing.
//!
//! `code` names the cause of an error with a failure code, lowercase words
//! joined by `-` (`unknown-dependency`), or with a list of them for a
//! message that joins several, which the core qualifies with the language
//! and returns with the run's output (`orion_core::failure`), so a caller
//! tells causes apart without reading messages. A coded `info` or `warning`
//! message is returned too, as a diagnostic, not a failure. `plain = True`
//! writes an `info` message as `print()` writes a line, the message alone
//! (no log prefix, no path before it), for a line its reference writes
//! straight to stderr rather than through its logger, while keeping its code
//! and what it is about. Extension files get
//! this `fail` in place of Starlark's ([`register_fail`]): it fails as
//! Starlark's does, with the same message, and carries the codes, one or a
//! list for a failure that joins several errors, in the error
//! ([`failure_codes`]).

use std::cell::RefCell;

use starlark::PrintHandler;
use starlark::any::ProvidesStaticType;
use starlark::environment::GlobalsBuilder;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::values::list::ListRef;
use starlark::values::none::NoneOr;
use starlark::values::tuple::UnpackTuple;
use starlark::values::typing::StarlarkNever;
use starlark::values::{Value, ValueLike};

/// The failure code of an import nothing provides, as `ctx.find` reports
/// a deferred provider's and the resolution chain an unresolved import.
pub const UNRESOLVED_IMPORT: &str = "unresolved-import";

/// The failure code of an import of one rule that several rules provide,
/// as `ctx.find` fails for a deferred provider's and the resolution chain
/// reports an import's.
pub const AMBIGUOUS_IMPORT: &str = "ambiguous-import";

/// The failure code of deferred providers whose imports form a cycle, as
/// `ctx.find` fails for it.
pub const IMPORT_CYCLE: &str = "import-cycle";

/// How serious a reported message is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Severity {
    Info,
    Warning,
    Error,
    Failing,
}

impl Severity {
    /// The severity `ctx.report` names `name`.
    pub fn parse(name: &str) -> anyhow::Result<Severity> {
        Ok(match name {
            "info" => Severity::Info,
            "warning" => Severity::Warning,
            "error" => Severity::Error,
            "failing" => Severity::Failing,
            _ => anyhow::bail!(
                "unknown severity {name:?}: use \"info\", \"warning\", \"error\" or \"failing\", and fail() for a critical error"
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
    /// Gazelle prints a file's path. `codes` are the codes of its causes,
    /// unqualified. `plain`, only for `info`, writes the message alone,
    /// without the run's log prefix or the path.
    Report {
        severity: Severity,
        message: String,
        path: Option<String>,
        codes: Vec<String>,
        plain: bool,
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

/// `ctx.report` on any ctx: checks the severity, the code (a string or a
/// list of them) and that only an `info` message is `plain`, and appends
/// the message to the log of the worker running the call.
pub(crate) fn report(
    eval: &Evaluator,
    severity: &str,
    message: &str,
    path: Option<String>,
    code: Option<Value>,
    plain: bool,
) -> anyhow::Result<()> {
    let severity = Severity::parse(severity)?;
    if plain && severity != Severity::Info {
        anyhow::bail!("ctx.report: plain = True is for \"info\" messages only");
    }
    let codes = match code {
        Some(c) => unpack_codes("ctx.report", c)?,
        None => Vec::new(),
    };
    let log = eval
        .extra
        .and_then(|e| e.downcast_ref::<Log>())
        .ok_or_else(|| anyhow::anyhow!("ctx.report is available only while a callback runs"))?;
    log.push(Message::Report {
        severity,
        message: message.to_owned(),
        path,
        codes,
        plain,
    });
    Ok(())
}

/// A failure with the codes of its causes, as `fail(..., code = ...)` or
/// a method that fails for its caller raises it. It reads as its message
/// alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodedFailure {
    pub message: String,
    pub codes: Vec<String>,
}

impl std::fmt::Display for CodedFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CodedFailure {}

/// A failure that names no cause, which the core counts as the failing
/// callback's own (`<lang>/callback-error`).
impl From<String> for CodedFailure {
    fn from(message: String) -> CodedFailure {
        CodedFailure {
            message,
            codes: Vec::new(),
        }
    }
}

/// The failure codes `e` carries: those of a [`CodedFailure`], or none.
pub fn failure_codes(e: &starlark::Error) -> Vec<String> {
    let cause = match e.kind() {
        starlark::ErrorKind::Fail(a)
        | starlark::ErrorKind::Native(a)
        | starlark::ErrorKind::Other(a) => a,
        _ => return Vec::new(),
    };
    cause
        .downcast_ref::<CodedFailure>()
        .map(|f| f.codes.clone())
        .unwrap_or_default()
}

/// Refuses a failure code that is not lowercase words joined by `-`.
fn check_code(code: &str) -> anyhow::Result<()> {
    let words_ok = code.split('-').all(|w| {
        !w.is_empty()
            && w.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    });
    if !words_ok || !code.starts_with(|c: char| c.is_ascii_lowercase()) {
        anyhow::bail!("invalid failure code {code:?}: use lowercase words joined by \"-\"");
    }
    Ok(())
}

/// The codes the `code` argument of `caller` (`fail` or `ctx.report`)
/// names: a string, or a non-empty list of them.
fn unpack_codes(caller: &str, code: Value) -> anyhow::Result<Vec<String>> {
    let codes: Vec<String> = if let Some(c) = code.unpack_str() {
        vec![c.to_owned()]
    } else if let Some(list) = ListRef::from_value(code) {
        list.content()
            .iter()
            .map(|v| {
                v.unpack_str().map(str::to_owned).ok_or_else(|| {
                    anyhow::anyhow!("{caller}: code must be a string or a list of strings")
                })
            })
            .collect::<anyhow::Result<_>>()?
    } else {
        anyhow::bail!("{caller}: code must be a string or a list of strings");
    };
    if codes.is_empty() {
        anyhow::bail!("{caller}: code is an empty list");
    }
    for c in &codes {
        check_code(c)?;
    }
    Ok(codes)
}

/// Adds the extension files' `fail` to `builder`, in place of Starlark's.
#[starlark_module]
pub fn register_fail(builder: &mut GlobalsBuilder) {
    /// Fails the call, as Starlark's `fail`: its message is the arguments,
    /// each a string as it is or another value's repr, after a space each.
    /// `code` names the failure's cause with a failure code, lowercase
    /// words joined by `-`, or with a list of them for a failure that joins
    /// several errors; the core qualifies each with the language.
    fn fail(
        #[starlark(args)] args: UnpackTuple<Value>,
        #[starlark(require = named, default = NoneOr::None)] code: NoneOr<Value>,
    ) -> starlark::Result<StarlarkNever> {
        let mut message = String::new();
        for x in args.items {
            message.push(' ');
            match x.unpack_str() {
                Some(x) => message.push_str(x),
                None => x.collect_repr(&mut message),
            }
        }
        let cause = match code.into_option() {
            None => anyhow::Error::msg(message),
            Some(code) => anyhow::Error::new(CodedFailure {
                message,
                codes: unpack_codes("fail", code).map_err(starlark::Error::from)?,
            }),
        };
        Err(starlark::Error::new_kind(starlark::ErrorKind::Fail(cause)))
    }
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
