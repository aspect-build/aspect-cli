use std::cell::RefCell;
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;

use allocative::Allocative;
use derive_more::Display;
use either::Either;
use starlark::collections::SmallMap;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::eval::Evaluator;
use starlark::starlark_simple_value;
use starlark::values;
use starlark::values::NoSerialize;
use starlark::values::ProvidesStaticType;
use starlark::values::Trace;
use starlark::values::Tracer;
use starlark::values::ValueLike;
use starlark::values::dict::UnpackDictEntries;
use starlark::values::list::UnpackList;
use starlark::values::none::NoneOr;
use starlark::values::none::NoneType;
use starlark::values::starlark_value;
use starlark::values::tuple::UnpackTuple;
use starlark::{
    environment::GlobalsBuilder, starlark_module,
    values::starlark_value_as_type::StarlarkValueAsType,
};

use crate::engine::cancellation;
use crate::engine::children;
use crate::engine::std::io::Stdio as StdStdio;
use crate::engine::store::Env;
use axl_proto;
use axl_types::stream::Writable;

mod bazel_version;
mod build;
mod cancel;
mod iter;
mod output;
mod query;
mod retry;
mod run;
mod runner;
mod stored_events;
mod stored_execlog;
mod wrappers;

use wrappers::ExecLogSink;

/// The console processor a build or test runs with: `output`, or, when the
/// call gives none and leaves both stdout and stderr to the runtime, one from
/// the task's `BazelTrait.output_stages` and the stages its `output_start`
/// hooks return, whose capture flags go after `flags`, so they win. A call
/// that redirects either stream gets no processing and no flags: Bazel's
/// output as it wired it. What is shown follows the user's own `--curses`
/// and `--color` in `flags` for `command` (the call's, or an active rc's,
/// which the CLI restates as `--default_override` tokens, read as Bazel
/// takes them; with no rc active, Bazel's own rc files are not read for
/// them), when they gave one, and plain lines give Bazel's status line no
/// more often than the user's own `--show_progress_rate_limit` there
/// (`output::pace_to_user`).
/// An `output` the call gives is used as it is, its flags appended after
/// `flags` too (unless the call already carries them), as it was made for
/// them. Also returns those capture flags when the call carried them, so
/// they are among the call's own options; none where the console appended
/// its flags itself or there is none.
/// A processor with an `intercept` stage needs `BazelTrait.output_intercept`
/// hooks to answer its lines; without them the call is refused as a
/// `TaskExit`, reported without a traceback, whether the stage came from the
/// trait or from the call's own `output`.
fn console_for<'v>(
    output: Option<bazel::console::Config>,
    stderr_free: bool,
    stdout_inherited: bool,
    flags: &mut Vec<String>,
    command: &str,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<(Option<bazel::console::Config>, Vec<&'static str>)> {
    let from_trait = output::TraitConsole::of(eval);
    let mut carried = Vec::new();
    let config = match (output, &from_trait) {
        (Some(mut config), _) => {
            let extra: Vec<String> = config
                .bazel_flags()
                .into_iter()
                .map(str::to_string)
                .collect();
            let at = flags
                .windows(extra.len())
                .position(|w| w == extra.as_slice());
            output::pace_to_user(&mut config, &flags[..at.unwrap_or(flags.len())], command);
            if at.is_none() {
                flags.extend(extra);
            } else {
                carried = config.bazel_flags();
            }
            Some(config)
        }
        (None, Some(t)) if stderr_free && stdout_inherited => {
            let mut stages = t.stages.clone();
            stages.extend(t.started(eval)?);
            // Captured even with no stages when hidden (inherited, it would
            // be shown) or framed (frames run only while a captured console
            // is open).
            if stages.is_empty() && t.display != "none" && t.frame.is_empty() {
                None
            } else {
                let mut config = output::processor_config(output::ProcessorSettings {
                    display: output::DisplayMode::parse(&t.display)?
                        .unless_user_chose(flags, command),
                    stages,
                    colour: None,
                    show_colour: output::user_choice(flags, "color", command),
                    progress: t.progress
                        && output::user_choice(flags, "show_progress", command) != Some(false),
                    palette: crate::theme::shown(
                        Env::from_eval(eval)?,
                        output::user_choice(flags, "color", command),
                    ),
                });
                output::pace_to_user(&mut config, flags, command);
                flags.extend(config.bazel_flags().into_iter().map(str::to_string));
                Some(config)
            }
        }
        (None, _) => None,
    };
    if let Some(config) = &config
        && config.intercepts()
        && from_trait.as_ref().is_none_or(|t| t.intercept.is_empty())
    {
        return Err(crate::eval::TaskExit::error(
            "an `intercept` stage holds lines for the `BazelTrait.output_intercept` hooks to \
             answer, and this task has none: add a hook, or leave the stage out",
        )
        .into());
    }
    Ok((config, carried))
}

/// Resolve the `(stdout, stderr)` `Stdio` slots from the Starlark args.
///
/// Tri-state for each per-fd arg: not passed → inherit, Starlark `None` →
/// `/dev/null`, `Writable` → fd-dup that handle into the child. The `stdio`
/// shorthand sets both slots from a single `Stdio` bundle; combining it with
/// per-fd `stdout`/`stderr` is an error so the resolution stays unambiguous.
/// So is giving `stderr` or `stdio` alongside an `output` processor, which
/// owns the child's stderr (`capturing`).
fn resolve_stdio(
    stdio: NoneOr<StdStdio>,
    stdout: Option<NoneOr<Writable>>,
    stderr: Option<NoneOr<Writable>>,
    capturing: bool,
) -> anyhow::Result<(Stdio, Stdio)> {
    if capturing && (stderr.is_some() || !stdio.is_none()) {
        anyhow::bail!(
            "output captures the child's stderr itself, so it cannot be combined with \
             stderr or stdio; pass stdout for the other stream"
        );
    }
    if let NoneOr::Other(s) = stdio {
        if stdout.is_some() || stderr.is_some() {
            anyhow::bail!("stdio cannot be combined with stdout/stderr; pass one or the other");
        }
        return Ok((
            build::writable_to_stdio(&s.stdout)?,
            build::writable_to_stdio(&s.stderr)?,
        ));
    }
    // A captured console takes Bazel's stderr through the CLI in place of
    // this inherit, and Bazel says next to nothing on stdout then, so only an
    // uncaptured Bazel is an untracked writer.
    let to_stdio = |spec: Option<NoneOr<Writable>>, fd: i32| -> anyhow::Result<Stdio> {
        match spec {
            None => {
                if !capturing {
                    axl_types::terminal::note_untracked_writer(fd);
                }
                Ok(Stdio::inherit())
            }
            Some(NoneOr::None) => Ok(Stdio::null()),
            Some(NoneOr::Other(w)) => Ok(build::writable_to_stdio(&w)?),
        }
    };
    Ok((to_stdio(stdout, 1)?, to_stdio(stderr, 2)?))
}

fn partition_build_events(
    arg: Either<bool, UnpackList<Either<build::BuildEventSink, build::BuildEventIter>>>,
) -> (bool, Vec<build::BuildEventSink>, Vec<build::BuildEventIter>) {
    match arg {
        Either::Left(b) => (b, vec![], vec![]),
        Either::Right(items) => {
            let mut sinks = vec![];
            let mut iters = vec![];
            for item in items.items {
                match item {
                    Either::Left(s) => sinks.push(s),
                    Either::Right(i) => iters.push(i),
                }
            }
            (true, sinks, iters)
        }
    }
}

/// Split the `execution_log=` argument into "is the stream enabled", the sinks
/// and the iterator handles. `False` leaves the log off and a list turns it on.
/// `True` is refused, because it names no consumer.
fn partition_execution_log(
    arg: Either<bool, UnpackList<Either<ExecLogSink, iter::ExecLogIter>>>,
) -> anyhow::Result<(bool, Vec<ExecLogSink>, Vec<iter::ExecLogIter>)> {
    Ok(match arg {
        Either::Left(false) => (false, vec![], vec![]),
        Either::Left(true) => anyhow::bail!(
            "`execution_log = True` names no consumer of the log. Pass \
             `execution_log = [handle]` with `handle = bazel.execution_log.iterator()` \
             and iterate the handle, pass sinks such as \
             `bazel.execution_log.compact_file(path = ...)`, or pass \
             `[bazel.execution_log.record()]` to only record it in the task invocation's history."
        ),
        Either::Right(items) => {
            let mut sinks = vec![];
            let mut iters = vec![];
            for item in items.items {
                match item {
                    Either::Left(s) => sinks.push(s),
                    Either::Right(i) => iters.push(i),
                }
            }
            (true, sinks, iters)
        }
    })
}

/// Split the `workspace_events=` argument into "is the stream enabled" and the
/// iterator handles. A list of handles turns the log on. `False` and `[]` leave
/// it off: with no handle nothing would read the log. `True` is refused,
/// because it names no consumer.
fn partition_workspace_events(
    arg: Either<bool, UnpackList<iter::WorkspaceEventIter>>,
) -> anyhow::Result<(bool, Vec<iter::WorkspaceEventIter>)> {
    Ok(match arg {
        Either::Left(false) => (false, vec![]),
        Either::Left(true) => anyhow::bail!(
            "`workspace_events = True` names no consumer of the log. Pass \
             `workspace_events = [handle]` with `handle = bazel.workspace_events.iterator()` \
             and iterate the handle."
        ),
        Either::Right(list) => (!list.items.is_empty(), list.items),
    })
}

/// Resolve the Bazel version a `Bazelrc` should use for version-gated
/// options: an explicit `requested` string when given, else the running
/// Bazel's ([`bazel_version::get`]), asked only when `rc` actually carries
/// a gated option, so the common case pays nothing. A failed probe degrades to
/// `None` (assumed-latest). Before the version is known a gated startup entry
/// cannot be decided, so a fallback `bazel info` asks under the ungated ones:
/// the build's server unless such an entry then applies.
fn resolve_rc_version(
    signals: &Arc<cancellation::Signals>,
    requested: Option<String>,
    rc: &bazel::rc::Bazelrc,
) -> anyhow::Result<Option<semver::Version>> {
    if let Some(s) = requested {
        return Ok(bazel::version::parse(&s));
    }
    if rc.has_version_gated_options() {
        return Ok(bazel_version::get(
            signals,
            Some(&rc.ungated_startup_flags()),
        ));
    }
    Ok(None)
}

/// Resolve a mixed list of plain flags and conditional `(flag, constraint)` tuples into
/// the flags kept, each with its index in `items`. Plain flags are always included;
/// conditional flags are included only when [`constraint_matches`] holds for `version`.
fn resolve_flags<'v>(
    items: &[Either<values::StringValue<'v>, (values::StringValue<'v>, values::StringValue<'v>)>],
    version: Option<&semver::Version>,
) -> anyhow::Result<Vec<(usize, String)>> {
    let mut result = Vec::with_capacity(items.len());
    for (at, item) in items.iter().enumerate() {
        match item {
            Either::Left(s) => result.push((at, s.as_str().to_string())),
            Either::Right((flag, constraint)) => {
                if constraint_matches(constraint.as_str(), version)? {
                    result.push((at, flag.as_str().to_string()));
                }
            }
        }
    }
    Ok(result)
}

/// Like [`resolve_flags`], but sources the version itself: `known`, the
/// version an rc was resolved against, else the running Bazel's
/// ([`bazel_version::get`], under the invocation's `startup` flags
/// should it need the server), asked only when at least one conditional
/// `(flag, constraint)` tuple is present, so unconditional flag lists never pay
/// for it. A non-release Bazel reports no version, in which case the
/// constraints resolve against an assumed-latest version (see
/// [`constraint_matches`]).
fn resolve_gated_flags<'v>(
    signals: &Arc<cancellation::Signals>,
    items: &[Either<values::StringValue<'v>, (values::StringValue<'v>, values::StringValue<'v>)>],
    startup: &[String],
    known: Option<&semver::Version>,
) -> anyhow::Result<Vec<(usize, String)>> {
    if !items.iter().any(|f| f.is_right()) {
        return resolve_flags(items, None);
    }
    let version = known
        .cloned()
        .or_else(|| bazel_version::get(signals, Some(startup)));
    resolve_flags(items, version.as_ref())
}

use bazel::rc::constraint_matches;
use bazel::runner::Runner as _;

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<bazel.Bazel>")]
pub struct Bazel<'v> {
    /// The active `Bazelrc` set by `use_rc` (interior-mutable so `use_rc`
    /// can swap it across phases). A per-call `rc=` overrides it. The single
    /// source of both command and startup flags for every Bazel invocation.
    #[allocative(skip)]
    pub active_rc: RefCell<Option<values::Value<'v>>>,
    /// What an invocation needs to refuse to run on flags the task collected but
    /// never claimed: the task's `ctx.args` store, its `args.passthrough()`
    /// bucket names, and its kind for the message. Checking here rather than
    /// only after the task returns is what makes a dropped flag cost
    /// milliseconds instead of a whole build. See [`engine::passthrough`].
    #[allocative(skip)]
    pub claims: ClaimCheck<'v>,
}

/// The inputs to the pre-invocation claim check, carried on [`Bazel`] because
/// that is where the task's calls arrive.
#[derive(Debug)]
pub struct ClaimCheck<'v> {
    pub task_kind: String,
    pub buckets: Vec<String>,
    pub args: values::Value<'v>,
}

impl ClaimCheck<'_> {
    /// Error unless every bucket holding collected flags has been claimed.
    fn require_claimed(&self) -> anyhow::Result<()> {
        crate::engine::passthrough::require_claimed(
            &self.task_kind,
            "run bazel",
            &self.buckets,
            self.args,
        )
    }
}

unsafe impl<'v> Trace<'v> for Bazel<'v> {
    fn trace(&mut self, tracer: &Tracer<'v>) {
        if let Some(v) = self.active_rc.get_mut() {
            v.trace(tracer);
        }
        self.claims.args.trace(tracer);
    }
}

impl<'v> values::AllocValue<'v> for Bazel<'v> {
    fn alloc_value(self, heap: values::Heap<'v>) -> values::Value<'v> {
        heap.alloc_complex(self)
    }
}

impl<'v> values::Freeze for Bazel<'v> {
    type Frozen = FrozenBazel;
    fn freeze(self, freezer: &values::Freezer) -> values::FreezeResult<FrozenBazel> {
        Ok(FrozenBazel {
            active_rc: match self.active_rc.into_inner() {
                Some(v) => Some(v.freeze(freezer)?),
                None => None,
            },
        })
    }
}

/// Every method on `ctx.bazel`: the ones defined here plus the run verbs.
fn all_bazel_methods(registry: &mut MethodsBuilder) {
    bazel_methods(registry);
    run::run_natives(registry);
}

#[starlark_value(type = "bazel.Bazel")]
impl<'v> values::StarlarkValue<'v> for Bazel<'v> {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("bazel_methods", all_bazel_methods);
        Some(RES.methods())
    }
}

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<bazel.Bazel>")]
pub struct FrozenBazel {
    #[allocative(skip)]
    pub active_rc: Option<values::FrozenValue>,
}

starlark_simple_value!(FrozenBazel);

#[starlark_value(type = "bazel.Bazel")]
impl<'v> values::StarlarkValue<'v> for FrozenBazel {
    type Canonical = Bazel<'v>;
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("bazel_methods", all_bazel_methods);
        Some(RES.methods())
    }
}

