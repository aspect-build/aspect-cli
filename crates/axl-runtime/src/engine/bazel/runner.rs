//! The runtime's [`bazel::runner::Runner`]: bazel clients are spawned bound to
//! a cancellation token, so a cancel stops them and a wait on one is a safe
//! point.

use std::io;
use std::process::{Command, ExitStatus, Output};
use std::sync::Arc;

use bazel::runner::{Child, Runner};

use crate::engine::cancellation::Signals;
use crate::engine::children::{self, Spawned};

/// Runs bazel clients bound to [`Signals::default_binding`]: a cancel (Ctrl-C,
/// a `SIGTERM` to the CLI) stops the ones it finds running, one started after
/// it runs on a token of its own that only the CLI's exit cancels, and waiting
/// on one is a point where the task can unwind.
pub(crate) struct DefaultRunner<'a>(pub(crate) &'a Arc<Signals>);

impl Runner for DefaultRunner<'_> {
    /// Honors the `BAZEL_REAL` env var (the bazelisk convention) so wrapped
    /// invocations and tests can substitute their own binary; falls back to
    /// plain `"bazel"` and lets the OS resolve it via `PATH`.
    fn binary(&self) -> String {
        std::env::var("BAZEL_REAL").unwrap_or_else(|_| "bazel".to_string())
    }

    fn spawn(&self, cmd: &mut Command) -> io::Result<Box<dyn Child>> {
        Ok(Box::new(children::spawn_bazel(cmd, self.0)?))
    }

    fn cancelled(&self) -> bool {
        self.0.should_unwind()
    }
}

/// [`DefaultRunner`] bound to a token given rather than the root: the probes
/// of one build or run (its server's `info`, the aspects it materializes, the
/// flags a run adds), on that build's own token, so a cleanup build a task
/// starts after its stop, on a token of its own (`cancellation =
/// ctx.cancellation.new()`), is not stopped at its probes; and the version
/// probe, on the default binding taken once for both its asks
/// (`bazel_version::get`).
pub(crate) struct TokenRunner<'a>(
    pub(crate) &'a Arc<Signals>,
    pub(crate) &'a tokio_util::sync::CancellationToken,
);

impl Runner for TokenRunner<'_> {
    fn binary(&self) -> String {
        DefaultRunner(self.0).binary()
    }

    fn spawn(&self, cmd: &mut Command) -> io::Result<Box<dyn Child>> {
        Ok(Box::new(children::spawn_bazel_bound(cmd, self.0, self.1)?))
    }

    fn cancelled(&self) -> bool {
        self.0.should_unwind()
    }
}

impl Child for Spawned {
    fn wait(&self) -> io::Result<ExitStatus> {
        Spawned::wait(self)
    }

    fn wait_with_output(self: Box<Self>) -> io::Result<Output> {
        Spawned::wait_with_output(*self)
    }
}