pub(crate) use bazel::command::stderr_detail;
pub use build::flush_build_events_each;
pub(crate) use output::console_trait;

/// The startup flags for an invocation: sourced from the active `Bazelrc`
/// (set by `use_rc`), or empty when none is active.
fn read_startup_flags<'v>(this: values::Value<'v>) -> anyhow::Result<Vec<String>> {
    Ok(read_active_rc(this)
        .map(|rc| rc.invocation_startup_flags())
        .unwrap_or_default())
}

/// Gate everything that reaches a Bazel server on the passthrough claim
/// contract: a flag the task collected and never claimed would be silently
/// absent from the command line we are about to run, so refuse here rather than
/// after the build.
///
/// That includes the methods that only *talk to* a server rather than build:
/// `shutdown`, `health_check`, `recover_poisoned_sandbox` and
/// `cancel_invocation`. An unclaimed startup option means the active rc names
/// a different server than the user asked for, so talking to or stopping that
/// one is worse than doing nothing. `version`, which asks the active rc's
/// server only when `bazel --version` fails, is held to the same rule, as is
/// every call that runs Bazel.
///
/// A frozen `Bazel` (config-time) carries no task and so nothing to check.
fn require_claimed_flags<'v>(this: values::Value<'v>) -> anyhow::Result<()> {
    match this.downcast_ref::<Bazel>() {
        Some(bazel) => bazel.claims.require_claimed(),
        None => Ok(()),
    }
}

/// The active `Bazelrc` set via `use_rc`, if any.
fn read_active_rc<'v>(this: values::Value<'v>) -> Option<bazel::rc::Bazelrc> {
    let slot = if let Some(b) = this.downcast_ref::<Bazel>() {
        *b.active_rc.borrow()
    } else if let Some(b) = this.downcast_ref::<FrozenBazel>() {
        b.active_rc.map(|v| v.to_value())
    } else {
        None
    };
    slot.and_then(|v| v.downcast_ref::<bazel::rc::Bazelrc>().cloned())
}

/// Resolve the `Bazelrc` in effect for an invocation: a per-call `rc=`
/// overrides the active (`use_rc`) one; `None` means no rc (vanilla passthrough,
/// Bazel reads its own `.bazelrc`).
fn effective_rc<'v>(
    this: values::Value<'v>,
    rc_param: NoneOr<values::Value<'v>>,
) -> Option<bazel::rc::Bazelrc> {
    if let NoneOr::Other(v) = rc_param {
        return v.downcast_ref::<bazel::rc::Bazelrc>().cloned();
    }
    read_active_rc(this)
}

/// What a Bazel call runs with ([`resolve_invocation_flags`]).
struct ResolvedInvocation {
    /// Its command flags.
    flags: Vec<String>,
    /// Its startup flags.
    startup: Vec<String>,
    /// Each option it gets with where it came from, for the history and the
    /// TUI, when asked for: the rc's
    /// ([`bazel::rc::Bazelrc::resolve_with_options`]), then the per-call
    /// `flags =`, each with its `flag_origins` label ([`call_options`]).
    /// Without an rc, the `flags =` alone.
    options: Vec<bazel::rc::RenderedOption>,
    /// Where the call's own `flags =` start in `options`, past the rc's.
    call_from: usize,
    /// Whether no rc was rendered, so Bazel reads rc files the CLI never
    /// sees.
    rc_read_by_bazel: bool,
}

impl ResolvedInvocation {
    /// Leave out the options that are a console's own capture flags, which
    /// the call's `flags =` carried (`console_for`'s `carried`), as the
    /// runtime's own spawn flags are: among the call's options (past the
    /// rc's, `call_from`), the first run of options added by the task equal
    /// to them, in order, where `console_for` found them.
    fn drop_console_flags(&mut self, carried: &[&str]) {
        if carried.is_empty() {
            return;
        }
        let call = &self.options[self.call_from..];
        let run = call.windows(carried.len()).position(|w| {
            w.iter()
                .zip(carried)
                .all(|(o, flag)| o.origin == bazel::rc::Origin::CallFlags && o.option == *flag)
        });
        if let Some(at) = run {
            let start = self.call_from + at;
            self.options.drain(start..start + carried.len());
        }
    }
}

/// Fail unless `labels`, a call's `flag_origins`, is empty or one label per
/// flag of its `count` flags, every one a label `parse_rc` takes; checked
/// before version gates drop any flag, so a gated-out flag's label is held to
/// the same.
fn check_flag_origins(labels: &[String], count: usize) -> anyhow::Result<()> {
    if !labels.is_empty() && labels.len() != count {
        let noun =
            |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        anyhow::bail!(
            "flag_origins has {} for {}; give one per flag",
            noun(labels.len(), "label", "labels"),
            noun(count, "flag", "flags")
        );
    }
    for (at, label) in labels.iter().enumerate() {
        bazel::rc::Origin::from_label(label)
            .map_err(|e| anyhow::anyhow!("flag_origins[{at}]: {e}"))?;
    }
    Ok(())
}

/// `extras`, a call's own `flags =` that apply (each with its index in the
/// call's `flags`), as options, each with the origin its label in `labels`
/// names (`parse_rc`'s labels, checked by [`check_flag_origins`]), added by
/// the task ([`bazel::rc::Origin::CallFlags`]) where `labels` is empty. A
/// two-token option is listed as one option, with the first token's origin,
/// as the rc's options are ([`bazel::rc::listed_pair`]): a long `--flag value`
/// as `--flag=value`, a short `-c opt` as `-c opt`.
fn call_options(
    extras: &[(usize, String)],
    labels: &[String],
) -> anyhow::Result<Vec<bazel::rc::RenderedOption>> {
    let origin = |at: usize| -> anyhow::Result<bazel::rc::Origin> {
        match labels.get(at) {
            None => Ok(bazel::rc::Origin::CallFlags),
            Some(label) => bazel::rc::Origin::from_label(label).map_err(|e| anyhow::anyhow!(e)),
        }
    };
    let mut options = Vec::new();
    let mut extras = extras.iter().peekable();
    while let Some((at, extra)) = extras.next() {
        let mut option = extra.clone();
        if let Some((_, value)) = extras.next_if(|(_, next)| bazel::rc::reads_as_value(extra, next))
        {
            option = bazel::rc::listed_pair(extra, value);
        }
        options.push(bazel::rc::RenderedOption {
            option,
            origin: origin(*at)?,
            requested_by: Vec::new(),
        });
    }
    Ok(options)
}

/// Assemble what `command` runs with: when a `Bazelrc` is in effect, expand
/// it and append the per-call `flags=` as extras (auto
/// `--ignore_all_rc_files`); otherwise the raw `flags=` and no startup flags
/// (Bazel reads its own rc). Given `flag_origins` (the call's labels, one
/// per flag, or an empty list for all added by the task), also each option and where
/// it came from, from the same expansion ([`ResolvedInvocation::options`]).
///
/// Version-gated `flags=` are resolved against the rc's version, else the
/// running Bazel's (see [`resolve_gated_flags`]). Shared by every Bazel
/// subcommand that takes them (`build` / `test` / `query`), so they filter
/// conditional flags identically.
fn resolve_invocation_flags<'v>(
    signals: &Arc<cancellation::Signals>,
    this: values::Value<'v>,
    command: &str,
    rc_param: NoneOr<values::Value<'v>>,
    flags: &[Either<values::StringValue<'v>, (values::StringValue<'v>, values::StringValue<'v>)>],
    flag_origins: Option<&[String]>,
) -> anyhow::Result<ResolvedInvocation> {
    if let Some(labels) = flag_origins {
        check_flag_origins(labels, flags.len())?;
    }
    let rc = effective_rc(this, rc_param);
    let (startup, mut cmd, mut options) = match (&rc, flag_origins) {
        (Some(rc), Some(_)) => rc.resolve_with_options(command)?,
        (Some(rc), None) => {
            let (startup, cmd) = rc.resolve_for_command(command)?;
            (startup, cmd, Vec::new())
        }
        (None, _) => (Vec::new(), Vec::new(), Vec::new()),
    };
    let extras = resolve_gated_flags(
        signals,
        flags,
        &startup,
        rc.as_ref().and_then(|rc| rc.version()),
    )?;
    let call_from = options.len();
    if let Some(labels) = flag_origins {
        options.extend(call_options(&extras, labels)?);
    }
    cmd.extend(extras.into_iter().map(|(_, flag)| flag));
    Ok(ResolvedInvocation {
        flags: cmd,
        startup,
        options,
        call_from,
        rc_read_by_bazel: rc.is_none(),
    })
}

/// The token a spawn is bound to: the one passed as `cancellation =`, else
/// the run's root. With none passed and the root cancelled already (a stop
/// that came before the call), no Bazel starts: the task's exit instead
/// (`Signals::exit_for`), which `invocation.axl` reads as
/// `BazelSpawnCancelled`, rather than a client that builds on, uncancelled,
/// until the CLI exits.
fn cancellation_token(
    signals: &cancellation::Signals,
    token: NoneOr<&cancellation::Token>,
) -> anyhow::Result<tokio_util::sync::CancellationToken> {
    match token.into_option() {
        Some(token) => Ok(token.inner().clone()),
        None if signals.root().is_cancelled() => {
            Err(std::io::Error::other(signals.exit_for()).into())
        }
        None => Ok(signals.root().clone()),
    }
}

/// `flags` with each given the origin its label in `origins` names (see
/// `parse_rc`), checked as a call's are ([`check_flag_origins`]); all left
/// unspecified when `origins` is empty. Refuses a flag with a malformed
/// version condition or an unknown section, naming its origin
/// ([`bazel::rc::Bazelrc::check_caller_flags`]).
fn with_origins(
    mut flags: Vec<bazel::rc::RcOption>,
    origins: &[String],
) -> anyhow::Result<Vec<bazel::rc::RcOption>> {
    check_flag_origins(origins, flags.len())?;
    for (flag, label) in flags.iter_mut().zip(origins) {
        flag.origin = bazel::rc::Origin::from_label(label).map_err(|e| anyhow::anyhow!(e))?;
    }
    bazel::rc::Bazelrc::check_caller_flags(&flags)?;
    Ok(flags)
}

#[starlark_module]
pub(crate) fn bazel_methods(registry: &mut MethodsBuilder) {
    /// The active `Bazelrc` set via `use_rc`, or `None` if none is active.
    /// Lets AXL inspect what build/test/query will run with (flags, startup).
    fn active_rc<'v>(this: values::Value<'v>) -> anyhow::Result<NoneOr<values::Value<'v>>> {
        let slot = if let Some(b) = this.downcast_ref::<Bazel>() {
            *b.active_rc.borrow()
        } else if let Some(b) = this.downcast_ref::<FrozenBazel>() {
            b.active_rc.map(|v| v.to_value())
        } else {
            None
        };
        Ok(match slot {
            Some(v) => NoneOr::Other(v),
            None => NoneOr::None,
        })
    }

    /// Set the `Bazelrc` that subsequent `build` / `test` / `query` on this
    /// context run under (read back with `active_rc`). Callable repeatedly to
    /// swap rcs between phases. A per-call `rc=` on an invocation overrides it;
    /// with neither, Bazel runs vanilla (reads its own `.bazelrc`).
    fn use_rc<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] rc: values::Value<'v>,
    ) -> anyhow::Result<NoneType> {
        if rc.downcast_ref::<bazel::rc::Bazelrc>().is_none() {
            return Err(anyhow::anyhow!(
                "use_rc expects a Bazelrc (from parse_rc / new_rc), got {}",
                rc.get_type()
            ));
        }
        let bazel = this
            .downcast_ref::<Bazel>()
            .ok_or_else(|| anyhow::anyhow!("use_rc: ctx.bazel is frozen"))?;
        bazel.active_rc.replace(Some(rc));
        Ok(NoneType)
    }

    /// Define a Bazel aspect to apply via `ctx.bazel.build(aspects = [...])`
    /// (or `test`).
    ///
    /// The runtime materializes the aspect into `@bazel_tools` — already in the
    /// repo graph — so applying it needs no `--inject_repository` and causes no
    /// analysis-cache churn: the build reuses its warm analysis and layers the
    /// aspect on top. The materialized files live under the Bazel install base
    /// (outside the workspace), so they're invisible to the IDE and VCS.
    ///
    /// # Arguments
    ///
    /// * `implementation` - The `.bzl` source defining the aspect.
    /// * `symbol` - The aspect symbol within `implementation` (the `%name`).
    /// * `parameters` - `{key: value}` passed as `--aspects_parameters`. A value
    ///   that changes per run (e.g. a nonce) mints a fresh `AspectKey`, forcing
    ///   the aspect to re-evaluate without discarding the analysis graph.
    /// * `output_groups` - Output groups to request so the aspect's outputs
    ///   build; each is passed as `--output_groups=+<group>`.
    ///
    /// **Example**
    ///
    /// ```python
    /// hashsum = ctx.bazel.aspect(
    ///     implementation = HASHSUM_BZL,
    ///     symbol = "hashsum",
    ///     parameters = {"nonce": nonce},
    ///     output_groups = ["delivery_hash"],
    /// )
    /// ctx.bazel.build("//my/pkg:target", aspects = [hashsum])
    /// ```
    fn aspect<'v>(
        #[allow(unused_variables)] this: values::Value<'v>,
        #[starlark(require = named)] implementation: String,
        #[starlark(require = named)] symbol: String,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        parameters: UnpackDictEntries<String, String>,
        #[starlark(require = named, default = UnpackList::default())] output_groups: UnpackList<
            String,
        >,
    ) -> anyhow::Result<wrappers::Aspect> {
        Ok(wrappers::Aspect {
            implementation,
            symbol,
            parameters: parameters.entries,
            output_groups: output_groups.items,
        })
    }

    /// Build one or more Bazel targets.
    ///
    /// Returns a `Build` object. The call does not block — use `.wait()` to
    /// wait for the invocation to finish and retrieve its exit status.
    ///
    /// Bazel writes the invocation's trace profile, and its execution and
    /// workspace logs when they are on, into a folder of the task invocation's
    /// history, made when there is one of these to keep; with `build_events`
    /// on, the stream as its sinks get it, redacted, is kept there too. A
    /// `--build_event_binary_file` the flags or `rc` name (a relative one under
    /// the workspace root) is then written as a copy of it. A `--profile` the
    /// flags or `rc` name (a relative one under the workspace root, as Bazel
    /// resolves it) gets a copy once a `wait()` or `try_wait()` sees Bazel
    /// exit; an earlier file there is removed at the spawn, so a cancelled
    /// wait leaves the profile only in the history. Without
    /// an `rc`, with profiling turned off, or with a history that cannot be
    /// written, the profile is left to Bazel; otherwise Bazel writes none into
    /// the output base.
    ///
    /// # Arguments
    ///
    /// * `targets` - One or more Bazel target patterns to build.
    /// * `flags` - Bazel flags. Each element is either a plain `str` that is
    ///   always included, or a `(flag, constraint)` tuple that is included only
    ///   when the rc's Bazel version, else the running Bazel's, satisfies the
    ///   [semver](https://semver.org) constraint. Pre-release versions are
    ///   normalised before matching, so `8.0.0-rc1` is matched by `>=8`. An
    ///   invalid constraint is a hard error.
    /// * `flag_origins` - Where each of `flags` came from, one label per
    ///   flag, as `parse_rc` takes them (`"hook:BazelTrait.rc_flags"`), for
    ///   the TUI's Details tab and the history to name; empty for all added
    ///   by the task (`"call_flags"`).
    /// * `build_events` - Enable the Build Event Protocol stream. Pass `True`
    ///   or a list of `BuildEventSink` values to forward events to remote sinks.
    ///   Every event is held to the smallest `max_event_bytes` of the gRPC
    ///   sinks listed (see `bazel.build_events.grpc`), 4 MiB with none.
    /// * `workspace_events` - Enable the workspace event log by passing a list of
    ///   `bazel.workspace_events.iterator()` handles, each of which receives every
    ///   event; `[]` leaves it off, and `True` is refused for naming no consumer.
    ///   Drain a handle **before** `wait()`, which releases any still-bound
    ///   handle so an undrained one cannot hang the build. The log is kept in
    ///   the task invocation's history, and a
    ///   `--experimental_workspace_rules_log_file` the flags or rc name is
    ///   written as a copy.
    /// * `cancellation` - The `cancellation.Token` the client is bound to;
    ///   `ctx.cancellation.root` unless given. Cancelling it sends the client
    ///   one SIGINT, bazel's graceful cancel. With none given and the root
    ///   cancelled already (the task was stopped), no client starts and the
    ///   call fails as the stop; a cleanup build after a stop passes
    ///   `cancellation = ctx.cancellation.new()`.
    /// * `stdout` - Per-fd config for the child's stdout. Not passed →
    ///   inherit the parent's stdout. `None` → discard (`/dev/null`). A
    ///   `Writable` (e.g. `ctx.std.io.stderr`, `ctx.std.fs.create("out.log")`)
    ///   → redirect the child's stdout into that handle (the fd is duplicated).
    ///   Redirecting it, `stderr` or `stdio` turns off the task's
    ///   `BazelTrait` console for this call: no stages, hooks or added flags.
    /// * `stderr` - Per-fd config for the child's stderr. Same shape as `stdout`.
    /// * `stdio` - Shorthand: set both `stdout` and `stderr` from a single
    ///   `Stdio` bundle (typically `ctx.std.io`). Cannot be combined with
    ///   `stdout`/`stderr`.
    /// * `output` - A `bazel.output.processor(...)`: capture the child's
    ///   stderr, run it through the processor and forward it to this
    ///   process's stderr. An inherited stdout is captured too, to keep it in
    ///   order with stderr: through the processor when it is the same file as
    ///   stderr (a terminal, `2>&1`), forwarded to stdout as it is otherwise,
    ///   except that the colour the capture asked for is stripped from a
    ///   stdout that is not a terminal.
    ///   Cannot be combined with `stderr`/`stdio`. Its `flags` are appended
    ///   after the call's. Read the results from the returned build's
    ///   `output_*` attributes and methods.
    /// * `directory` - Working directory for the Bazel invocation; selects
    ///   the workspace / server (used for git-worktree execution).
    /// * `announce_version` - Print an `INFO: Bazel <version>` line before
    ///   spawning. Resolved from the `--announce-bazel-version` task flag.
    /// * `announce_command` - Print an `INFO: Spawning: <command>` line (the
    ///   exact bazel command line) before spawning. Resolved from the
    ///   `--announce-bazel-command` task flag.
    /// * `keep_action_logs` - Keep actions' stdout and stderr in the task
    ///   invocation's history (`bazel/<n>/actions/`, listed in
    ///   `bazel/<n>/actions.json`): `none` (the default), `failed`, or `all`, for which the
    ///   build has Bazel report every action, as `publish_all_actions` does.
    ///   Hard-linked from where Bazel wrote them, else copied.
    /// * `publish_all_actions` - Run the build with
    ///   `--build_event_publish_all_actions` when it has a build event stream,
    ///   so Bazel reports every action to this task's own readers
    ///   (`build_events` iterators, the history).
    ///   Unless the caller's flags or rc ask for every action too, the gRPC
    ///   and file sinks in `build_events`, and a `--build_event_binary_file`
    ///   the flags or `rc` name, get the stream as it would be without the
    ///   flag: no successful action's event, and no announcement of one.
    ///   Without an rc the CLI renders (`rc`, or the task's), or for a
    ///   `--bes_backend` or `--build_event_json_file` Bazel serves itself,
    ///   nothing is trimmed.
    /// * `keep_test_logs` - Keep test logs in the history (`bazel/<n>/testlogs/`,
    ///   listed in `bazel/<n>/testlogs.json`): `none` (the default), `failed`, `executed`
    ///   (attempts this build ran, not cached) or `all`. Hard-linked from where
    ///   Bazel wrote them, else copied.
    /// * `execution_log` - Enable Bazel execution log collection by passing a list of
    ///   consumers: sinks such as `execution_log.compact_file(path = "out.binpb.zst")`
    ///   or `execution_log.file(path = ...)`, and `execution_log.iterator(kinds = [...])`
    ///   handles to iterate entries in-process. Every consumer receives every entry —
    ///   the producer blocks for each rather than dropping — so a handle must be
    ///   drained **before** `wait()`, which releases any still-bound handle so an
    ///   undrained one cannot hang the build. `[]` writes the log with no consumer;
    ///   `[execution_log.record()]` only records it in the task invocation's
    ///   history, which is skipped where recording cannot be done (see `record`).
    ///   Beside the caller's own binary or JSON log (`--execution_log_binary_file`,
    ///   `--execution_log_json_file`), which Bazel will not write with a compact
    ///   one, a list of only iterators (and `record()`) writes none: each
    ///   iterator ends with no entries, a task's own with a warning.
    ///
    /// **Examples**
    ///
    /// ```python
    /// build = ctx.bazel.build("//my/pkg:target", flags = ["--config=release"])
    /// status = build.wait()
    /// ```
    ///
    /// ```python
    /// build = ctx.bazel.build(
    ///     "//my/pkg:target",
    ///     flags = [
    ///         "--config=release",
    ///         ("--notmp_sandbox", ">=8"),
    ///         ("--some_legacy_flag", "<7"),
    ///     ],
    ///     stdout = None,                              # discard child stdout
    ///     stderr = ctx.std.fs.create("bazel.err"),    # redirect stderr to a file
    /// )
    /// status = build.wait()
    /// ```
    fn build<'v>(
        this: values::Value<'v>,
        #[starlark(args)] targets: UnpackTuple<values::StringValue>,
        #[starlark(require = named, default = Either::Left(false))] build_events: Either<
            bool,
            UnpackList<Either<build::BuildEventSink, build::BuildEventIter>>,
        >,
        #[starlark(require = named, default = Either::Left(false))] workspace_events: Either<
            bool,
            UnpackList<iter::WorkspaceEventIter>,
        >,
        #[starlark(require = named, default = Either::Left(false))] execution_log: Either<
            bool,
            UnpackList<Either<ExecLogSink, iter::ExecLogIter>>,
        >,
        #[starlark(require = named, default = UnpackList::default())] flags: UnpackList<
            Either<values::StringValue<'v>, (values::StringValue<'v>, values::StringValue<'v>)>,
        >,
        #[starlark(require = named, default = UnpackList::default())] flag_origins: UnpackList<
            String,
        >,
        #[starlark(require = named, default = NoneOr::None)] rc: NoneOr<values::Value<'v>>,
        #[starlark(require = named)] stdout: Option<NoneOr<Writable>>,
        #[starlark(require = named)] stderr: Option<NoneOr<Writable>>,
        #[starlark(require = named, default = NoneOr::None)] stdio: NoneOr<StdStdio>,
        #[starlark(require = named, default = NoneOr::None)] output: NoneOr<
            output::OutputProcessor,
        >,
        #[starlark(require = named, default = NoneOr::None)] directory: NoneOr<String>,
        #[starlark(require = named, default = false)] announce_version: bool,
        #[starlark(require = named, default = false)] announce_command: bool,
        #[starlark(require = named, default = UnpackList::default())] aspects: UnpackList<
            wrappers::Aspect,
        >,
        #[starlark(require = named, default = NoneOr::None)] cancellation: NoneOr<
            &'v cancellation::Token,
        >,
        #[starlark(require = named, default = "none")] keep_action_logs: &str,
        #[starlark(require = named, default = "none")] keep_test_logs: &str,
        #[starlark(require = named, default = false)] publish_all_actions: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<build::Build> {
        let keep_logs = keep_logs(keep_action_logs, keep_test_logs)?;
        require_claimed_flags(this)?;
        let build_events = partition_build_events(build_events);
        let execution_log = partition_execution_log(execution_log)?;
        let workspace_events = partition_workspace_events(workspace_events)?;
        let signals = Env::from_eval(eval)?.signals.clone();
        // The token the client is bound to, resolved first: its probes are
        // bound to it too.
        let token = cancellation_token(&signals, cancellation)?;
        let mut invocation = resolve_invocation_flags(
            &signals,
            this,
            "build",
            rc,
            &flags.items,
            Some(&flag_origins.items),
        )?;
        let (mut resolved_flags, resolved_startup_flags) = (
            std::mem::take(&mut invocation.flags),
            std::mem::take(&mut invocation.startup),
        );
        resolved_flags.extend(wrappers::materialize_aspects(
            &signals,
            &token,
            &aspects.items,
            &resolved_startup_flags,
        )?);
        let stdout_inherited = stdout.is_none() && stdio.is_none();
        let directory = directory.into_option();
        let (mut console, carried) = console_for(
            output.into_option().map(|p| p.config().clone()),
            stderr.is_none() && stdio.is_none(),
            stdout_inherited,
            &mut resolved_flags,
            "build",
            eval,
        )?;
        // Bazel's own relative paths are the workspace's it runs in.
        if let (Some(c), Some(root)) = (console.as_mut(), build::workspace_of(directory.as_deref()))
        {
            c.link_from(root);
        }
        invocation.drop_console_flags(&carried);
        let env = Env::from_eval(eval)?;
        let (stdout, stderr) = resolve_stdio(stdio, stdout, stderr, console.is_some())?;
        let build = build::Build::spawn(
            "build",
            targets.items.iter().map(|f| f.as_str().to_string()),
            build_events,
            execution_log,
            workspace_events,
            resolved_flags,
            resolved_startup_flags,
            crate::engine::option_origins::OptionOrigins::new(
                &invocation.options,
                invocation.rc_read_by_bazel,
                &env.history.secret_values(),
            ),
            stdout,
            stderr,
            console,
            stdout_inherited,
            directory,
            build::AnnounceSpawn {
                version: announce_version,
                command: announce_command,
            },
            env.signals.clone(),
            &env.telemetry,
            &token,
            env.rt.clone(),
            &env.history,
            keep_logs,
            publish_all_actions,
        )?;
        Ok(build)
    }

    /// Build and test one or more Bazel targets.
    ///
    /// Returns a `Build` object. The call does not block — use `.wait()` to
    /// wait for the invocation to finish and retrieve its exit status.
    ///
    /// Bazel writes the invocation's trace profile, and its execution and
    /// workspace logs when they are on, into a folder of the task invocation's
    /// history, made when there is one of these to keep; with `build_events`
    /// on, the stream as its sinks get it, redacted, is kept there too. A
    /// `--build_event_binary_file` the flags or `rc` name (a relative one under
    /// the workspace root) is then written as a copy of it. A `--profile` the
    /// flags or `rc` name (a relative one under the workspace root, as Bazel
    /// resolves it) gets a copy once a `wait()` or `try_wait()` sees Bazel
    /// exit; an earlier file there is removed at the spawn, so a cancelled
    /// wait leaves the profile only in the history. Without
    /// an `rc`, with profiling turned off, or with a history that cannot be
    /// written, the profile is left to Bazel; otherwise Bazel writes none into
    /// the output base.
    ///
    /// # Arguments
    ///
    /// * `targets` - One or more Bazel target patterns to test.
    /// * `flags` - Bazel flags. Each element is either a plain `str` that is
    ///   always included, or a `(flag, constraint)` tuple that is included only
    ///   when the rc's Bazel version, else the running Bazel's, satisfies the
    ///   [semver](https://semver.org) constraint. Pre-release versions are
    ///   normalised before matching, so `8.0.0-rc1` is matched by `>=8`. An
    ///   invalid constraint is a hard error.
    /// * `flag_origins` - Where each of `flags` came from, one label per
    ///   flag, as `parse_rc` takes them (`"hook:BazelTrait.rc_flags"`), for
    ///   the TUI's Details tab and the history to name; empty for all added
    ///   by the task (`"call_flags"`).
    /// * `build_events` - Enable the Build Event Protocol stream. Pass `True`
    ///   or a list of `BuildEventSink` values to forward events to remote sinks.
    ///   Every event is held to the smallest `max_event_bytes` of the gRPC
    ///   sinks listed (see `bazel.build_events.grpc`), 4 MiB with none.
    /// * `workspace_events` - Enable the workspace event log by passing a list of
    ///   `bazel.workspace_events.iterator()` handles, each of which receives every
    ///   event; `[]` leaves it off, and `True` is refused for naming no consumer.
    ///   Drain a handle **before** `wait()`, which releases any still-bound
    ///   handle so an undrained one cannot hang the build. The log is kept in
    ///   the task invocation's history, and a
    ///   `--experimental_workspace_rules_log_file` the flags or rc name is
    ///   written as a copy.
    /// * `cancellation` - The `cancellation.Token` the client is bound to;
    ///   `ctx.cancellation.root` unless given. Cancelling it sends the client
    ///   one SIGINT, bazel's graceful cancel. With none given and the root
    ///   cancelled already (the task was stopped), no client starts and the
    ///   call fails as the stop; a cleanup build after a stop passes
    ///   `cancellation = ctx.cancellation.new()`.
    /// * `stdout` - Per-fd config for the child's stdout. Not passed →
    ///   inherit the parent's stdout. `None` → discard (`/dev/null`). A
    ///   `Writable` (e.g. `ctx.std.io.stderr`, `ctx.std.fs.create("out.log")`)
    ///   → redirect the child's stdout into that handle (the fd is duplicated).
    ///   Redirecting it, `stderr` or `stdio` turns off the task's
    ///   `BazelTrait` console for this call: no stages, hooks or added flags.
    /// * `stderr` - Per-fd config for the child's stderr. Same shape as `stdout`.
    /// * `stdio` - Shorthand: set both `stdout` and `stderr` from a single
    ///   `Stdio` bundle (typically `ctx.std.io`). Cannot be combined with
    ///   `stdout`/`stderr`.
    /// * `output` - A `bazel.output.processor(...)`: capture the child's
    ///   stderr, run it through the processor and forward it to this
    ///   process's stderr. An inherited stdout is captured too, to keep it in
    ///   order with stderr: through the processor when it is the same file as
    ///   stderr (a terminal, `2>&1`), forwarded to stdout as it is otherwise,
    ///   except that the colour the capture asked for is stripped from a
    ///   stdout that is not a terminal.
    ///   Cannot be combined with `stderr`/`stdio`. Its `flags` are appended
    ///   after the call's. Read the results from the returned build's
    ///   `output_*` attributes and methods.
    /// * `directory` - Working directory for the Bazel invocation; selects
    ///   the workspace / server (used for git-worktree execution).
    /// * `announce_version` - Print an `INFO: Bazel <version>` line before
    ///   spawning. Resolved from the `--announce-bazel-version` task flag.
    /// * `announce_command` - Print an `INFO: Spawning: <command>` line (the
    ///   exact bazel command line) before spawning. Resolved from the
    ///   `--announce-bazel-command` task flag.
    /// * `keep_action_logs` - Keep actions' stdout and stderr in the task
    ///   invocation's history (`bazel/<n>/actions/`, listed in
    ///   `bazel/<n>/actions.json`): `none` (the default), `failed`, or `all`, for which the
    ///   build has Bazel report every action, as `publish_all_actions` does.
    ///   Hard-linked from where Bazel wrote them, else copied.
    /// * `publish_all_actions` - Run the build with
    ///   `--build_event_publish_all_actions` when it has a build event stream,
    ///   so Bazel reports every action to this task's own readers
    ///   (`build_events` iterators, the history).
    ///   Unless the caller's flags or rc ask for every action too, the gRPC
    ///   and file sinks in `build_events`, and a `--build_event_binary_file`
    ///   the flags or `rc` name, get the stream as it would be without the
    ///   flag: no successful action's event, and no announcement of one.
    ///   Without an rc the CLI renders (`rc`, or the task's), or for a
    ///   `--bes_backend` or `--build_event_json_file` Bazel serves itself,
    ///   nothing is trimmed.
    /// * `keep_test_logs` - Keep test logs in the history (`bazel/<n>/testlogs/`,
    ///   listed in `bazel/<n>/testlogs.json`): `none` (the default), `failed`, `executed`
    ///   (attempts this build ran, not cached) or `all`. Hard-linked from where
    ///   Bazel wrote them, else copied.
    /// * `execution_log` - Enable Bazel execution log collection by passing a list of
    ///   consumers: sinks such as `execution_log.compact_file(path = "out.binpb.zst")`
    ///   or `execution_log.file(path = ...)`, and `execution_log.iterator(kinds = [...])`
    ///   handles to iterate entries in-process. Every consumer receives every entry —
    ///   the producer blocks for each rather than dropping — so a handle must be
    ///   drained **before** `wait()`, which releases any still-bound handle so an
    ///   undrained one cannot hang the build. `[]` writes the log with no consumer;
    ///   `[execution_log.record()]` only records it in the task invocation's
    ///   history, which is skipped where recording cannot be done (see `record`).
    ///   Beside the caller's own binary or JSON log (`--execution_log_binary_file`,
    ///   `--execution_log_json_file`), which Bazel will not write with a compact
    ///   one, a list of only iterators (and `record()`) writes none: each
    ///   iterator ends with no entries, a task's own with a warning.
    ///
    /// **Examples**
    ///
    /// ```python
    /// test = ctx.bazel.test("//my/pkg:test", flags = ["--test_output=errors"])
    /// status = test.wait()
    /// ```
    ///
    /// ```python
    /// test = ctx.bazel.test(
    ///     "//my/pkg:test",
    ///     flags = [
    ///         "--test_output=errors",
    ///         ("--notmp_sandbox", ">=8"),
    ///         ("--some_legacy_flag", "<7"),
    ///     ],
    /// )
    /// status = test.wait()
    /// ```
    fn test<'v>(
        this: values::Value<'v>,
        #[starlark(args)] targets: UnpackTuple<values::StringValue>,
        #[starlark(require = named, default = Either::Left(false))] build_events: Either<
            bool,
            UnpackList<Either<build::BuildEventSink, build::BuildEventIter>>,
        >,
        #[starlark(require = named, default = Either::Left(false))] workspace_events: Either<
            bool,
            UnpackList<iter::WorkspaceEventIter>,
        >,
        #[starlark(require = named, default = Either::Left(false))] execution_log: Either<
            bool,
            UnpackList<Either<ExecLogSink, iter::ExecLogIter>>,
        >,
        #[starlark(require = named, default = UnpackList::default())] flags: UnpackList<
            Either<values::StringValue<'v>, (values::StringValue<'v>, values::StringValue<'v>)>,
        >,
        #[starlark(require = named, default = UnpackList::default())] flag_origins: UnpackList<
            String,
        >,
        #[starlark(require = named, default = NoneOr::None)] rc: NoneOr<values::Value<'v>>,
        #[starlark(require = named)] stdout: Option<NoneOr<Writable>>,
        #[starlark(require = named)] stderr: Option<NoneOr<Writable>>,
        #[starlark(require = named, default = NoneOr::None)] stdio: NoneOr<StdStdio>,
        #[starlark(require = named, default = NoneOr::None)] output: NoneOr<
            output::OutputProcessor,
        >,
        #[starlark(require = named, default = NoneOr::None)] directory: NoneOr<String>,
        #[starlark(require = named, default = false)] announce_version: bool,
        #[starlark(require = named, default = false)] announce_command: bool,
        #[starlark(require = named, default = UnpackList::default())] aspects: UnpackList<
            wrappers::Aspect,
        >,
        #[starlark(require = named, default = NoneOr::None)] cancellation: NoneOr<
            &'v cancellation::Token,
        >,
        #[starlark(require = named, default = "none")] keep_action_logs: &str,
        #[starlark(require = named, default = "none")] keep_test_logs: &str,
        #[starlark(require = named, default = false)] publish_all_actions: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<build::Build> {
        let keep_logs = keep_logs(keep_action_logs, keep_test_logs)?;
        require_claimed_flags(this)?;
        let build_events = partition_build_events(build_events);
        let execution_log = partition_execution_log(execution_log)?;
        let workspace_events = partition_workspace_events(workspace_events)?;
        let signals = Env::from_eval(eval)?.signals.clone();
        // The token the client is bound to, resolved first: its probes are
        // bound to it too.
        let token = cancellation_token(&signals, cancellation)?;
        let mut invocation = resolve_invocation_flags(
            &signals,
            this,
            "test",
            rc,
            &flags.items,
            Some(&flag_origins.items),
        )?;
        let (mut resolved_flags, resolved_startup_flags) = (
            std::mem::take(&mut invocation.flags),
            std::mem::take(&mut invocation.startup),
        );
        resolved_flags.extend(wrappers::materialize_aspects(
            &signals,
            &token,
            &aspects.items,
            &resolved_startup_flags,
        )?);
        let stdout_inherited = stdout.is_none() && stdio.is_none();
        let directory = directory.into_option();
        let (mut console, carried) = console_for(
            output.into_option().map(|p| p.config().clone()),
            stderr.is_none() && stdio.is_none(),
            stdout_inherited,
            &mut resolved_flags,
            "test",
            eval,
        )?;
        // Bazel's own relative paths are the workspace's it runs in.
        if let (Some(c), Some(root)) = (console.as_mut(), build::workspace_of(directory.as_deref()))
        {
            c.link_from(root);
        }
        invocation.drop_console_flags(&carried);
        let env = Env::from_eval(eval)?;
        let (stdout, stderr) = resolve_stdio(stdio, stdout, stderr, console.is_some())?;
        let test = build::Build::spawn(
            "test",
            targets.items.iter().map(|f| f.as_str().to_string()),
            build_events,
            execution_log,
            workspace_events,
            resolved_flags,
            resolved_startup_flags,
            crate::engine::option_origins::OptionOrigins::new(
                &invocation.options,
                invocation.rc_read_by_bazel,
                &env.history.secret_values(),
            ),
            stdout,
            stderr,
            console,
            stdout_inherited,
            directory,
            build::AnnounceSpawn {
                version: announce_version,
                command: announce_command,
            },
            env.signals.clone(),
            &env.telemetry,
            &token,
            env.rt.clone(),
            &env.history,
            keep_logs,
            publish_all_actions,
        )?;
        Ok(test)
    }

    /// Run `bazel query <expr>` and return the matching targets as an iterable
    /// `Query` (supports `len()`, indexing, and `for t in result`).
    ///
    /// Blocking. Fails with Bazel's own stderr if the query exits non-zero (bad
    /// expression, BUILD error, …) rather than returning an empty set.
    ///
    /// # Arguments
    /// * `expr` - The query expression (e.g. `"deps(//foo)"`, `"kind(cc_*, //...)"`).
    /// * `rc` - `Bazelrc` to resolve under; falls back to the active one
    ///   (`use_rc`). With an rc in effect the query self-expands for the
    ///   `query` command (carrying `--ignore_all_rc_files`) so it resolves
    ///   external repos the same way the build does. Without one, Bazel reads
    ///   its own `.bazelrc`.
    /// * `flags` - Per-call command extras appended after the rc expansion.
    ///   Same `str | (str, version-constraint)` shape as `build` / `test`.
    /// * `directory` - Working directory for the query; selects the
    ///   workspace / server. Used for git-worktree-scoped discovery.
    /// * `announce_version` / `announce_command` - Mirror the build/test
    ///   spawn disclosure.
    ///
    /// **Example**
    ///
    /// ```python
    /// for t in ctx.bazel.query("deps(//myapp:main)", rc = rc):
    ///     print(t.name)
    /// ```
    fn query<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] expr: String,
        #[starlark(require = named, default = NoneOr::None)] rc: NoneOr<values::Value<'v>>,
        #[starlark(require = named, default = UnpackList::default())] flags: UnpackList<
            Either<values::StringValue<'v>, (values::StringValue<'v>, values::StringValue<'v>)>,
        >,
        #[starlark(require = named, default = NoneOr::None)] directory: NoneOr<String>,
        #[starlark(require = named, default = false)] announce_version: bool,
        #[starlark(require = named, default = false)] announce_command: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<query::Query> {
        require_claimed_flags(this)?;
        let ResolvedInvocation {
            flags: command_flags,
            startup,
            ..
        } = resolve_invocation_flags(
            &Env::from_eval(eval)?.signals,
            this,
            "query",
            rc,
            &flags.items,
            None,
        )?;
        query::run(
            &Env::from_eval(eval)?.signals,
            &expr,
            &startup,
            &command_flags,
            directory.into_option(),
            build::AnnounceSpawn {
                version: announce_version,
                command: announce_command,
            },
        )
    }

    /// Run `bazel info` and return its key/value pairs as a dict.
    ///
    /// Blocks until the command completes. Raises an error carrying Bazel's own
    /// stderr if it exits non-zero.
    ///
    /// Runs under the active `Bazelrc` (`use_rc`) or the per-call `rc=`,
    /// replaying both its startup flags and its `info`-applicable command flags
    /// exactly like `build` / `query`. Those startup flags carry
    /// `--ignore_all_rc_files`, so the command flags are what put the rc's
    /// options back — without them this would resolve flag-sensitive keys like
    /// `output_path` under different flags than the build it describes.
    ///
    /// # Arguments
    /// * `keys`: `info` keys to request (default: all). Narrowing to the keys
    ///   actually needed keeps an unknown-key error from a Bazel version that
    ///   dropped some unrelated key out of the picture. The result is keyed
    ///   identically however many keys are requested.
    /// * `rc`: bazelrc to resolve flags from; overrides the active one.
    /// * `directory`: working directory to run `bazel info` in; selects the
    ///   workspace / server (default: the parent process cwd).
    ///
    /// **Examples**
    ///
    /// ```python
    /// def _show_info_impl(ctx):
    ///     info = ctx.bazel.info()
    ///     print(info["output_base"])
    ///     print(info["execution_root"])
    ///     only = ctx.bazel.info(keys = ["output_path"])
    /// ```
    fn info<'v>(
        this: values::Value<'v>,
        #[starlark(require = named, default = UnpackList::default())] keys: UnpackList<
            values::StringValue<'v>,
        >,
        #[starlark(require = named, default = NoneOr::None)] rc: NoneOr<values::Value<'v>>,
        #[starlark(require = named, default = NoneOr::None)] directory: NoneOr<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<SmallMap<String, String>> {
        require_claimed_flags(this)?;
        let (startup_flags, command_flags) = match effective_rc(this, rc) {
            Some(rc) => rc.resolve_for_command("info")?,
            None => (read_startup_flags(this)?, Vec::new()),
        };
        // `info` reads the `build` section, so it is handed the requests a
        // build is, which Bazel would reject or misread.
        let (command_flags, _) = bazel::cli_request::take(command_flags);

        let requested: Vec<&str> = keys.items.iter().map(|k| k.as_str()).collect();

        let mut cmd = runner::DefaultRunner(&Env::from_eval(eval)?.signals).command();
        cmd.args(&startup_flags);
        cmd.arg("info");
        cmd.args(&command_flags);
        cmd.args(&requested);
        if let Some(dir) = directory.into_option() {
            cmd.current_dir(dir);
        }
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        cmd.stdin(Stdio::null());
        // Bound to the root, so a cancel reaches this `bazel info` even
        // while the daemon is busy, and the wait is a safe point.
        let output = children::spawn_bazel(&mut cmd, &Env::from_eval(eval)?.signals)
            .map_err(|e| anyhow::anyhow!("failed to spawn bazel: {}", e))?
            .wait_with_output()
            // Context, not a string: a wait that was cancelled has to reach
            // `TaskExit::from_anyhow` intact.
            .map_err(|e| anyhow::Error::new(e).context("failed to wait on bazel"))?;

        if !output.status.success() {
            let detail = stderr_detail(&String::from_utf8_lossy(&output.stderr));
            anyhow::bail!(
                "bazel info failed with exit code {:?}{detail}",
                output.status.code()
            );
        }

        Ok(
            bazel::server::info::parse_output(&String::from_utf8_lossy(&output.stdout), &requested)
                .into_iter()
                .collect(),
        )
    }

    /// Shut down the Bazel server for the rc set by `use_rc` (`bazel shutdown`),
    /// returning the exit code. Best-effort: a missing or already-stopped server
    /// is not an error, so callers can run this before mutating the output base
    /// (e.g. wiping it) without first checking whether a server is live.
    ///
    /// Goes through the same launcher resolution as `build` / `info` /
    /// `health_check` (honors `BAZEL_REAL` and the `tools/bazel` wrapper via
    /// `bazel_command`, sets `ASPECT_CLI_RUNNING`) and replays that rc's
    /// startup flags (`--output_base`, …), so it targets exactly the
    /// server those calls started — not whatever a bare `bazel` on PATH would.
    ///
    /// **Examples**
    ///
    /// ```python
    /// def _impl(ctx):
    ///     ctx.bazel.health_check()   # may start a server in the runner output base
    ///     ctx.bazel.shutdown()       # stop it before wiping that output base
    /// ```
    fn shutdown<'v>(
        this: values::Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<i32> {
        require_claimed_flags(this)?;
        let startup_flags = read_startup_flags(this)?;

        let mut cmd = runner::DefaultRunner(&Env::from_eval(eval)?.signals).command();
        cmd.args(&startup_flags);
        cmd.arg("shutdown");
        cmd.stdin(Stdio::null());
        let status = children::spawn_bazel(&mut cmd, &Env::from_eval(eval)?.signals)
            .map_err(|e| anyhow::anyhow!("failed to spawn bazel: {}", e))?
            .wait()
            .map_err(|e| anyhow::Error::new(e).context("failed to wait on bazel"))?;
        Ok(status.code().unwrap_or(-1))
    }

    /// The Bazel release version as a `str` (e.g. `"7.4.1"`), or `None` for a
    /// non-release build (`development version` / `no_version`) or when the
    /// probe fails.
    ///
    /// Asked once per process via `bazel --version`, which the client answers
    /// without a server, and memoized, so repeated calls — and other callers
    /// that need the version — share a single probe rather than each shelling
    /// out to Bazel. Where a `tools/bazel` wrapper that adds startup flags
    /// fails `--version`, the server is asked with `bazel info` under the
    /// active rc's startup flags; without an active rc the version is `None`
    /// until a caller that knows them asks.
    ///
    /// By default the pre-release suffix is dropped (`8.0.0-rc2` → `"8.0.0"`),
    /// which is what version-gating wants — a release candidate should match the
    /// same constraints its release will. Pass `strip = False` for the full
    /// version, a release candidate's suffix normalized (Bazel's `8.0.0rc2` →
    /// `"8.0.0-rc2"`), when you need to distinguish an rc.
    ///
    /// **Examples**
    ///
    /// ```python
    /// def _impl(ctx):
    ///     v = ctx.bazel.version()             # "8.0.0"  (rc suffix dropped)
    ///     exact = ctx.bazel.version(strip = False)  # "8.0.0-rc2"
    ///     if v == None:
    ///         print("non-release or unknown Bazel")
    /// ```
    fn version<'v>(
        this: values::Value<'v>,
        #[starlark(require = named, default = true)] strip: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneOr<String>> {
        require_claimed_flags(this)?;
        let startup = read_active_rc(this).map(|rc| rc.invocation_startup_flags());
        Ok(
            match bazel_version::get(&Env::from_eval(eval)?.signals, startup.as_deref()) {
                Some(v) if strip => NoneOr::Other(format!("{}.{}.{}", v.major, v.minor, v.patch)),
                Some(v) => NoneOr::Other(v.to_string()),
                None => NoneOr::None,
            },
        )
    }

    /// Probe the Bazel server to determine whether it is responsive.
    ///
    /// Runs `bazel --noblock_for_lock info server_pid`. When another bazel
    /// client holds the output base lock, waits for it to finish, then
    /// SIGINTs and finally SIGKILLs it. When the server itself is wedged,
    /// kills the server and re-checks.
    ///
    /// Each recovery step is reported as one line of text. Pass `log`, a
    /// callable taking that line, to render it yourself, for example
    /// indented under a heading; without it the line prints to stderr as is.
    /// An error raised by `log` fails the call once the check completes.
    ///
    /// Returns a `HealthCheckResult` with `.outcome` (`"healthy"`,
    /// `"unhealthy"`, or `"inconclusive"`), `.message`, and `.exit_code`
    /// attributes.
    ///
    /// **Examples**
    ///
    /// ```python
    /// def _indented(line):
    ///     print("\t" + line)
    ///
    /// def _health_probe_impl(ctx):
    ///     result = ctx.bazel.health_check(log = _indented)
    ///     if result.outcome == "unhealthy":
    ///         ctx.std.process.exit(1, "Bazel server is unhealthy: " + result.message)
    /// ```
    ///
    /// An unhealthy server is an expected refusal, so the example ends the
    /// task with the message and no traceback; `fail()` is for bugs.
    fn health_check<'v>(
        this: values::Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] log: NoneOr<values::Value<'v>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<wrappers::HealthCheckResult> {
        require_claimed_flags(this)?;
        let startup_flags = read_startup_flags(this)?;
        let signals = Env::from_eval(eval)?.signals.clone();
        let Some(log) = log.into_option() else {
            return Ok(wrappers::health_check(
                &signals,
                &startup_flags,
                &mut |line| crate::errln!("{line}"),
            ));
        };
        let mut log_error = None;
        let result = wrappers::health_check(&signals, &startup_flags, &mut |line| {
            if log_error.is_some() {
                return;
            }
            let line = eval.heap().alloc(line);
            if let Err(e) = eval.eval_function(log, &[line], &[]) {
                log_error = Some(e);
            }
        });
        match log_error {
            Some(e) => Err(e.into_anyhow()),
            None => Ok(result),
        }
    }

    /// Detect and best-effort repair runner-poisoning sandbox state
    /// described by bazelbuild/bazel#23880.
    ///
    /// Inspects `<output_base>/sandbox/` for entries outside Bazel's
    /// `SANDBOX_BASE_PERSISTENT_DIRS` whitelist
    /// (`{.DS_Store, sandbox_stash, sandbox_stash_temp, _moved_trash_dir}`).
    /// Anything else present after a bazel command exited is the
    /// poisoning signature: Bazel's own `afterCommand` cleanup left
    /// state behind because its spawn-runner registry didn't include
    /// the strategy that owned that subtree (see `LinuxSandboxedStrategy.
    /// create` IOException path; fixed upstream by `abe8d6090` in 9.0+).
    ///
    /// When poisoning is detected, every offending entry is
    /// `rm -rf`'d. The result distinguishes three cases:
    ///
    /// - `"clean"`: nothing to remove. Either the sandbox dir didn't
    ///   exist or contained only whitelisted entries.
    /// - `"repaired"`: at least one non-whitelisted entry was found
    ///   and all of them were successfully removed. The runner is
    ///   safe to keep serving jobs.
    /// - `"still_poisoned"`: at least one entry survived the removal
    ///   attempt (e.g. EPERM on the underlying filesystem). The runner
    ///   will keep crashing every bazel command on the same output
    ///   base — the caller should mark it unhealthy.
    ///
    /// Reads the last `--output_base` (`=<path>` or a separate value) from
    /// the active rc's startup flags, as Bazel takes it. When
    /// `--output_base` is not present (e.g. local dev), returns `"clean"`
    /// — there's no way to know which output_base to inspect, and the
    /// failure mode is a Workflows-runner-only concern in practice.
    ///
    /// Safe to call only AFTER the most recent bazel client invocation
    /// has fully exited — a live `bazel build/test` against the same
    /// output_base would race the removal.
    ///
    /// **Examples**
    ///
    /// ```python
    /// def _post_bazel_hook(ctx, exit_code):
    ///     if exit_code == 0:
    ///         return
    ///     r = ctx.bazel.recover_poisoned_sandbox()
    ///     if r.outcome == "repaired":
    ///         print("Recovered from bazel#23880 poisoning: " + ", ".join(r.removed))
    ///     elif r.outcome == "still_poisoned":
    ///         signal_instance_unhealthy()
    /// ```
    fn recover_poisoned_sandbox<'v>(
        this: values::Value<'v>,
    ) -> anyhow::Result<wrappers::SandboxRecoveryResult> {
        require_claimed_flags(this)?;
        let startup_flags = read_startup_flags(this)?;
        let Some(output_base) = bazel::server::sandbox::output_base_from_flags(&startup_flags)
        else {
            return Ok(wrappers::SandboxRecoveryResult::skipped());
        };
        let outcome = bazel::server::sandbox::recover(&output_base);
        Ok(wrappers::SandboxRecoveryResult::from_outcome(outcome))
    }

    /// Parse `.bazelrc` files rooted at `root` and return a `Bazelrc`.
    ///
    /// # Arguments
    /// * `root` - Bazel workspace root directory. Defaults to
    ///   `env.bazel_root_dir` — the deepest `MODULE.bazel` / `WORKSPACE`
    ///   ancestor of `cwd`. Pass an explicit `root` only to read a
    ///   bazelrc outside the surrounding workspace; passing the Aspect
    ///   root here in a sub-workspace layout would read the outer
    ///   `.bazelrc` and leak the parent project's flags.
    /// * `startup_flags` - Startup flags (e.g. `["--bazelrc=/path/to/extra.bazelrc"]`).
    /// * `flags` - Command flags to inject as synthetic rc entries: a `str`, a
    ///   `(flag, version_condition)` tuple, or `(flag, version_condition, command)`
    ///   naming the section (`"build"` for an option only build-like commands
    ///   accept; default `always`, which every command reads; `startup` for a
    ///   startup option). A condition that is not a semver constraint, or a
    ///   section that is not a Bazel command, `always`, `common` or `startup`,
    ///   fails, naming the flag's origin.
    /// * `skip_config_if_missing` - `--config` names the expansion drops where
    ///   the command reads no section defining them, wherever requested.
    ///   `check_configs` ignores it.
    /// * `skip_other_command_configs` - Drop a config some section defines
    ///   but no section the expanding command reads, unless the request chain
    ///   starts in that command's own section (`query --config=…`, or a flag
    ///   scoped to it), which stays strict as in Bazel: what a task's sidecar
    ///   commands need. `check_configs` ignores it.
    /// * `flag_origins` - Where each of `flags` came from, one label per flag,
    ///   for the error a `--config` the rc cannot expand raises, and the TUI's
    ///   Details tab, to name: `"command_line"`, `"command_line:<arg>:<typed
    ///   as>"` for one typed with a task arg
    ///   (`command_line:bazel_flags:--bazel-flag`), `"trait:<field>"` for one
    ///   set in a trait field (`BazelTrait.extra_flags`), `"hook:<field>"` for
    ///   one a hook in a trait field returned (`BazelTrait.task_flags`),
    ///   `"transform:<field>"` for one a flag transform made
    ///   (`BazelTrait.flags`), `"configured_arg:<arg>"` for a task arg's value
    ///   a `config.axl` assigned, `"task_default:<arg>"` for a task arg's own
    ///   default, `"call_flags"` for one the task added to its call. Empty, or
    ///   `""` or `"unspecified"` for one flag, for none; any other label fails.
    /// * `version` - Bazel version for evaluating version-gated options. When
    ///   unset, the running Bazel is probed (only if a gated option exists).
    ///
    /// **Examples**
    ///
    /// ```python
    /// def _impl(ctx):
    ///     rc = ctx.bazel.parse_rc(flags = ["--config=opt"])
    ///     ctx.bazel.use_rc(rc)
    ///     ctx.bazel.build("//...").wait()
    /// ```
    fn parse_rc<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] root: NoneOr<String>,
        #[starlark(require = named, default = UnpackList::default())] startup_flags: UnpackList<
            String,
        >,
        #[starlark(require = named, default = UnpackList::default())] flags: UnpackList<
            bazel::rc::RcOption,
        >,
        #[starlark(require = named, default = UnpackList::default())]
        skip_config_if_missing: UnpackList<String>,
        #[starlark(require = named, default = false)] skip_other_command_configs: bool,
        #[starlark(require = named, default = UnpackList::default())] flag_origins: UnpackList<
            String,
        >,
        #[starlark(require = named, default = NoneOr::None)] version: NoneOr<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<bazel::rc::Bazelrc> {
        let env = Env::from_eval(eval)?;
        let root = root
            .into_option()
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| env.bazel_root_dir.clone());
        let flags = with_origins(flags.items, &flag_origins.items)?;
        let rc = bazel::rc::Bazelrc::new(root, &startup_flags.items, &flags)?
            .with_skip_config_if_missing(skip_config_if_missing.items)
            .with_skip_other_command_configs(skip_other_command_configs);
        let version = resolve_rc_version(&env.signals, version.into_option(), &rc)?;
        Ok(rc.with_version(version))
    }

    /// Create a blank `Bazelrc` that reads no `.bazelrc` on disk — only the
    /// flags you provide. Compose further with `merge`.
    ///
    /// # Arguments
    /// * `startup_flags` - Startup flags carried by the bazelrc.
    /// * `flags` - Command flags, same `str | (str, str) | (str, str, str)` shape as `parse_rc`.
    /// * `version` - Bazel version for evaluating version-gated options.
    /// * `skip_config_if_missing`, `skip_other_command_configs`,
    ///   `flag_origins` - As for `parse_rc`: what a merged rc drops, and
    ///   where each flag came from.
    fn new_rc<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = UnpackList::default())] startup_flags: UnpackList<
            String,
        >,
        #[starlark(require = named, default = UnpackList::default())] flags: UnpackList<
            bazel::rc::RcOption,
        >,
        #[starlark(require = named, default = NoneOr::None)] version: NoneOr<String>,
        #[starlark(require = named, default = UnpackList::default())]
        skip_config_if_missing: UnpackList<String>,
        #[starlark(require = named, default = false)] skip_other_command_configs: bool,
        #[starlark(require = named, default = UnpackList::default())] flag_origins: UnpackList<
            String,
        >,
    ) -> anyhow::Result<bazel::rc::Bazelrc> {
        let flags = with_origins(flags.items, &flag_origins.items)?;
        let rc = bazel::rc::Bazelrc::blank(&flags)
            .with_skip_config_if_missing(skip_config_if_missing.items)
            .with_skip_other_command_configs(skip_other_command_configs)
            .with_startup_flags(startup_flags.items)
            .with_version(
                version
                    .into_option()
                    .and_then(|s| bazel::version::parse(&s)),
            );
        Ok(rc)
    }

    /// Render the `--announce-bazel-rc` disclosure for a `Bazelrc`: the
    /// options loaded for `command`, grouped by source file, with secrets in
    /// flag values redacted. Replaces the former `rc.announce` method (which
    /// would need workspace-root + redaction context the value can't carry).
    fn announce_rc<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] rc: &bazel::rc::Bazelrc,
        #[starlark(require = named)] command: String,
        #[starlark(require = named, default = false)] ansi: bool,
        #[starlark(require = named, default = 120)] max_width: i64,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<String> {
        let env = Env::from_eval(eval)?;
        let root = env.bazel_root_dir.clone();
        let palette = ansi.then(|| env.theme.get());
        let home = std::env::home_dir();
        let redact = bazel::bes::redact::redactor(rc.all_option_values());
        Ok(rc.announce(
            &command,
            palette.as_deref(),
            max_width.max(0) as usize,
            &root,
            home.as_deref(),
            redact,
        ))
    }

    /// Cancel whatever invocation is currently running on the Bazel server.
    ///
    /// Finds the bazel client process holding the server lock and sends it
    /// SIGINT (graceful cancellation, like Ctrl+C). The client then forwards
    /// a CancelRequest RPC to the server. Returns a `Cancellation` with
    /// status and control methods.
    ///
    /// # Arguments
    /// * `force_kill_after_ms` - If the build is still running after this many
    ///   milliseconds, `wait()` will automatically escalate by sending the 2nd
    ///   and 3rd SIGINT to the Bazel client (the 3rd triggers Bazel's built-in
    ///   server kill, equivalent to Ctrl+C three times). If the client still
    ///   doesn't exit, falls back to SIGKILL on both client and server.
    ///   Defaults to 5000ms. Set to 0 to disable auto-escalation and manage
    ///   cancellation manually via `wait(timeout_ms=...)` and `force()`.
    fn cancel_invocation<'v>(
        this: values::Value<'v>,
        #[starlark(require = named, default = 5000)] force_kill_after_ms: i32,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<cancel::Cancellation> {
        require_claimed_flags(this)?;
        let all_flags = read_startup_flags(this)?;
        let force_kill_after_ms = force_kill_after_ms.max(0) as u64;
        let signals = Env::from_eval(eval)?.signals.clone();

        // Send SIGINT to the Bazel client holding the server lock.
        // client_pid() uses --noblock_for_lock so it returns immediately.
        if let Some(pid) =
            bazel::server::Server::new(&runner::DefaultRunner(&signals), &all_flags).client_pid()
        {
            bazel::process::signal::interrupt(bazel::process::signal::Target::Pid(pid));
        }

        Ok(cancel::Cancellation::new(
            all_flags,
            force_kill_after_ms,
            signals,
        ))
    }
}

#[starlark_module]
fn register_build_events(globals: &mut GlobalsBuilder) {
    /// Forward Build Event Protocol events to a gRPC backend.
    ///
    /// Mirrors Bazel's `BuildEventServiceUploader`: transient transport or
    /// gRPC errors trigger a bounded reconnect with full-jitter exponential
    /// backoff, replaying buffered events under their original sequence
    /// numbers. The BES protocol's per-stream dedup makes replay safe.
    ///
    /// # Arguments
    /// * `uri` - BES endpoint, kept verbatim: it is what `sink.uri` reports and
    ///   what user-facing logs name. `grpcs://` / `grpc://` are mapped to their
    ///   HTTP equivalents at dial time (see `bazel::bes::client`), TLS
    ///   following from the scheme.
    /// * `metadata` - Headers attached to every request.
    /// * `max_retries` - Max consecutive reconnect attempts without ack
    ///   progress before giving up (default `4`). An attempt during which the
    ///   server acked events resets the count, so a backend that routinely
    ///   ends long-lived streams with `UNAVAILABLE` is rejoined for as long
    ///   as events keep landing. `0` disables retry; the sink is still
    ///   non-fatal.
    /// * `retry_min_delay` - Base delay for exponential backoff
    ///   (default `"1s"`).
    /// * `retry_max_buffer_bytes` - Byte budget for the in-flight unacked
    ///   replay buffer. Exceeding it evicts the oldest retained events, which
    ///   costs replay coverage on a later reconnect but never fails the
    ///   upload. Unset uses `ASPECT_CLI_BES_RETRY_MAX_BUFFER_BYTES` if set,
    ///   otherwise 256 MiB.
    /// * `timeout` - How long the upload may go on after the build ends, like
    ///   Bazel's `--bes_timeout`: past it, the events not yet acknowledged
    ///   are given up on with a warning, and `wait()` returns. Default
    ///   `"60s"`; `"0s"` sets no deadline, so the upload goes on while the
    ///   backend keeps acking.
    /// * `max_event_bytes` - The largest message the backend accepts, at least
    ///   64 KiB; unset, 4 MiB, gRPC's default. The build's events are held,
    ///   once for the whole stream, to the smallest of the gRPC sinks it
    ///   streams to, less 4 KiB for the request wrapping each event: a failed
    ///   action's command line is cut from the end to fit, and any other event
    ///   over it is passed on unchanged, either way with a warning. Iterators
    ///   and file sinks of the same build read the capped stream; a build with
    ///   no gRPC sink is held to 4 MiB.
    #[starlark(as_type = build::BuildEventSink)]
    fn grpc(
        #[starlark(require = named)] uri: String,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        metadata: UnpackDictEntries<String, String>,
        #[starlark(require = named, default = 4)] max_retries: i32,
        #[starlark(require = named, default = "1s")] retry_min_delay: &str,
        #[starlark(require = named, default = NoneOr::None)] retry_max_buffer_bytes: NoneOr<i64>,
        #[starlark(require = named, default = "60s")] timeout: &str,
        #[starlark(require = named, default = NoneOr::None)] max_event_bytes: NoneOr<i64>,
    ) -> anyhow::Result<build::BuildEventSink> {
        let max_event_bytes = max_event_bytes_arg(max_event_bytes)?;
        if max_retries < 0 {
            anyhow::bail!("max_retries must be >= 0, got {max_retries}");
        }
        // Unset falls through to the env-aware default so a runner-level
        // `ASPECT_CLI_BES_RETRY_MAX_BUFFER_BYTES` applies to tasks that don't pin
        // the knob; an explicit value always wins over the environment.
        let retry_max_buffer_bytes = match retry_max_buffer_bytes {
            NoneOr::Other(n) if n <= 0 => {
                anyhow::bail!("retry_max_buffer_bytes must be > 0, got {n}");
            }
            NoneOr::Other(n) => n as usize,
            NoneOr::None => retry::default_retry_max_buffer_bytes(),
        };
        let retry_min_delay = bazel::bes::sink::retry::parse_duration(retry_min_delay)
            .map_err(|e| anyhow::anyhow!("retry_min_delay: {e}"))?;
        let timeout_dur = bazel::bes::sink::retry::parse_duration(timeout)
            .map_err(|e| anyhow::anyhow!("timeout: {e}"))?;
        let timeout = if timeout_dur.is_zero() {
            None
        } else {
            Some(timeout_dur)
        };
        Ok(build::BuildEventSink::new_grpc(
            uri,
            HashMap::from_iter(metadata.entries),
            bazel::bes::sink::retry::RetryConfig {
                max_retries: max_retries as u32,
                retry_min_delay,
                retry_max_buffer_bytes,
                buffer_knob: retry::RETRY_MAX_BUFFER_BYTES_ENV,
                timeout,
                ..Default::default()
            },
            max_event_bytes,
        ))
    }

    fn file(#[starlark(require = named)] path: String) -> anyhow::Result<build::BuildEventSink> {
        Ok(build::BuildEventSink::new_file(path))
    }

    /// Read a build event stream kept on disk: a `--build_event_binary_file`,
    /// such as the `build_events.binpb` the task history keeps in each
    /// build's folder (`ctx.std.history`'s records name the folders), or,
    /// with `format = "json"`, a `--build_event_json_file`, each line an
    /// event in proto3's JSON form (a field newer than the CLI's protos left
    /// out, as from the binary form). Iterate
    /// it for the same `BuildEvent` values a live build's `iterator()`
    /// yields, so code written for a build's events reads an earlier one's.
    /// `kinds=` filters as `iterator()`'s does. Read lazily as iterated, it
    /// is one pass, as a live iterator is: a second loop, or one after a
    /// `break`, goes on from where the last stopped; call `read` again to
    /// start over. It ends at the end of the file: once it has, `complete`
    /// says whether the last event in it was Bazel's final one (a build cut
    /// short, or a retried attempt that stopped, has none last), and `error`
    /// why reading stopped early (a stream cut partway through a message, or
    /// one that does not decode), else None. A file that cannot be opened is
    /// an error.
    #[starlark(as_type = stored_events::StoredBuildEvents)]
    fn read<'v>(
        #[starlark(require = pos)] path: &str,
        #[starlark(require = named, default = NoneOr::None)] kinds: NoneOr<
            UnpackList<values::Value>,
        >,
        #[starlark(require = named, default = "binary")] format: &str,
    ) -> anyhow::Result<stored_events::StoredBuildEvents> {
        let format = bazel::bes::stored::Format::parse(format).ok_or_else(|| {
            anyhow::anyhow!("format must be \"binary\" or \"json\", got {format:?}")
        })?;
        let kinds = match kinds {
            NoneOr::None => None,
            NoneOr::Other(list) => {
                if list.items.is_empty() {
                    anyhow::bail!(
                        "kinds=[] is not valid; omit `kinds` to receive every event kind"
                    );
                }
                let mut set = std::collections::HashSet::new();
                for item in &list.items {
                    set.insert(build::parse_event_kind(*item)?);
                }
                Some(set)
            }
        };
        stored_events::StoredBuildEvents::open(std::path::Path::new(path), kinds, format)
    }

    /// `text` from a build event (a label, a description, a failure's
    /// message) as Bazel meant it: Bazel's build events carry a non-ASCII
    /// string's UTF-8 bytes each as a Latin-1 character (`Ã©` for `é`), and
    /// text that is all such characters, at least one past ASCII, and
    /// decodes as UTF-8 comes back decoded; any other text as it is.
    fn repaired(#[starlark(require = pos)] text: &str) -> anyhow::Result<String> {
        Ok(bazel::bes::repaired(text).unwrap_or_else(|| text.to_string()))
    }

    /// The local path a build event's `file://` URI (a `File`'s `uri`) names:
    /// its `%XX` escapes decoded, and of Bazel's two spellings of a
    /// non-ASCII name (its UTF-8 bytes each as a Latin-1 character, or as
    /// meant, by Bazel version) the URI's, unless only the one meant exists
    /// on disk. None for any other scheme (`bytestream://`).
    fn local_path(#[starlark(require = pos)] uri: &str) -> anyhow::Result<NoneOr<String>> {
        Ok(NoneOr::from_option(
            bazel::bes::local_path(uri).map(|p| p.to_string_lossy().into_owned()),
        ))
    }

    /// Follow a build event stream another process's build is still writing,
    /// such as the task history's copy a build names as
    /// `build.build_events_file`: `poll()` gives the whole events written
    /// since the last call, the same `BuildEvent` values a live build's
    /// `iterator()` yields, never waiting (none before the file is there).
    /// `complete` says whether the last event `poll()` returned was Bazel's
    /// final one, `error` why following stopped (a message that does not
    /// decode) once every event before it was returned, and `restarts` how
    /// often the file started over (a retried attempt), as far as the events
    /// `poll()` returned so far go: a call never returns events from both
    /// sides of a restart. With `kinds=[...]`, as `iterator()` takes it,
    /// only events of those kinds are made into values; the rest are read
    /// past (a follower of a large build need not build a value for each
    /// of its events).
    #[starlark(as_type = stored_events::FollowedBuildEvents)]
    fn follow<'v>(
        #[starlark(require = pos)] path: &str,
        #[starlark(require = named, default = NoneOr::None)] kinds: NoneOr<
            UnpackList<values::Value>,
        >,
    ) -> anyhow::Result<stored_events::FollowedBuildEvents> {
        let kinds = match kinds {
            NoneOr::None => None,
            NoneOr::Other(list) => {
                if list.items.is_empty() {
                    anyhow::bail!(
                        "kinds=[] is not valid; omit `kinds` to receive every event kind"
                    );
                }
                let mut set = std::collections::HashSet::new();
                for item in &list.items {
                    set.insert(build::parse_event_kind(*item)?);
                }
                Some(set)
            }
        };
        Ok(stored_events::FollowedBuildEvents::new(
            std::path::Path::new(path),
            kinds,
        ))
    }

    /// Create a handle iterating this build's BES stream. Pass it in
    /// `build_events=[...]` and then `for event in iter:`. Optional
    /// `kinds=["action_executed", "named_set_of_files", ...]` filters at
    /// iteration time.
    ///
    /// A kind is named the way `type(event.payload)` reports it, so the same
    /// literal reads a filter and a payload test. The older `event.kind`-shaped
    /// spellings (`action_completed`, `target_completed`, …) stay accepted; a
    /// mistyped kind is an error naming every spelling there is.
    #[starlark(as_type = build::BuildEventIter)]
    fn iterator<'v>(
        #[starlark(require = named, default = NoneOr::None)] kinds: NoneOr<
            UnpackList<values::Value>,
        >,
        #[starlark(require = named, default = NoneOr::None)] tick_ms: NoneOr<i32>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<build::BuildEventIter> {
        let kinds = match kinds {
            NoneOr::None => None,
            NoneOr::Other(list) => {
                if list.items.is_empty() {
                    anyhow::bail!(
                        "kinds=[] is not valid; omit `kinds` to receive every event kind"
                    );
                }
                let mut set = std::collections::HashSet::new();
                for item in &list.items {
                    set.insert(build::parse_event_kind(*item)?);
                }
                Some(set)
            }
        };
        let tick_ms = match tick_ms {
            NoneOr::None => None,
            NoneOr::Other(ms) if ms > 0 => Some(ms as u64),
            NoneOr::Other(ms) => anyhow::bail!("tick_ms must be a positive integer; got {ms}"),
        };
        Ok(build::BuildEventIter::new(
            Env::from_eval(eval)?.signals.clone(),
            kinds,
            tick_ms,
        ))
    }
}

#[starlark_module]
fn register_execlog_sinks(globals: &mut GlobalsBuilder) {
    /// Write this build's *decoded* execution log: every entry as a
    /// length-delimited `ExecLogEntry` protobuf message, in the order Bazel
    /// recorded them. Compare `compact_file`, which copies Bazel's own
    /// zstd-compressed bytes.
    ///
    /// The sink's writer is joined by `build.wait()`, so the file is complete and
    /// a write error fails the build rather than leaving a truncated artifact.
    ///
    /// One path holds one log, as for `compact_file`: a task that retries its
    /// Bazel invocation writes this path afresh per attempt, so what survives is
    /// the last attempt's log.
    #[starlark(as_type = ExecLogSink)]
    fn file(#[starlark(require = named)] path: String) -> anyhow::Result<ExecLogSink> {
        Ok(ExecLogSink::File { path })
    }

    /// Write this build's compact execution log, byte for byte as Bazel's
    /// `--execution_log_compact_file` would.
    ///
    /// One path holds one log. A task that retries its Bazel invocation spawns
    /// a build per attempt, and each writes this path afresh, so what is left
    /// when the task ends is the last attempt's log rather than all of them.
    /// Name a path per attempt if every attempt's log has to survive.
    ///
    /// Bazel writes the log into the task invocation's history (a temp file
    /// when the task keeps none or the history cannot be written); the CLI
    /// copies it to every compact path, and to one the command line or an rc
    /// file names. An earlier run's
    /// file at a copy's path is removed, so a build that writes no log leaves
    /// none there. A copy that cannot be written fails `build.wait()`, naming
    /// the path, while the build's other execution-log consumers still get the
    /// whole log.
    fn compact_file(#[starlark(require = named)] path: String) -> anyhow::Result<ExecLogSink> {
        Ok(ExecLogSink::CompactFile { path })
    }

    /// Have Bazel write this build's compact execution log, with nothing to
    /// read it and no copy: it is kept in the task invocation's history, and
    /// Bazel uploads it as a build tool log wherever a BES backend is wired.
    /// `record_every_build()` does the same for every build of the task.
    /// Recording needs the build's `rc`, since Bazel's own rc files could name
    /// a log path no flag shows, and Bazel 7.4 or later, and is skipped beside
    /// an `--execution_log_binary_file` or `--execution_log_json_file`, since
    /// Bazel takes one format at a time. Without a history folder, in a task
    /// that keeps no history or one whose history cannot be written, the log
    /// goes to a temp file, where Bazel still uploads it.
    fn record() -> anyhow::Result<ExecLogSink> {
        Ok(ExecLogSink::Record)
    }

    /// Have every Bazel build and test of this task invocation write its
    /// compact execution log as `record()` does, whatever its own
    /// `execution_log=` says: a user's config opting in to keeping every log.
    /// The user's `--bazel-flags:omit` does not apply, so a feature asks
    /// through a `BazelTrait.task_flags` hook naming
    /// `--execution_log_compact_file=%aspect_history%` instead, which it does.
    /// Skipped on a Bazel older than 7.4, as `record()` is.
    fn record_every_build<'v>(eval: &mut Evaluator<'v, '_, '_>) -> anyhow::Result<NoneType> {
        Env::from_eval(eval)?.history.record_every_build();
        Ok(NoneType)
    }

    /// Create a handle iterating this build's decoded execution log. Pass it in
    /// `execution_log=[...]` and then `for entry in handle:`.
    ///
    /// The handle receives every entry it accepts, because the producer blocks for
    /// each subscriber, and combines with sinks and other handles.
    ///
    /// Optional `kinds=` filters by `ExecLogEntry.type` variant — the same names
    /// `type(entry.type)` returns — before the entry becomes a Starlark value. This
    /// is worth reaching for: a log holds one entry per spawn *plus* one per file,
    /// directory, input set and runfiles tree, so `kinds = ["spawn"]` is commonly a
    /// few percent of the stream. Optional `file_paths=` keeps of the `file`
    /// entries only those whose path contains one of its strings
    /// (`file_paths = ["/testlogs/"]` for a test's logs), in Rust too.
    ///
    /// The handle must be drained before `build.wait()`, which releases any still-bound
    /// handle so a task that forgets cannot hang. Because Bazel writes the log to a
    /// regular file that the CLI tails, a slow consumer never slows Bazel down — it
    /// only lengthens the wait at the end of the build.
    ///
    /// Iterating blocks, but stays a safe point: a forced body ends the iteration
    /// rather than parking in it, so the task's body still reaches its next blocking
    /// call and the signal deadline is still effective.
    ///
    /// ```python
    /// entries = bazel.execution_log.iterator(kinds = ["spawn"])
    /// build = ctx.bazel.build("//...", execution_log = [entries])
    /// for entry in entries:
    ///     print(entry.type.target_label, entry.type.mnemonic)
    /// status = build.wait()
    /// ```
    #[starlark(as_type = iter::ExecLogIter)]
    fn iterator<'v>(
        #[starlark(require = named, default = NoneOr::None)] kinds: NoneOr<
            UnpackList<values::Value<'v>>,
        >,
        #[starlark(require = named, default = NoneOr::None)] file_paths: NoneOr<UnpackList<String>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<iter::ExecLogIter> {
        exec_log_iterator(kinds, file_paths, false, eval)
    }

    /// `iterator`, marked as the one `bazel/exec_log.axl` feeds
    /// `exec_log_event` hooks from: beside the caller's own execution log it
    /// ends with no entries without the warning a task's own iterator gets.
    /// Private to the builtins.
    #[starlark(as_type = iter::ExecLogIter)]
    fn _hook_iterator<'v>(
        #[starlark(require = named, default = NoneOr::None)] kinds: NoneOr<
            UnpackList<values::Value<'v>>,
        >,
        #[starlark(require = named, default = NoneOr::None)] file_paths: NoneOr<UnpackList<String>>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<iter::ExecLogIter> {
        exec_log_iterator(kinds, file_paths, true, eval)
    }

    /// Read a compact execution log kept on disk: a
    /// `--execution_log_compact_file`, such as the `execlog.zstd` the task
    /// history keeps in each build's folder (`bazel/<n>/` of a run's folder,
    /// which `ctx.std.history`'s records name). Iterate it for the same
    /// `ExecLogEntry` values a live build's `iterator()` yields, so code
    /// written for a build's log reads an earlier one's. `kinds=` filters as
    /// `iterator()`'s does. Read lazily as iterated, it is one pass: a second
    /// loop, or one after a `break`, goes on from where the last stopped;
    /// call `read` again to start over. Once it has ended, `complete` says
    /// whether the whole log was read, and `error` why reading stopped early
    /// (a log cut short, or bytes that do not decode), else None. A file that
    /// cannot be opened, or is not a compact log, is an error.
    ///
    /// ```python
    /// log = bazel.execution_log.read("before.binpb.zst", kinds = ["spawn"])
    /// for entry in log:
    ///     print(entry.type.mnemonic, entry.type.target_label)
    /// if log.error != None:
    ///     fail("before.binpb.zst: " + log.error)
    /// ```
    #[starlark(as_type = stored_execlog::StoredExecLog)]
    fn read<'v>(
        #[starlark(require = pos)] path: &str,
        #[starlark(require = named, default = NoneOr::None)] kinds: NoneOr<
            UnpackList<values::Value<'v>>,
        >,
    ) -> anyhow::Result<stored_execlog::StoredExecLog> {
        stored_execlog::StoredExecLog::open(std::path::Path::new(path), entry_kinds(kinds)?)
    }

    /// Compare two compact execution logs, `old` and `new`, read at once,
    /// and explain every spawn whose action key moved. Returns a dict:
    ///
    /// * `summary` - counts: `compared` spawns, of which `unchanged` and
    ///   `changed`, which is `causes` + `invalidated` + `expected`;
    ///   `nondeterministic` and `flaky` (among the causes); `runfiles` trees
    ///   and output directory renames (`configurations`) that moved; `only_old`
    ///   and `only_new` spawns.
    /// * `warnings` - what makes the comparison less than it looks, such as a
    ///   log from a build in a warm output base, which leaves out what Bazel's
    ///   action cache answered.
    /// * `causes` - what a change started in, most invalidating first: a
    ///   spawn, a runfiles tree, or an output directory a configuration change
    ///   renamed. Each names it (`key`, a spawn's primary output; `mnemonic`,
    ///   `label`, `kind` (`action`, `test`, `test_xml`, `runfiles`,
    ///   `configuration`), `as_tool`) and gives its `verdict` (`changed`,
    ///   `flaky` for a key that held while the exit code moved,
    ///   `nondeterministic` for one that held while the outputs moved, `added`
    ///   or `removed` for a spawn only one log has that others read), what
    ///   moved (`args` with the `prefix` and `suffix` both share, `env` with
    ///   values as short hashes, `platform`, `attributes`, `inputs` and
    ///   `outputs` with each path's `old` and `new` contents and the spawn
    ///   that wrote it, `exit_code`, `action_key`), the renames it moved with
    ///   (`invalidated_by`), and `invalidates`: the spawns it invalidated,
    ///   `total` and `by_mnemonic`, and the `runfiles` trees.
    /// * `invalidated` - what moved only because something it read moved,
    ///   each with `invalidated_by`.
    /// * `expected` - test spawns that differ only as a rerun does (verdict
    ///   `expected`).
    /// * `only_old`, `only_new` - the spawns one log lacks: `total`,
    ///   `by_mnemonic`, and `top_level`, those no other of them reads.
    ///
    /// Also `old` and `new`: each log's `entries`, `spawns`, `invocation` and
    /// `error`, the reason a log stopped early (a log cut short is compared
    /// as far as it goes). Fails for a file that is not a compact log, and
    /// for two logs written with settings that make every path or digest
    /// differ.
    fn diff<'v>(
        #[starlark(require = pos)] old: &str,
        #[starlark(require = pos)] new: &str,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let (old_log, new_log, diff) = bazel::execlog::analysis::diff::diff_files(
            std::path::Path::new(old),
            std::path::Path::new(new),
        )?;
        let mut value = serde_json::to_value(&diff)?;
        value["old"] = log_facts(&old_log);
        value["new"] = log_facts(&new_log);
        Ok(heap.alloc(value))
    }

    /// Describe the compact execution log at `path`. Returns a dict:
    /// `entries`, `spawns`, `cache_hits`, `executed` (ran, locally or
    /// remotely), `failed`, `retried`, `by_runner` (`runner`, `count`,
    /// `millis`), `by_mnemonic` (`mnemonic`, `count`, `cache_hits`,
    /// `executed`, `millis`), `not_cacheable`, `not_remote_cacheable` and
    /// `not_remotable` (by `mnemonic`: `count` and a few `labels`), the
    /// `slowest` spawns that ran and the `failures`, as `spawns()` rows, and
    /// `invocation` and `error` as `diff()` gives them.
    fn summary<'v>(
        #[starlark(require = pos)] path: &str,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let log = read_log(path)?;
        let mut value = serde_json::to_value(bazel::execlog::analysis::summary::summarize(&log))?;
        value["error"] = log.error.clone().into();
        Ok(heap.alloc(value))
    }

    /// Every spawn of the compact execution log at `path`, in the order Bazel
    /// recorded them, as dicts: `key` (its primary output), `mnemonic`,
    /// `label`, `kind`, `runner`, `cache_hit`, `cacheable`,
    /// `remote_cacheable`, `remotable`, `exit_code`, `millis`, `attempts`
    /// and `action_digest`. A retried spawn is one row, its last attempt's, in the place of its first.
    fn spawns<'v>(
        #[starlark(require = pos)] path: &str,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let log = read_log(path)?;
        Ok(heap.alloc(serde_json::to_value(
            bazel::execlog::analysis::summary::spawns(&log),
        )?))
    }
}

/// Index the compact log at `path`, naming it in the error.
fn read_log(path: &str) -> anyhow::Result<bazel::execlog::analysis::index::Log> {
    bazel::execlog::analysis::index::Log::read(std::path::Path::new(path))
        .map_err(|e| anyhow::anyhow!("{path}: {e}"))
}

/// What `diff()` says about each of its logs.
fn log_facts(log: &bazel::execlog::analysis::index::Log) -> serde_json::Value {
    serde_json::json!({
        "entries": log.entries,
        "spawns": log.spawns.len(),
        "invocation": log.invocation,
        "error": log.error,
    })
}

/// The `ExecLogEntry` kinds a `kinds=` list names, None for every kind.
fn entry_kinds(
    kinds: NoneOr<UnpackList<values::Value<'_>>>,
) -> anyhow::Result<Option<std::collections::HashSet<i32>>> {
    match kinds {
        NoneOr::None => Ok(None),
        NoneOr::Other(list) => {
            if list.items.is_empty() {
                anyhow::bail!("kinds=[] is not valid; omit `kinds` to receive every entry kind");
            }
            let mut set = std::collections::HashSet::new();
            for item in &list.items {
                set.insert(iter::execlog::parse_entry_kind(*item)?);
            }
            Ok(Some(set))
        }
    }
}

/// An execution-log handle for `kinds` (every kind when None), its `file`
/// entries only those whose path contains one of `file_paths` (every one
/// when None), `hook` if the `exec_log_event` hooks' (see
/// `ExecLogIter::is_hook`).
fn exec_log_iterator<'v>(
    kinds: NoneOr<UnpackList<values::Value<'v>>>,
    file_paths: NoneOr<UnpackList<String>>,
    hook: bool,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<iter::ExecLogIter> {
    let file_paths = match file_paths {
        NoneOr::None => None,
        NoneOr::Other(list) if list.items.is_empty() => {
            anyhow::bail!(
                "file_paths=[] is not valid; omit `file_paths` to receive every file entry"
            )
        }
        NoneOr::Other(list) => Some(list.items),
    };
    let kinds = entry_kinds(kinds)?;
    // The run's signals travel with the handle, so blocking iteration over it
    // stays a safe point on a cancel (see `ExecLogIter::iter_next`).
    Ok(
        iter::ExecLogIter::with_hook(Env::from_eval(eval)?.signals.clone(), kinds, hook)
            .with_file_paths(file_paths),
    )
}

#[starlark_module]
fn register_build_types(globals: &mut GlobalsBuilder) {
    const Build: StarlarkValueAsType<build::Build> = StarlarkValueAsType::new();
    const BuildEventIter: StarlarkValueAsType<build::BuildEventIter> = StarlarkValueAsType::new();
    const StoredBuildEvents: StarlarkValueAsType<stored_events::StoredBuildEvents> =
        StarlarkValueAsType::new();
    const StoredExecLog: StarlarkValueAsType<stored_execlog::StoredExecLog> =
        StarlarkValueAsType::new();
    const BuildEventSink: StarlarkValueAsType<build::BuildEventSink> = StarlarkValueAsType::new();
    const BuildStatus: StarlarkValueAsType<build::BuildStatus> = StarlarkValueAsType::new();
    const Cancellation: StarlarkValueAsType<cancel::Cancellation> = StarlarkValueAsType::new();
}

#[starlark_module]
fn register_workspace_events(globals: &mut GlobalsBuilder) {
    const WorkspaceEventIter: StarlarkValueAsType<iter::WorkspaceEventIter> =
        StarlarkValueAsType::new();

    /// Create a handle that iterates the workspace event log of the build it
    /// is passed to: what repository rules did, decoded as Bazel writes it.
    /// Pass it in `workspace_events=[...]` and then `for event in handle:`.
    ///
    /// Every handle receives every event, because the producer blocks for each
    /// subscriber; with two handles on one build, take turns between them.
    /// Once the log outgrows the ring, one read to the end before the other is
    /// read blocks until the run is cancelled. Drain it before
    /// `build.wait()`, which releases any still-bound handle so a task that
    /// forgets cannot hang. Bazel writes the log to a regular file the CLI
    /// tails, so a slow consumer never slows Bazel down.
    ///
    /// Iterating blocks, but stays a safe point: a forced body ends the
    /// iteration rather than parking in it.
    ///
    /// ```python
    /// events = bazel.workspace_events.iterator()
    /// build = ctx.bazel.build("//...", workspace_events = [events])
    /// for event in events:
    ///     print(event.context, event.location)
    /// status = build.wait()
    /// ```
    #[starlark(as_type = iter::WorkspaceEventIter)]
    fn iterator<'v>(eval: &mut Evaluator<'v, '_, '_>) -> anyhow::Result<iter::WorkspaceEventIter> {
        Ok(iter::WorkspaceEventIter::new(
            Env::from_eval(eval)?.signals.clone(),
        ))
    }
}

#[starlark_module]
fn register_execlog_types(globals: &mut GlobalsBuilder) {
    const ExecLogIter: StarlarkValueAsType<iter::ExecLogIter> = StarlarkValueAsType::new();
    const ExecLogSink: StarlarkValueAsType<ExecLogSink> = StarlarkValueAsType::new();
}

#[starlark_module]
fn register_query_types(globals: &mut GlobalsBuilder) {
    const Query: StarlarkValueAsType<query::Query> = StarlarkValueAsType::new();
}

#[starlark_module]
fn register_types(globals: &mut GlobalsBuilder) {
    const Bazel: StarlarkValueAsType<FrozenBazel> = StarlarkValueAsType::new();
    const Bazelrc: StarlarkValueAsType<bazel::rc::Bazelrc> = StarlarkValueAsType::new();
    const HealthCheckResult: StarlarkValueAsType<wrappers::HealthCheckResult> =
        StarlarkValueAsType::new();
    const SandboxRecoveryResult: StarlarkValueAsType<wrappers::SandboxRecoveryResult> =
        StarlarkValueAsType::new();
}

#[starlark_module]
fn register_functions(globals: &mut GlobalsBuilder) {
    /// `flags` as a screen may show them, what may be a secret hidden: the
    /// rules the build event stream is redacted by (a header's value, an
    /// env var's not on the `ALLOW_ENV` allowlist, a URL's login and query
    /// parameters named like a secret), and what a setting named like a
    /// secret holds, whatever flag carries it (`--define=API_TOKEN=x`,
    /// `--test_arg=--password=x`, `--bazel-flag=--define=API_TOKEN=x`), and
    /// the next `--test_arg=` after `--test_arg=--password`; an rc entry
    /// (`--default_override=N:section=<flag>`) as its flag. A `key=value`
    /// string is redacted as such a setting, so a workspace status or build
    /// metadata entry passed as one comes back with its value hidden when
    /// its key reads as a secret's; never a commit's author or message
    /// (`COMMIT_AUTHOR`, `COMMIT_MESSAGE` and the rest of `NOT_SECRET_KEYS`
    /// in `bazel::bes::redact`), shown whole. `allow_env`, glob patterns,
    /// widens the allowlist as a `--build_metadata=ALLOW_ENV=` among `flags`
    /// would. One string out per string in.
    fn redact_flags(
        #[starlark(require = pos)] flags: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] allow_env: UnpackList<String>,
    ) -> anyhow::Result<Vec<String>> {
        Ok(bazel::bes::redact::redact_shown_args(
            flags.items.iter().map(String::as_str),
            &allow_env.items,
        ))
    }

    /// `entries`, a build's workspace status, build metadata or make
    /// variables, as a screen may show them: each value as `redact_flags`
    /// shows the setting `key=value`, hidden when the key reads as a
    /// secret's or the value holds a URL's credentials, and the command line
    /// some CI runners keep in `EXPLICIT_COMMAND_LINE` (a JSON list or a
    /// string split at whitespace) redacted as `redact_flags` redacts one.
    /// The same entries, in order. Every key and value must be a string (a
    /// caller with other values, `None` among them, converts or leaves them
    /// out first).
    fn redact_entries(
        #[starlark(require = pos)] entries: starlark::values::dict::UnpackDictEntries<
            String,
            String,
        >,
    ) -> anyhow::Result<starlark::values::dict::AllocDict<Vec<(String, String)>>> {
        Ok(starlark::values::dict::AllocDict(
            entries
                .entries
                .into_iter()
                .map(|(k, v)| {
                    let shown = bazel::bes::redact::redact_entry(&k, &v);
                    (k, shown)
                })
                .collect(),
        ))
    }
}

pub fn register_globals(globals: &mut GlobalsBuilder) {
    register_types(globals);
    register_functions(globals);

    globals.namespace("query", |globals| {
        register_query_types(globals);
        axl_proto::blaze_query_toplevels(globals);
    });

    globals.namespace("build", |globals| {
        register_build_types(globals);
        globals.namespace("build_event", axl_proto::build_event_stream_toplevels);
        globals.namespace("execution_log", axl_proto::tools_protos_toplevels);
        globals.namespace("workspace_event", axl_proto::workspace_log_toplevels);
    });

    globals.namespace("build_events", |globals| {
        register_build_events(globals);
    });

    globals.namespace("workspace_events", |globals| {
        register_workspace_events(globals);
    });

    globals.namespace("output", output::register_output);

    globals.namespace("execution_log", |globals| {
        register_execlog_types(globals);
        register_execlog_sinks(globals);
    });

    globals.namespace("run", |globals| {
        run::register_run_types(globals);
        run::register_run_errors(globals);
    });
}

/// The `max_event_bytes` of `bazel.build_events.grpc`: the largest message
/// the sink's backend accepts, None for the default.
/// One under 64 KiB is refused as a `TaskExit`, without a traceback.
pub(crate) fn max_event_bytes_arg(max_event_bytes: NoneOr<i64>) -> anyhow::Result<Option<usize>> {
    use bazel::bes::cap::MIN_MAX_MESSAGE_BYTES;
    match max_event_bytes {
        NoneOr::None => Ok(None),
        NoneOr::Other(n) if n < MIN_MAX_MESSAGE_BYTES as i64 => Err(crate::eval::TaskExit::error(
            format!("max_event_bytes must be at least {MIN_MAX_MESSAGE_BYTES} (64 KiB), got {n}"),
        )
        .into()),
        NoneOr::Other(n) => Ok(Some(n as usize)),
    }
}

/// The `keep_action_logs` and `keep_test_logs` of `ctx.bazel.build`/`test`.
fn keep_logs(actions: &str, tests: &str) -> anyhow::Result<bazel::bes::sink::keep::Keep> {
    use bazel::bes::sink::keep::{ActionLogs, Keep, TestLogs};
    Ok(Keep {
        actions: ActionLogs::parse(actions).ok_or_else(|| {
            anyhow::anyhow!(
                "keep_action_logs: {actions:?} is not one of {}",
                ActionLogs::NAMES
            )
        })?,
        tests: TestLogs::parse(tests).ok_or_else(|| {
            anyhow::anyhow!(
                "keep_test_logs: {tests:?} is not one of {}",
                TestLogs::NAMES
            )
        })?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `max_event_bytes` under 64 KiB is a refusal, reported without a
    /// traceback; unset and a valid size pass.
    #[test]
    fn a_small_max_event_bytes_is_a_task_exit() {
        let err = max_event_bytes_arg(NoneOr::Other(1000)).unwrap_err();
        let exit = err
            .downcast_ref::<crate::eval::TaskExit>()
            .expect("a TaskExit");
        assert_eq!(
            exit.to_string(),
            "max_event_bytes must be at least 65536 (64 KiB), got 1000"
        );
        assert_eq!(max_event_bytes_arg(NoneOr::None).unwrap(), None);
        assert_eq!(
            max_event_bytes_arg(NoneOr::Other(16 << 20)).unwrap(),
            Some(16 << 20)
        );
    }

    /// A call's own flags are listed each with its label's origin (added by
    /// the task without labels), a two-token pair as one with the first's
    /// (a long one `--flag=value`, a short one `-c opt`);
    /// every label is checked, a gated-out flag's too, an error naming its
    /// index; the first run of the console's capture flags the call carried
    /// is left out among its own options, and none where the console
    /// appended them.
    #[test]
    fn call_options_take_their_labels() {
        let extras: Vec<(usize, String)> = [
            "--remote_header",
            "x=y",
            "--keep_going",
            "--color=yes",
            "--isatty=0",
        ]
        .iter()
        .enumerate()
        .map(|(at, f)| (at, (*f).to_owned()))
        .collect();
        let labels: Vec<String> = [
            "hook:BazelTrait.rc_flags",
            "hook:BazelTrait.rc_flags",
            "",
            "call_flags",
            "call_flags",
        ]
        .map(String::from)
        .to_vec();
        let options = call_options(&extras, &labels).unwrap();
        let listed: Vec<(&str, &str)> = options
            .iter()
            .map(|o| (o.option.as_str(), o.origin.kind()))
            .collect();
        assert_eq!(
            listed,
            [
                ("--remote_header=x=y", "hook"),
                ("--keep_going", "unspecified"),
                ("--color=yes", "call_flags"),
                ("--isatty=0", "call_flags"),
            ]
        );
        assert!(
            call_options(&extras, &[])
                .unwrap()
                .iter()
                .all(|o| o.origin == bazel::rc::Origin::CallFlags)
        );
        let pairs: Vec<String> = call_options(
            &["-c", "opt", "--jobs", "4", "-k"]
                .iter()
                .enumerate()
                .map(|(at, f)| (at, (*f).to_owned()))
                .collect::<Vec<_>>(),
            &[],
        )
        .unwrap()
        .into_iter()
        .map(|o| o.option)
        .collect();
        assert_eq!(
            pairs,
            ["-c opt", "--jobs=4", "-k"],
            "a short pair is never -c=opt"
        );

        // A flag a version gate dropped (index 1) leaves its label unused,
        // which is still checked, and the error names its index.
        let gated: Vec<(usize, String)> = vec![(0, "--plain".to_owned()), (2, "--x".to_owned())];
        let labels: Vec<String> = ["call_flags", "hook:BazelTrait.rc_flags", "trait:F"]
            .map(String::from)
            .to_vec();
        let kinds: Vec<&str> = call_options(&gated, &labels)
            .unwrap()
            .iter()
            .map(|o| o.origin.kind())
            .collect();
        assert_eq!(kinds, ["call_flags", "trait"]);
        assert!(check_flag_origins(&labels, 3).is_ok());
        assert!(check_flag_origins(&[], 3).is_ok());
        let bad = ["call_flags", "nope", "trait:F"].map(String::from).to_vec();
        let err = check_flag_origins(&bad, 3).unwrap_err().to_string();
        assert!(
            err.starts_with("flag_origins[1]: unknown origin label \"nope\""),
            "{err}"
        );
        assert_eq!(
            check_flag_origins(&labels[..1], 2).unwrap_err().to_string(),
            "flag_origins has 1 label for 2 flags; give one per flag"
        );

        // The capture flags the call carried go: the first run of them, in
        // order, among the call's own options only; the task's own copies
        // and an rc option of the same text stay.
        let rc_color = bazel::rc::RenderedOption {
            option: "--color=yes".to_owned(),
            origin: bazel::rc::Origin::CallFlags,
            requested_by: Vec::new(),
        };
        let invocation = |options: &[bazel::rc::RenderedOption]| ResolvedInvocation {
            flags: Vec::new(),
            startup: Vec::new(),
            options: [rc_color.clone()]
                .into_iter()
                .chain(options.iter().cloned())
                .collect(),
            call_from: 1,
            rc_read_by_bazel: false,
        };
        let left = |invocation: &ResolvedInvocation| -> Vec<String> {
            invocation
                .options
                .iter()
                .map(|o| o.option.clone())
                .collect()
        };
        let ran = |flags: &[&str]| {
            call_options(
                &flags
                    .iter()
                    .enumerate()
                    .map(|(at, f)| (at, (*f).to_owned()))
                    .collect::<Vec<_>>(),
                &[],
            )
            .unwrap()
        };
        let mut carried = invocation(&ran(&[
            "--color=yes",
            "--keep_going",
            "--color=yes",
            "--isatty=0",
            "--color=yes",
        ]));
        carried.drop_console_flags(&["--color=yes", "--isatty=0"]);
        assert_eq!(
            left(&carried),
            ["--color=yes", "--color=yes", "--keep_going", "--color=yes"]
        );
        let mut labelled = invocation(&options);
        labelled.drop_console_flags(&["--color=yes", "--isatty=0"]);
        assert_eq!(
            left(&labelled),
            ["--color=yes", "--remote_header=x=y", "--keep_going"]
        );

        // A console from the trait appends its own flags, so it carried none:
        // the task's identical flags all stay.
        let mut from_trait = invocation(&ran(&["--color=yes", "--show_progress", "--keep_going"]));
        from_trait.drop_console_flags(&[]);
        assert_eq!(
            left(&from_trait),
            [
                "--color=yes",
                "--color=yes",
                "--show_progress",
                "--keep_going"
            ]
        );
    }

    /// A gated flag follows the version the rc was resolved against, which a
    /// caller may have named, without asking the running Bazel.
    #[test]
    fn a_gated_flag_follows_the_rcs_version() {
        starlark::environment::Module::with_temp_heap(|module| {
            let heap = module.heap();
            let gated = Either::Right((heap.alloc_str("--new"), heap.alloc_str(">=8.0.0")));
            let plain = Either::Left(heap.alloc_str("--plain"));
            let items = [plain, gated];
            let signals = cancellation::Signals::new();
            let at = |v: &str| semver::Version::parse(v).unwrap();
            assert_eq!(
                resolve_gated_flags(&signals, &items, &[], Some(&at("8.1.0")))
                    .unwrap()
                    .into_iter()
                    .map(|(_, f)| f)
                    .collect::<Vec<_>>(),
                ["--plain", "--new"]
            );
            assert_eq!(
                resolve_gated_flags(&signals, &items, &[], Some(&at("7.6.0")))
                    .unwrap()
                    .into_iter()
                    .map(|(_, f)| f)
                    .collect::<Vec<_>>(),
                ["--plain"]
            );
            assert_eq!(
                resolve_gated_flags(&signals, &[plain], &[], None)
                    .unwrap()
                    .into_iter()
                    .map(|(_, f)| f)
                    .collect::<Vec<_>>(),
                ["--plain"]
            );
        });
    }

    /// `bazel.redact_flags` gives one string per string, flags and
    /// `key=value` settings redacted as a screen shows them.
    #[test]
    fn redact_flags_hides_secret_named_settings() {
        let got = crate::test::eval(
            r#"bazel.redact_flags(["--define=API_TOKEN=x", "--jobs=4", "STABLE_KEY=k", "//a:b"])"#,
        )
        .repr()
        .unwrap();
        assert_eq!(
            got,
            r#"["--define=API_TOKEN=<REDACTED>", "--jobs=4", "STABLE_KEY=<REDACTED>", "//a:b"]"#
        );
    }

    /// `allow_env` widens the allowlist of env vars whose values
    /// `bazel.redact_flags` shows; a secret-named one stays hidden.
    #[test]
    fn redact_flags_takes_allow_env_patterns() {
        let got = crate::test::eval(
            r#"bazel.redact_flags(["--action_env=MY_X=1a", "--action_env=MY_TOKEN=2b", "--action_env=OTHER=3c"], allow_env = ["MY_*"])"#,
        )
        .repr()
        .unwrap();
        assert_eq!(
            got,
            r#"["--action_env=MY_X=1a", "--action_env=MY_TOKEN=<REDACTED>", "--action_env=OTHER=<REDACTED>"]"#
        );
    }

    /// Bazel's Latin-1 spelling of UTF-8 decoded, other text as it is; a
    /// `file://` URI's path decoded, none for another scheme.
    #[test]
    fn build_events_repaired_and_local_path() {
        let got = crate::test::eval(
            r#"(
    bazel.build_events.repaired("cafÃ©"),
    bazel.build_events.repaired("café"),
    bazel.build_events.local_path("file:///nowhere/a%20b.log"),
    bazel.build_events.local_path("bytestream://cache/blobs/x/1"),
)"#,
        )
        .repr()
        .unwrap();
        assert_eq!(got, r#"("caf\xe9", "caf\xe9", "/nowhere/a b.log", None)"#);
    }

    /// A `--build_event_json_file` reads as the binary stream's events; a
    /// format neither is refused.
    #[test]
    fn build_events_read_takes_a_json_stream() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bep.json");
        std::fs::write(
            &path,
            concat!(
                r#"{"id":{"actionCompleted":{"primaryOutput":"bazel-out/a","label":"//a:b"}},"action":{"success":false,"type":"Genrule","exitCode":1}}"#,
                "\n",
                r#"{"id":{"buildFinished":{}},"finished":{"exitCode":{"name":"BUILD_FAILURE","code":1}},"lastMessage":true}"#,
                "\n",
            ),
        )
        .unwrap();
        let got = crate::test::eval(&format!(
            r#"
events = bazel.build_events.read({path:?}, format = "json")
read = [(e.kind, getattr(e.payload, "type", None)) for e in events]
(read, events.complete, events.error)
"#,
            path = path.display().to_string()
        ))
        .repr()
        .unwrap();
        assert_eq!(
            got,
            r#"([("action_completed", "Genrule"), ("build_finished", None)], True, None)"#
        );
        let err = crate::test::eval(&format!(
            "bazel.build_events.read({:?}, format = \"xml\")",
            path.display().to_string()
        ))
        .repr()
        .unwrap_err()
        .to_string();
        assert!(err.contains("format must be"), "{err}");
    }

    #[test]
    fn execution_log_true_is_refused_and_names_the_iterator() {
        let err = partition_execution_log(Either::Left(true))
            .expect_err("`execution_log = True` must be refused")
            .to_string();
        assert!(
            err.contains("bazel.execution_log.iterator()"),
            "the refusal should name the replacement: {err}",
        );
    }

    #[test]
    fn execution_log_false_leaves_the_log_off() {
        let (enabled, sinks, iters) = partition_execution_log(Either::Left(false)).unwrap();
        assert!(!enabled && sinks.is_empty() && iters.is_empty());
    }

    #[test]
    fn workspace_events_true_is_refused_and_names_the_iterator() {
        let err = partition_workspace_events(Either::Left(true))
            .expect_err("`workspace_events = True` must be refused")
            .to_string();
        assert!(
            err.contains("bazel.workspace_events.iterator()"),
            "the refusal should name the replacement: {err}",
        );
    }

    #[test]
    fn workspace_events_false_leaves_the_log_off() {
        let (enabled, iters) = partition_workspace_events(Either::Left(false)).unwrap();
        assert!(!enabled && iters.is_empty());
    }

    #[test]
    fn an_empty_workspace_events_list_leaves_the_log_off() {
        let (enabled, iters) =
            partition_workspace_events(Either::Right(UnpackList { items: vec![] })).unwrap();
        assert!(!enabled && iters.is_empty());
    }
}
