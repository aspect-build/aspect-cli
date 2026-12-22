//! The `bazel.output` namespace: the stages a console pipeline is built from,
//! the processor a build captures its console with, and the lines an
//! `intercept` stage holds for the `BazelTrait.output_intercept` hooks
//! ([`TraitConsole`]). The capture and pipeline themselves are
//! [`bazel::console`].

use std::cell::RefCell;
use std::sync::mpsc;
use std::time::Duration;

use allocative::Allocative;
use bazel::console::processors::{HeldLine, Verdict};
use bazel::console::report::Style;
use bazel::console::{Config, Mode, Output, Stage};
use derive_more::Display;
use starlark::StarlarkResultExt;
use starlark::environment::{GlobalsBuilder, Methods, MethodsBuilder, MethodsStatic};
use starlark::starlark_module;
use starlark::values::dict::UnpackDictEntries;
use starlark::values::list::UnpackList;
use starlark::values::none::{NoneOr, NoneType};
use starlark::values::starlark_value_as_type::StarlarkValueAsType;
use starlark::values::{
    self, AllocValue, Heap, NoSerialize, OwnedFrozenValue, ProvidesStaticType, Trace, UnpackValue,
    Value, ValueLike, starlark_value,
};

use starlark::eval::Evaluator;

/// One `bazel.output.<stage>(...)`: a [`Stage`] as a Starlark value, for a
/// processor's `stages` or `BazelTrait.output_stages`.
#[derive(Clone, Debug, ProvidesStaticType, Display, Trace, NoSerialize, Allocative)]
#[display("<bazel.output.OutputStage {}>", stage.name())]
pub struct OutputStage {
    #[allocative(skip)]
    stage: Stage,
}

impl<'v> AllocValue<'v> for OutputStage {
    fn alloc_value(self, heap: Heap<'v>) -> Value<'v> {
        heap.alloc_complex_no_freeze(self)
    }
}

impl<'v> UnpackValue<'v> for OutputStage {
    type Error = anyhow::Error;
    fn unpack_value_impl(value: Value<'v>) -> Result<Option<Self>, Self::Error> {
        Ok(value.downcast_ref::<OutputStage>().cloned())
    }
}

#[starlark_value(type = "bazel.output.OutputStage")]
impl<'v> values::StarlarkValue<'v> for OutputStage {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attribute {
            // The constructor that made it: "collapse_similar", "drop", ...
            "name" => Some(heap.alloc_str(self.stage.name()).to_value()),
            _ => None,
        }
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        attribute == "name"
    }
}

fn stage(stage: Result<Stage, bazel::console::PatternError>) -> anyhow::Result<OutputStage> {
    Ok(OutputStage { stage: stage? })
}

/// One `[kind, capture, max]` of `bazel.output.aggregate`'s `aggregations`.
fn aggregation(
    name: &str,
    spec: &[Value],
) -> anyhow::Result<bazel::console::aggregate::Aggregation> {
    use bazel::console::aggregate::Aggregation as A;
    let text = |i: usize| spec.get(i).and_then(|v| v.unpack_str()).map(str::to_string);
    let kind = text(0).ok_or_else(|| {
        anyhow::anyhow!("aggregation {name:?}: expected [kind, capture, max], got {spec:?}")
    })?;
    let most = match kind.as_str() {
        "count" => 1,
        "count_distinct" | "first" | "last" => 2,
        _ => 3,
    };
    if spec.len() > most {
        anyhow::bail!("aggregation {name:?}: {kind} takes at most {most} items, got {spec:?}");
    }
    if spec.get(1).is_some_and(|v| v.unpack_str().is_none()) {
        anyhow::bail!("aggregation {name:?}: its capture must be a string, got {spec:?}");
    }
    let capture =
        || text(1).ok_or_else(|| anyhow::anyhow!("aggregation {name:?}: {kind} needs a capture"));
    let max = || -> anyhow::Result<usize> {
        match spec.get(2) {
            None => Ok(1000),
            Some(v) => match v.unpack_i32() {
                Some(n) if n > 0 => Ok(n as usize),
                _ => anyhow::bail!("aggregation {name:?}: max must be a positive int, got {v}"),
            },
        }
    };
    Ok(match kind.as_str() {
        "count" => A::Count,
        "unique" => A::Unique {
            capture: capture()?,
            max: max()?,
        },
        "all" => A::All {
            capture: capture()?,
            max: max()?,
        },
        "count_distinct" => A::CountDistinct {
            capture: capture()?,
        },
        "count_by" => A::CountBy {
            capture: capture()?,
            max: max()?,
        },
        "first" => A::First {
            capture: capture()?,
        },
        "last" => A::Last {
            capture: capture()?,
        },
        other => {
            const KINDS: &str = "count, unique, all, count_distinct, count_by, first, last";
            anyhow::bail!(
                "aggregation {name:?}: unknown kind {other:?}{}",
                crate::suggest::did_you_mean_then(
                    other,
                    KINDS.split(", "),
                    "; ",
                    &format!("valid: {KINDS}")
                )
            )
        }
    })
}

/// `bazel.output.processor(...)`: a [`Config`] as a Starlark value. Carries
/// configuration only, so one processor serves every attempt of a retried
/// build; each spawn builds its own pipeline from it.
#[derive(Clone, Debug, ProvidesStaticType, Display, Trace, NoSerialize, Allocative)]
#[display("<bazel.output.OutputProcessor>")]
pub struct OutputProcessor {
    #[allocative(skip)]
    config: Config,
}

impl OutputProcessor {
    pub fn config(&self) -> &Config {
        &self.config
    }
}

impl<'v> AllocValue<'v> for OutputProcessor {
    fn alloc_value(self, heap: Heap<'v>) -> Value<'v> {
        heap.alloc_complex_no_freeze(self)
    }
}

impl<'v> UnpackValue<'v> for OutputProcessor {
    type Error = anyhow::Error;
    fn unpack_value_impl(value: Value<'v>) -> Result<Option<Self>, Self::Error> {
        Ok(value.downcast_ref::<OutputProcessor>().cloned())
    }
}

#[starlark_value(type = "bazel.output.OutputProcessor")]
impl<'v> values::StarlarkValue<'v> for OutputProcessor {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attribute {
            // What is shown: `curses`, Bazel's UI as it drew it, `lines`, or
            // `none`.
            "display" => Some(
                heap.alloc_str(DisplayMode::of(&self.config).name())
                    .to_value(),
            ),
            // The `--isatty` / `--curses` (and, see `processor`, `--color`)
            // flags the capture needs.
            "flags" => Some(heap.alloc(self.config.bazel_flags())),
            // Whether it has an `intercept` stage, i.e. a build using it holds
            // lines for the `BazelTrait.output_intercept` hooks.
            "intercepts" => Some(Value::new_bool(self.config.intercepts())),
            // Whether `flags` asks bazel for colour itself.
            "color" => Some(Value::new_bool(self.config.colour)),
            // The stage names, in the order they run.
            "stages" => Some(
                heap.alloc(
                    self.config
                        .stages()
                        .iter()
                        .map(|s| s.name())
                        .collect::<Vec<_>>(),
                ),
            ),
            _ => None,
        }
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        matches!(
            attribute,
            "display" | "flags" | "intercepts" | "stages" | "color"
        )
    }
}

/// A captured line an `intercept` stage holds, as the hooks get it. Answer
/// it once with `keep()`, `replace(text)` or `drop()`; unanswered by every
/// hook, it is kept. `line` is the line's text, escape sequences stripped.
#[derive(Debug, ProvidesStaticType, Display, Trace, NoSerialize, Allocative)]
#[display("<bazel.output.InterceptedLine id={id}>")]
pub struct InterceptedLine {
    id: String,
    line: String,
    #[allocative(skip)]
    reply: RefCell<Option<mpsc::SyncSender<Verdict>>>,
}

impl InterceptedLine {
    fn new(held: HeldLine) -> Self {
        Self {
            id: held.id,
            line: held.line,
            reply: RefCell::new(Some(held.reply)),
        }
    }

    fn answer(&self, verdict: Verdict) -> anyhow::Result<NoneType> {
        let reply = self.reply.borrow_mut().take().ok_or_else(|| {
            anyhow::anyhow!("this InterceptedLine was already answered; answer each one once")
        })?;
        // A closed channel means the line already timed out and was forwarded.
        let _ = reply.send(verdict);
        Ok(NoneType)
    }

    fn answered(&self) -> bool {
        self.reply.borrow().is_none()
    }
}

impl<'v> AllocValue<'v> for InterceptedLine {
    fn alloc_value(self, heap: Heap<'v>) -> Value<'v> {
        heap.alloc_complex_no_freeze(self)
    }
}

#[starlark_value(type = "bazel.output.InterceptedLine")]
impl<'v> values::StarlarkValue<'v> for InterceptedLine {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("intercepted_line_methods", intercepted_line_methods);
        Some(RES.methods())
    }

    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attribute {
            "id" => Some(heap.alloc_str(&self.id).to_value()),
            "line" => Some(heap.alloc_str(&self.line).to_value()),
            // Whether `keep()`, `replace()` or `drop()` was called.
            "answered" => Some(Value::new_bool(self.answered())),
            _ => None,
        }
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        matches!(attribute, "id" | "line" | "answered")
    }
}

#[starlark_module]
fn intercepted_line_methods(registry: &mut MethodsBuilder) {
    /// Release the held line unchanged.
    fn keep<'v>(this: Value<'v>) -> anyhow::Result<NoneType> {
        let ev = this
            .downcast_ref_err::<InterceptedLine>()
            .into_anyhow_result()?;
        ev.answer(Verdict::Keep)
    }

    /// Forward `text` in place of the held line's text, before its original
    /// line ending; escape sequences around the text (a PTY's cursor movement
    /// and colours) are kept. `text` may contain newlines.
    fn replace<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] text: &str,
    ) -> anyhow::Result<NoneType> {
        let ev = this
            .downcast_ref_err::<InterceptedLine>()
            .into_anyhow_result()?;
        ev.answer(Verdict::Replace(text.as_bytes().to_vec()))
    }

    /// Suppress the held line, line ending included.
    fn drop<'v>(this: Value<'v>) -> anyhow::Result<NoneType> {
        let ev = this
            .downcast_ref_err::<InterceptedLine>()
            .into_anyhow_result()?;
        ev.answer(Verdict::Drop)
    }
}

/// What the run's `BazelTrait` ([`console_trait`]) says about the console:
/// the stages a build with no `output =` and no redirected stdout or stderr
/// is processed with, and the hooks every build's console calls. Read from
/// the task context the runtime records
/// ([`crate::engine::module_values::task_context`]); there is none when the
/// run has no console trait.
pub(crate) struct TraitConsole<'v> {
    pub ctx: Value<'v>,
    pub stages: Vec<Stage>,
    /// `output_display`, as set: [`DisplayMode::parse`] it.
    pub display: String,
    /// `output_progress`: rendered lines show Bazel's status line.
    pub progress: bool,
    /// `output_intercept`: `fn(ctx, line)`, answering held lines.
    pub intercept: Vec<Value<'v>>,
    /// `output_end`: `fn(ctx, build)`, once a build's console has ended.
    pub end: Vec<Value<'v>>,
    /// `output_start`: `fn(ctx)` returning more stages for a build about
    /// to start ([`TraitConsole::started`]).
    pub start: Vec<Value<'v>>,
    /// `output_frame`: `fn(ctx, build)`, every so often while a build's
    /// console is open ([`TraitConsole::framed`]).
    pub frame: Vec<Value<'v>>,
}

/// Where the console's trait is defined: `BazelTrait` as
/// `@aspect//bazel/trait.axl` exports it.
const CONSOLE_TRAIT: (&str, &str, &str) = ("aspect", "bazel/trait.axl", "BazelTrait");

/// The fields that make a trait the console's when [`CONSOLE_TRAIT`] is not
/// loaded. Others it reads (`output_progress`) are optional, so a trait need
/// not declare them.
const CONSOLE_FIELDS: [&str; 5] = [
    "output_stages",
    "output_display",
    "output_intercept",
    "output_end",
    "output_start",
];

/// The trait type whose instance configures the console of the run's
/// builds: [`CONSOLE_TRAIT`], by identity, so a user trait of the same shape
/// is never taken for it. When that module is not loaded (a run without the
/// builtins), the first loaded trait type with every [`CONSOLE_FIELDS`]
/// field, in module path order.
pub(crate) fn console_trait(loader: &crate::eval::Loader<'_>) -> Option<OwnedFrozenValue> {
    let (module, path, name) = CONSOLE_TRAIT;
    loader.loaded_export(module, path, name).or_else(|| {
        loader.find_exported_trait(|t| CONSOLE_FIELDS.iter().all(|f| t.fields.contains_key(*f)))
    })
}

impl<'v> TraitConsole<'v> {
    pub(crate) fn of(eval: &Evaluator<'v, '_, '_>) -> Option<TraitConsole<'v>> {
        let ctx = crate::engine::module_values::task_context(eval)?;
        let task_ctx = ctx.downcast_ref::<crate::engine::task_context::TaskContext>()?;
        let heap = eval.heap();
        let instance = task_ctx.traits.at(task_ctx.console_trait?, heap).ok()?;
        let field = |name: &str| instance.get_attr(name, heap).ok().flatten();
        let list = |name: &str| -> Vec<Value<'v>> {
            field(name)
                .and_then(|v| v.iterate(heap).ok().map(|it| it.collect()))
                .unwrap_or_default()
        };
        Some(TraitConsole {
            ctx,
            stages: list("output_stages")
                .into_iter()
                .filter_map(|v| v.downcast_ref::<OutputStage>().map(|s| s.stage.clone()))
                .collect(),
            display: field("output_display")
                .and_then(|v| v.unpack_str().map(str::to_string))
                .unwrap_or_else(|| "auto".to_string()),
            progress: field("output_progress")
                .and_then(|v| v.unpack_bool())
                .unwrap_or(true),
            intercept: list("output_intercept"),
            end: list("output_end"),
            start: list("output_start"),
            frame: list("output_frame"),
        })
    }

    /// The stages the `start` hooks return for a build about to start, read
    /// then rather than when the trait was configured, so they reflect
    /// whatever every feature and config set.
    pub(crate) fn started(&self, eval: &mut Evaluator<'v, '_, '_>) -> anyhow::Result<Vec<Stage>> {
        let mut stages = vec![];
        for hook in &self.start {
            let got = eval
                .eval_function(*hook, &[self.ctx], &[])
                .map_err(starlark::Error::into_anyhow)?;
            if got.is_none() {
                continue;
            }
            for v in got
                .iterate(eval.heap())
                .map_err(starlark::Error::into_anyhow)?
            {
                let stage = v.downcast_ref::<OutputStage>().ok_or_else(|| {
                    anyhow::anyhow!(
                        "a `BazelTrait.output_start` hook returned {}, not a `bazel.output` stage",
                        v.get_type()
                    )
                })?;
                stages.push(stage.stage.clone());
            }
        }
        Ok(stages)
    }

    /// Offer `held` to the `intercept` hooks in order until one answers;
    /// keep it when none does.
    pub(crate) fn answer(
        &self,
        held: HeldLine,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<()> {
        let line = eval.heap().alloc(InterceptedLine::new(held));
        let held = line
            .downcast_ref::<InterceptedLine>()
            .expect("allocated above");
        for hook in &self.intercept {
            if let Err(e) = eval.eval_function(*hook, &[self.ctx, line], &[]) {
                // The reply lives as long as the heap does: unanswered, the
                // line would wait out its whole timeout.
                if !held.answered() {
                    held.answer(Verdict::Keep)?;
                }
                return Err(e.into_anyhow());
            }
            if held.answered() {
                return Ok(());
            }
        }
        held.answer(Verdict::Keep)?;
        Ok(())
    }

    /// Call the `frame` hooks with `build`.
    pub(crate) fn framed(
        &self,
        build: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<()> {
        for hook in &self.frame {
            eval.eval_function(*hook, &[self.ctx, build], &[])
                .map_err(starlark::Error::into_anyhow)?;
        }
        Ok(())
    }

    /// Call the `end` hooks with `build`.
    pub(crate) fn ended(
        &self,
        build: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<()> {
        for hook in &self.end {
            eval.eval_function(*hook, &[self.ctx, build], &[])
                .map_err(starlark::Error::into_anyhow)?;
        }
        Ok(())
    }
}

/// How often rendered lines show Bazel's status line, with `progress`.
const STATUS_EVERY: Duration = Duration::from_secs(5);

/// What a console processor is made from: `processor(...)`'s arguments, and
/// what a build without `output =` or a redirect takes from the trait and
/// the user's flags.
pub(crate) struct ProcessorSettings {
    /// What is shown; the user's `--curses` already applied
    /// ([`DisplayMode::unless_user_chose`]).
    pub display: DisplayMode,
    pub stages: Vec<Stage>,
    /// Ask Bazel for colour; None asks.
    pub colour: Option<bool>,
    /// The user's own `--color`; None: colour shows on a terminal.
    pub show_colour: Option<bool>,
    /// In rendered lines, Bazel's status line every few seconds.
    pub progress: bool,
    /// The run's theme ([`crate::engine::store::Env::theme`]): the colours
    /// of the console's own lines and links, and of Bazel's as it shows them.
    pub palette: std::sync::Arc<aspect_theme::Palette>,
}

/// The console processor `processor(...)` makes; see its docs.
pub(crate) fn processor_config(s: ProcessorSettings) -> Config {
    // As they were before a screen a feature holds captured them.
    let stderr_tty = crate::engine::stderr_is_terminal();
    let curses_out = match s.display {
        DisplayMode::Curses => true,
        DisplayMode::Lines | DisplayMode::None => false,
        DisplayMode::Auto => crate::engine::stdout_is_terminal() && stderr_tty,
    };
    let style = if crate::color::console_supports_color() {
        Style::themed(&s.palette)
    } else {
        Style::default()
    };
    // Curses always: its redraw after every message is what ends an action's
    // output for the stages. The output then follows the destination.
    // Where its raw log goes is the build's to say, at its spawn.
    let mut config = Config::new(Mode::Pty, s.stages, style);
    // Through a PTY wherever stderr is a terminal and curses or nothing is
    // shown: Bazel lists its running actions only on a terminal, and a
    // feature drawing its own screen wants them. With nothing shown, also
    // where a screen elsewhere gives the size (a full screen running this
    // build's task as its child, its terminal this process's controlling
    // one, or `COLUMNS` and `LINES`); never with no terminal at all, as on
    // CI, where a PTY would have no size.
    let hidden = s.display == DisplayMode::None;
    config.pty = (curses_out || hidden)
        && (stderr_tty || (hidden && bazel::console::capture::has_terminal_size()));
    config.output = if s.display == DisplayMode::None {
        Output::Hidden
    } else if curses_out {
        Output::AsWritten
    } else {
        Output::Lines {
            status_every: s.progress.then_some(STATUS_EVERY),
        }
    };
    // Colour lets the stages tell bazel's messages from tool output; what is
    // shown keeps it as the user asked, else as the CLI's own lines do
    // (`crate::color`).
    config.colour = s.colour.unwrap_or(true);
    config.user_colour = s.show_colour;
    config.strip_colour = !s
        .show_colour
        .unwrap_or_else(crate::color::console_supports_color);
    config.palette = Some(s.palette);
    // Clickable paths and URLs for a person at a terminal
    // (`crate::out::terminal_links`). A relative path is the workspace's,
    // as Bazel writes its own, else from where the task runs, as
    // `relativize_paths` writes them.
    config.link_format = crate::out::link_format();
    config.link_text = crate::out::links_as_text();
    config.links = crate::out::terminal_links()
        .then(|| std::env::current_dir().ok())
        .flatten()
        .map(|cwd| {
            let root = crate::project_root::find_bazel_root(&cwd).filter(|r| *r != cwd);
            root.into_iter().chain([cwd]).collect()
        });
    config
}

/// What a console processor shows. `Auto` is resolved when the processor is
/// made, so a processor's own is `Curses`, `Lines` or `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DisplayMode {
    /// `curses` when this process's stdout and stderr are both terminals,
    /// else `lines`.
    Auto,
    /// Bazel's curses UI, as it drew it.
    Curses,
    /// Plain lines rendered from it.
    Lines,
    /// Nothing: a feature draws the screen itself, from `build.output_feed()`.
    None,
}

impl DisplayMode {
    pub(crate) const NAMES: &str = "auto, curses, lines, none";

    pub(crate) fn parse(name: &str) -> anyhow::Result<DisplayMode> {
        Ok(match name {
            "auto" => DisplayMode::Auto,
            "curses" => DisplayMode::Curses,
            "lines" => DisplayMode::Lines,
            "none" => DisplayMode::None,
            other => anyhow::bail!(
                "unknown console display {other:?}{}",
                crate::suggest::did_you_mean_then(
                    other,
                    DisplayMode::NAMES.split(", "),
                    "; ",
                    &format!("expected one of {}", DisplayMode::NAMES)
                )
            ),
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            DisplayMode::Auto => "auto",
            DisplayMode::Curses => "curses",
            DisplayMode::Lines => "lines",
            DisplayMode::None => "none",
        }
    }

    /// What `config` shows.
    fn of(config: &Config) -> DisplayMode {
        match config.output {
            Output::AsWritten => DisplayMode::Curses,
            Output::Lines { .. } => DisplayMode::Lines,
            Output::Hidden => DisplayMode::None,
        }
    }

    /// The user's own `--curses`, when `flags` give one for `command`,
    /// else `self`; plain lines whatever it says when they turned progress
    /// off (`--noshow_progress`), as the capture asks Bazel for it and its
    /// curses UI would show what they turned off. Not for `None`: a feature
    /// drawing the screen itself has it.
    pub(crate) fn unless_user_chose(self, flags: &[String], command: &str) -> DisplayMode {
        if self == DisplayMode::None {
            return self;
        }
        if user_choice(flags, "show_progress", command) == Some(false) {
            return DisplayMode::Lines;
        }
        match user_choice(flags, "curses", command) {
            Some(true) => DisplayMode::Curses,
            Some(false) => DisplayMode::Lines,
            None => self,
        }
    }
}

/// The user's own choice of a tri-state flag such as `--curses` or `--color`
/// in `flags` for `command`, the last word on it as Bazel takes it
/// ([`bazel::rc::last_word`]: the command line over an rc entry the CLI
/// restated as `--default_override`, a command's section over `common`, the
/// last of each): the bare flag, `--no<name>`, or a value as Bazel's
/// converter reads it ([`bazel::rc::bool_token`]); None when unset or
/// `auto`.
pub(crate) fn user_choice(flags: &[String], name: &str, command: &str) -> Option<bool> {
    let flag = format!("--{name}");
    bazel::rc::last_word(flags, command, |token| {
        bazel::rc::bool_token(token, &flag).map(|word| word.ok())
    })
    .flatten()
}

/// The user's own `--show_progress_rate_limit` in `flags` for `command`, as
/// Bazel takes it ([`bazel::rc::last_flag_value`]: the command line over an
/// rc entry, `--config` expansions included, the last of each), in seconds;
/// None for none, or for a value that is no number of seconds.
pub(crate) fn user_progress_rate(flags: &[String], command: &str) -> Option<Duration> {
    bazel::rc::last_flag_value(flags, "--show_progress_rate_limit", command)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .and_then(|secs| Duration::try_from_secs_f64(secs).ok())
}

/// Pace `config`'s plain lines to the user's `--show_progress_rate_limit` in
/// `user_flags` for `command`, the flags before the capture's own
/// (`bazel::console::PROGRESS_RATE_FLAG` among them), so the status line a
/// user sees comes no more often than they asked.
pub(crate) fn pace_to_user(config: &mut Config, user_flags: &[String], command: &str) {
    if let Some(rate) = user_progress_rate(user_flags, command) {
        config.pace_status(rate);
    }
}

/// The errors `observations` collected for the failure summary, as AXL
/// reads them (`build.output_collected_errors()`): `{"blocks": [{"kind",
/// "text", "body_len", "last_line"}], "not_built": [{"message", "body",
/// "left_out"}], "not_built_not_kept": n, "not_kept": n, "froms_not_kept":
/// n, "stdout": bool, "color": bool, "relay_cap": n | None}`, each block
/// whose first line is an `ERROR:` (an `error`, or a `tail` that is Bazel's
/// next message) with that line's `location`, `message`, `coloured`,
/// `boilerplate` and `body` too ([`ErrorHeader`]), and each of Bazel's
/// warnings that a top-level target will not be built that has lines of its
/// own other than a placeholder cause ([`NotBuilt`]); None before the
/// console has ended or without a `collect_errors()` stage.
///
/// [`ErrorHeader`]: bazel::console::processors::ErrorHeader
/// [`NotBuilt`]: bazel::console::processors::NotBuilt
pub(crate) fn collected_errors(
    observations: &bazel::console::processors::Observations,
) -> Option<serde_json::Value> {
    let kept = observations.collected_errors()?;
    let blocks: Vec<serde_json::Value> = kept
        .blocks
        .iter()
        .map(|b| {
            let mut block = serde_json::json!({"kind": b.kind.as_str(), "text": b.text, "body_len": b.body_len, "last_line": b.last_line});
            if let Some(h) = b.error_header() {
                block["location"] = h.location.into();
                block["message"] = h.message.into();
                block["coloured"] = h.coloured.into();
                block["boilerplate"] = h.boilerplate.into();
                block["body"] = h.body.into();
            }
            block
        })
        .collect();
    let not_built: Vec<serde_json::Value> = kept
        .not_built
        .iter()
        .map(|w| serde_json::json!({"message": w.message, "body": w.body, "left_out": w.left_out}))
        .collect();
    Some(serde_json::json!({
        "blocks": blocks,
        "not_built": not_built,
        "not_built_not_kept": kept.not_built_not_kept,
        "not_kept": kept.not_kept,
        "froms_not_kept": kept.froms_not_kept,
        "stdout": observations.stdout_shared(),
        "color": kept.color,
        "relay_cap": kept.relay_cap,
    }))
}

#[starlark_module]
pub(crate) fn register_output(globals: &mut GlobalsBuilder) {
    const OutputProcessor: StarlarkValueAsType<OutputProcessor> = StarlarkValueAsType::new();
    const InterceptedLine: StarlarkValueAsType<InterceptedLine> = StarlarkValueAsType::new();

    const OutputStage: StarlarkValueAsType<OutputStage> = StarlarkValueAsType::new();

    /// A console processor. Pass it as `output =` to `ctx.bazel.build` or
    /// `ctx.bazel.test`: the client's stderr is then captured, run through
    /// `stages` and forwarded to this process's stderr, instead of being
    /// inherited. A build given none, and redirecting neither stdout nor
    /// stderr, is processed with the task's `BazelTrait.output_stages`, when
    /// it has any.
    ///
    /// Bazel is always asked for its curses UI (`--curses=yes`), and for
    /// colour unless `color = False`:
    /// its redraw after every message is what ends an action's output, and
    /// its colour is what tells its messages from the output, so the stages
    /// can tell them apart in any build. What is shown then follows the
    /// destination: the curses UI as Bazel drew it, or plain lines,
    /// the progress area it drew and erased left out (with `progress`, its
    /// status line every few seconds). Colour shows as `show_color` says.
    /// A build given it appends `processor.flags` after its own, so they win
    /// (`--isatty`, `--curses=yes`, `--color=yes` unless `color = False`,
    /// `--show_progress`;
    /// they assume the build's stdout is inherited); the user's `--curses`
    /// and `--color` are what `display` and `show_color` are for.
    ///
    /// Stages run in a fixed order of kinds, whatever order they are listed
    /// in, and in list order within a kind: `intercept`, then
    /// `rewrite`/`relativize_paths`, then `observe`/`aggregate`/`fatal`, then
    /// `drop`, then `recap_errors`, then `collapse_similar`, then
    /// `collapse_repeats`. Intercept hooks so answer each line as Bazel
    /// wrote it; observers (and the tip rules on them) see every line as it
    /// is shown, redacted, before `drop` or a collapser hides any (a line an
    /// intercept hook drops is gone before they run); and a collapser folds
    /// what is left to show. Patterns use
    /// [regex](https://docs.rs/regex) syntax and match a line's text with
    /// escape sequences and a `--show_timestamps` prefix stripped.
    ///
    /// A processor with a stage that changes what is shown keeps the console
    /// as Bazel wrote it (its stderr, and its stdout when the two are one
    /// file) in a raw log (`build.output_log`), and ends the
    /// console with a summary naming it: how many lines were hidden, and for
    /// each kind `collapse_similar` folded, a file beside the log with every
    /// message of that kind. On a terminal those paths are links, as are
    /// the URLs and the paths to files that exist in Bazel's lines and the
    /// recap, but for a coding agent reading the console (its environment
    /// set), a CI job, or `TERM=dumb`. The log is
    /// `console.log` in the Bazel invocation's folder in the task's history,
    /// with the folded kinds' `console.collapsed-<n>.log` beside it, kept and
    /// pruned as the rest of the history is. Without a history folder they go
    /// to a private temp folder (`aspect-console-*`): kept where the history
    /// could not be written; for a task that keeps no history, kept when the
    /// build failed or the console hid lines or named the log, and otherwise
    /// removed when the task ends and named nowhere (`build.output_log_kept`).
    /// `aspect gc` sweeps temp ones a week old. It holds whatever a stage
    /// redacted, so it and its files are readable by their owner only.
    ///
    /// # Arguments
    /// * `display` - What is shown: `curses`, Bazel's curses UI as it drew
    ///   it; `lines`, plain lines rendered from it; `none`, nothing, for a
    ///   feature that draws the screen itself from `build.output_feed()` (Bazel's
    ///   stdout, when it shares stderr's terminal, goes only to the feed too); or
    ///   `auto` (the default), `curses` when this process's stdout and stderr
    ///   are both terminals. Pass `curses` or `lines` for the user's
    ///   `--curses` when they gave one: it is their choice of what they see.
    ///   Captured through a PTY when stderr is a terminal and curses or
    ///   nothing is shown, or nothing is and a terminal or `COLUMNS` and
    ///   `LINES` give its size, otherwise a pipe. The processor's own `display` is
    ///   the resolved `curses`, `lines` or `none`.
    /// * `stages` - `bazel.output.<stage>(...)` values.
    /// * `color` - Ask Bazel for colour (`--color=yes` in `flags`). Default
    ///   True; for a build whose stdout is not inherited, pass False and
    ///   `display = "lines"`: nothing strips colour from that stdout, and a PTY
    ///   would have Bazel colour it too.
    /// * `show_color` - Whether what is shown keeps colour: the user's own
    ///   `--color`, when they gave one. Defaults to whether the CLI's own
    ///   lines on stderr (and, for a separate stdout, on stdout) carry
    ///   colour: `NO_COLOR`, `CLICOLOR_FORCE`, `CLICOLOR` and `TERM` as
    ///   clap reads them, on a terminal or a CI log that renders it.
    /// * `progress` - In plain lines, show Bazel's status line (`[n / m] …`)
    ///   every few seconds, or at the user's own `--show_progress_rate_limit`
    ///   where that is rarer. Default True; the agent profile passes False.
    ///
    /// **Example**
    ///
    /// ```python
    /// processor = bazel.output.processor(stages = [
    ///     bazel.output.relativize_paths(root = ctx.std.env.bazel_root_dir()),
    ///     bazel.output.collapse_similar(),
    ///     bazel.output.fatal([r"Server terminated abruptly"]),
    /// ])
    /// build = ctx.bazel.build("//...", output = processor)
    /// status = build.wait()
    /// if build.output_fatal:
    ///     print("bazel server died: " + build.output_fatal_line)
    /// ```
    fn processor<'v>(
        #[starlark(require = named, default = "auto")] display: &str,
        #[starlark(require = named, default = UnpackList::default())] stages: UnpackList<
            OutputStage,
        >,
        #[starlark(require = named, default = NoneOr::None)] color: NoneOr<bool>,
        #[starlark(require = named, default = NoneOr::None)] show_color: NoneOr<bool>,
        #[starlark(require = named, default = true)] progress: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<OutputProcessor> {
        let config = processor_config(ProcessorSettings {
            display: DisplayMode::parse(display)?,
            stages: stages.items.into_iter().map(|s| s.stage).collect(),
            colour: color.into_option(),
            show_colour: show_color.into_option(),
            progress,
            palette: crate::theme::shown(
                crate::engine::store::Env::from_eval(eval)?,
                show_color.into_option(),
            ),
        });
        Ok(OutputProcessor { config })
    }

    /// Why `pattern` is not a valid regex for a stage, or None when it is: for
    /// a caller that would rather warn about a bad pattern than fail.
    fn pattern_error(#[starlark(require = pos)] pattern: &str) -> anyhow::Result<NoneOr<String>> {
        Ok(match bazel::console::compile(pattern, pattern) {
            Ok(_) => NoneOr::None,
            Err(e) => NoneOr::Other(e.to_string()),
        })
    }

    /// The named groups of `pattern`, a valid regex, in order: the captures
    /// an `aggregate` stage can group by or aggregate. Fails on a pattern
    /// that does not compile.
    fn pattern_groups(#[starlark(require = pos)] pattern: &str) -> anyhow::Result<Vec<String>> {
        let re = bazel::console::compile(pattern, pattern)?;
        Ok(re.capture_names().flatten().map(str::to_string).collect())
    }

    /// Whether `pattern` matches `line` as a stage would match it: against
    /// the line's text with escape sequences stripped. Fails on a pattern that
    /// does not compile. For checking a pattern against a line it is meant for.
    fn pattern_matches(
        #[starlark(require = pos)] pattern: &str,
        #[starlark(require = pos)] line: &str,
    ) -> anyhow::Result<bool> {
        let re = bazel::console::compile(pattern, pattern)?;
        Ok(re.is_match(&bazel::console::ansi::text(line.as_bytes())))
    }

    /// Each of `lines` (escape sequences stripped) read as
    /// `build.output_feed()` reads its lines, in order from a fresh start,
    /// for lines that are no build's feed (the CLI's own, a log being
    /// viewed): `{"kinds": [...], "bazel": [...]}`, each line's kind
    /// (`error`, `warning` or ``) and whether it is one of Bazel's own,
    /// `colours` the lines as written, colour kept, where known.
    fn line_kinds<'v>(
        #[starlark(require = pos)] lines: UnpackList<String>,
        #[starlark(require = named, default = NoneOr::None)] colours: NoneOr<UnpackList<String>>,
        heap: starlark::values::Heap<'v>,
    ) -> anyhow::Result<starlark::values::Value<'v>> {
        let colours = colours.into_option().map(|c| c.items).unwrap_or_default();
        let mut carried = bazel::console::feed::Kinds::default();
        let mut kinds = Vec::with_capacity(lines.items.len());
        let mut own = Vec::with_capacity(lines.items.len());
        for (i, line) in lines.items.iter().enumerate() {
            kinds.push(carried.kind(line));
            own.push(bazel::console::feed::Kinds::bazel(
                line,
                colours.get(i).map_or(line.as_str(), String::as_str),
            ));
        }
        Ok(heap.alloc(serde_json::json!({"kinds": kinds, "bazel": own})))
    }

    /// Record each line matching a `{id: regex}` pattern as an `(id, line)`
    /// hit in `build.output_matches()`, during or after the build (at most
    /// 1024 hits, though each id's first is always kept; lines cut to 2048
    /// bytes). Like `aggregate` and `fatal`, it never sees a row of Bazel's
    /// progress UI, in any mode: curses redraws those (one would match on
    /// every redraw), and they say nothing a message does not. An action's
    /// output shaped like progress is matched.
    fn observe(
        #[starlark(require = pos)] patterns: UnpackDictEntries<String, String>,
    ) -> anyhow::Result<OutputStage> {
        stage(Stage::observe(patterns.entries))
    }

    /// Aggregate the lines `pattern` matches, for `build.output_aggregates()`:
    /// exact over every line, with memory bounded whatever the console's
    /// size. Matches split into groups by the values of the `group_by`
    /// named captures (one group without), each counted, with
    /// `aggregations`, `{name: [kind, capture, max]}`, over a named capture
    /// or `"line"`, the whole line:
    ///
    /// * `["count"]`: the group's matches.
    /// * `["unique", capture, max]`: distinct values, first seen first, up
    ///   to `max` (default 1000).
    /// * `["all", capture, max]`: every value, repeats included, up to `max`.
    /// * `["count_distinct", capture]`: how many distinct values.
    /// * `["count_by", capture, max]`: each value and its matches, most
    ///   first: the first `max` distinct values seen, each counted exactly.
    /// * `["first", capture]`, `["last", capture]`: one value.
    ///
    /// A list that stopped at its `max` is named in the group's
    /// `truncated`. At most `max_groups` groups are kept (the matches of
    /// the rest are counted in `dropped_matches`), and the first `samples`
    /// matches of the kept groups as they were, with their captures (at
    /// most 10000). Values are cut to 1024 bytes. A capture the pattern
    /// does not name fails, as does a named group `line`, which would hide
    /// the whole line. Bazel's progress UI is never matched (see
    /// `observe`).
    fn aggregate<'v>(
        #[starlark(require = pos)] id: &str,
        #[starlark(require = pos)] pattern: &str,
        #[starlark(require = named, default = UnpackList::default())] group_by: UnpackList<String>,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        aggregations: UnpackDictEntries<String, UnpackList<Value<'v>>>,
        #[starlark(require = named, default = 20)] samples: i32,
        #[starlark(require = named, default = 100)] max_groups: i32,
    ) -> anyhow::Result<OutputStage> {
        let mut aggs = vec![];
        for (name, spec) in aggregations.entries {
            aggs.push((name.clone(), aggregation(&name, &spec.items)?));
        }
        if samples < 0 || max_groups < 1 {
            anyhow::bail!(
                "aggregate {id:?}: samples must be >= 0 and max_groups >= 1, got {samples} and {max_groups}"
            );
        }
        let spec = bazel::console::aggregate::Spec::new(
            id.to_string(),
            pattern,
            group_by.items,
            aggs,
            samples as usize,
            max_groups as usize,
        )?;
        Ok(OutputStage {
            stage: Stage::Aggregate(Box::new(spec)),
        })
    }

    /// Latch `build.output_fatal` on the first line matching one of
    /// `patterns`, keeping it in `build.output_fatal_line`: a server that
    /// died, say. `build.output_idle_ms` complements it for a silent stall.
    fn fatal(
        #[starlark(require = pos)] patterns: UnpackList<String>,
    ) -> anyhow::Result<OutputStage> {
        stage(Stage::fatal(patterns.items))
    }

    /// Hold each line matching a `{id: regex}` pattern, not yet shown, for
    /// the `BazelTrait.output_intercept` hooks, `fn(ctx, line)`, to answer
    /// with `line.keep()`, `line.replace(text)` or `line.drop()`. Each line
    /// goes to the hooks in order until one answers; a line none answers is
    /// kept. A build with this stage and no hooks fails to start.
    ///
    /// Everything after a held line waits behind it. The runtime runs the
    /// hooks inside the build's `wait()`, and whenever the task calls
    /// `build.run_output_hooks()` (the `build`/`test` handles do, for every
    /// build event), so hooks must be quick. A line no hook has answered
    /// after `timeout_ms` is shown unchanged and its hook's later answer
    /// ignored: the stage fails open, so a slow hook never stalls Bazel for
    /// long, and a pattern meant to redact belongs in `rewrite`, which never
    /// holds a line. Where curses is shown, the rows of Bazel's live progress
    /// area are never held: curses redraws them, and one dropped or made
    /// taller would make it erase real output. In plain lines the stages
    /// never see that area.
    fn intercept(
        #[starlark(require = pos)] patterns: UnpackDictEntries<String, String>,
        #[starlark(require = named, default = 1000)] timeout_ms: i32,
    ) -> anyhow::Result<OutputStage> {
        if timeout_ms <= 0 {
            anyhow::bail!("timeout_ms must be > 0, got {timeout_ms}");
        }
        stage(Stage::intercept(
            patterns.entries,
            Duration::from_millis(timeout_ms as u64),
        ))
    }

    /// Replace every match of `pattern` in a line with `replacement`, in
    /// which `$1` and `${name}` expand to capture groups. Unlike the other
    /// patterns, `pattern` sees the line's escape sequences too. It sees the
    /// line as the stages before it left it: after `intercept`, and after any
    /// earlier `rewrite`/`relativize_paths`, whose paths are OSC 8 links on
    /// a terminal. Where curses is shown, a row of Bazel's live progress area
    /// stays one row: newlines in the result become spaces, and one longer
    /// than Bazel wrote is cut to that width. In plain lines the stages never
    /// see that area.
    ///
    /// Colours are the theme's, not a stage's to change: with the
    /// `theme.bazel_colors` setting `theme` (the default), Bazel's labels and
    /// progress are recoloured before any stage runs, so a `pattern` matching Bazel's own
    /// codes (`\x1b[35mWARNING`) sees the theme's instead. Set colours by
    /// overriding roles (`ctx.theme.roles` in a `config.axl`, `"theme":
    /// {"roles": …}` in `~/.aspect/config.json`; see `docs/themes.md`).
    fn rewrite(
        #[starlark(require = pos)] pattern: &str,
        #[starlark(require = pos)] replacement: &str,
    ) -> anyhow::Result<OutputStage> {
        stage(Stage::rewrite(pattern, replacement.to_string()))
    }

    /// Shorten paths: a sandbox path becomes the workspace path it mirrors
    /// (`bazel-out/...`, `src/...`), as does an execroot path to a source
    /// file, and so does a path under `root`, the workspace directory; each
    /// is written relative to `cwd` (default `root`), or absolute when `cwd`
    /// is outside the workspace. An execroot path into `bazel-out/` or
    /// `external/` stays absolute, since that is where it exists. On a
    /// terminal each path made relative is a link to the file it names.
    fn relativize_paths(
        #[starlark(require = named, default = NoneOr::None)] root: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] cwd: NoneOr<String>,
    ) -> anyhow::Result<OutputStage> {
        Ok(OutputStage {
            stage: Stage::RelativizePaths {
                root: root.into_option(),
                cwd: cwd.into_option(),
            },
        })
    }

    /// Hide each of Bazel's messages whose first line matches one of
    /// `patterns`, with the indented lines right under it. Only a message's
    /// first line is matched, never a line of an action's or a test's
    /// output, nor a header that opens one (`INFO: From …`, an action's
    /// `ERROR:`). Where curses is shown, its progress area and blank lines
    /// are never hidden; in plain lines the stages never see that area.
    fn drop(
        #[starlark(require = pos)] patterns: UnpackList<String>,
    ) -> anyhow::Result<OutputStage> {
        stage(Stage::drop(patterns.items))
    }

    /// Repeat the first `max` distinct `ERROR:` lines once the console ends,
    /// when at least `after` lines followed the first error, enough to have
    /// scrolled it away (blank and progress lines do not count; 0 always
    /// recaps). Bazel's closing lines, `Build did NOT complete
    /// successfully`, `Build failed. Not running tests` and `command
    /// succeeded, but …`, are never repeated.
    ///
    /// With `summary = True` it writes nothing: a failure summary tells the
    /// errors instead (the Console feature's reads Bazel's build events and,
    /// through a `collect_errors()` stage, `build.output_collected_errors()`),
    /// and the end of the console leaves naming Bazel's raw log to that
    /// summary.
    fn recap_errors(
        #[starlark(require = named, default = bazel::console::report::RECAP_MAX as i32)] max: i32,
        #[starlark(require = named, default = bazel::console::report::RECAP_AFTER_RECORDS as i32)]
        after: i32,
        #[starlark(require = named, default = false)] summary: bool,
    ) -> anyhow::Result<OutputStage> {
        if max <= 0 {
            anyhow::bail!("max must be > 0, got {max}");
        }
        if after < 0 {
            anyhow::bail!("after must be >= 0, got {after}");
        }
        Ok(OutputStage {
            stage: if summary {
                Stage::RecapInSummary
            } else {
                Stage::RecapErrors {
                    max: max as usize,
                    after: after as usize,
                }
            },
        })
    }

    /// Collect, for the failure summary and the TUI, Bazel's own
    /// `ERROR:` messages and what may be an action's held last line, as
    /// Bazel wrote them, of each action's `INFO: From` output its header,
    /// its body's length (`body_len`) and its last line (`last_line`), and
    /// Bazel's warnings that a top-level target will not be built with the
    /// lines that say why (`not_built`): `build.output_collected_errors()`.
    /// It writes nothing and changes nothing shown; however many are added,
    /// one collects.
    fn collect_errors() -> anyhow::Result<OutputStage> {
        Ok(OutputStage {
            stage: Stage::CollectErrors,
        })
    }

    /// The collected errors of a console `text` written as Bazel would
    /// write it (through a PTY unless `pty = False`), as a
    /// `collect_errors()` stage keeps them and `build.output_collected_errors()`
    /// gives them for a build's: for a test that replays a recorded console.
    /// `stdout` is what they give as whether the console carried Bazel's
    /// stdout too, and `relay_cap` the build's
    /// `--experimental_ui_max_stdouterr_bytes` (Bazel's default when not
    /// given; -1 for no limit). Private to the builtins' tests.
    fn _collected_errors<'v>(
        #[starlark(require = pos)] text: &str,
        #[starlark(require = named, default = true)] pty: bool,
        #[starlark(require = named, default = false)] stdout: bool,
        #[starlark(require = named, default = bazel::console::report::BAZEL_UI_MAX_STDOUTERR_BYTES as i64)]
        relay_cap: i64,
        heap: starlark::values::Heap<'v>,
    ) -> anyhow::Result<starlark::values::Value<'v>> {
        let mode = if pty { Mode::Pty } else { Mode::Pipe };
        let mut config = Config::new(mode, vec![Stage::CollectErrors], Style::default());
        config.relay_cap = u64::try_from(relay_cap).ok();
        let mut pipeline = config.pipeline();
        let mut forwarder = bazel::console::forward::Forwarder::spawn(
            Box::new(std::io::Cursor::new(text.as_bytes().to_vec())),
            Box::new(std::io::sink()),
            std::mem::take(&mut pipeline.chain),
        )?;
        forwarder.join()?;
        pipeline.observations.set_stdout_shared(stdout);
        Ok(heap.alloc(collected_errors(&pipeline.observations).unwrap_or(serde_json::Value::Null)))
    }

    /// Fold each run of identical lines into the first plus a `(last line
    /// repeated N more times)` line. Unlike the other hiding stages it folds
    /// any line, an action's or a test's output included, comparing text
    /// with colour and a `--show_timestamps` prefix left out. It never folds
    /// a blank line, a row of Bazel's progress area or its status line (so a
    /// stalled build still shows it is alive), nor a line a tool redraws in
    /// place, nor, on a terminal, a spinner's frame. Where curses is shown,
    /// the count goes just before the progress area curses draws after the
    /// run, never inside the area or its erase; before a tool redrawing its
    /// own lines, the copies are written out instead, and nothing folds after
    /// one until Bazel's next progress row.
    fn collapse_repeats() -> anyhow::Result<OutputStage> {
        Ok(OutputStage {
            stage: Stage::CollapseRepeats,
        })
    }

    /// Show the first of Bazel's messages of each kind and hide the rest,
    /// with the indented lines right under them; the summary at the end of
    /// the console counts what each kind hid. Like `drop`, it only ever
    /// matches a message's first line, never action or test output nor a
    /// header that opens one (`INFO: From …`).
    ///
    /// # Arguments
    /// * `severities` - Messages of these severities (`WARNING: ...`) are
    ///   alike when they differ only in labels, paths, numbers, hashes and
    ///   quoted text.
    ///   The default, `WARNING` alone, leaves a Starlark `print()` (`DEBUG`)
    ///   whole: its values differ, and so may the lines under it.
    /// * `groups` - `{id: regex}`: every message matching a group's pattern
    ///   is of that kind, whatever its severity. Checked first.
    fn collapse_similar(
        #[starlark(require = named, default = UnpackList { items: vec!["WARNING".to_string()] })]
        severities: UnpackList<String>,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        groups: UnpackDictEntries<String, String>,
    ) -> anyhow::Result<OutputStage> {
        stage(Stage::collapse_similar(severities.items, groups.entries))
    }
}

#[cfg(all(test, unix))]
mod tests {
    //! `output =` end to end through the basil fake bazel, which writes a
    //! scenario's console lines to its stderr.

    use std::time::Duration;

    /// Run `body` as a task's implementation, failing instead of hanging.
    /// `HISTORY` in it names a fresh directory, the task's history root, where
    /// raw logs go.
    fn run(body: &str) -> anyhow::Result<Option<u8>> {
        let logs = tempfile::tempdir().expect("temp dir");
        let root = logs.path().to_path_buf();
        let body = body.replace("HISTORY", &root.display().to_string());
        let script = format!("def _impl(ctx):\n{body}\nTest = task(implementation = _impl)\n");
        crate::test::with_timeout(Duration::from_secs(60), move || {
            crate::test::eval(&script)
                .with_fake_bazel()
                .with_history(root)
                .run_task(0)
        })
        .expect("the task hung")
    }

    /// A trait with the builtin one's console fields, which the runtime
    /// finds by them when the builtin module is not loaded.
    const TRAIT: &str = r#"
BazelTrait = trait(
    output_stages = attr(list, default = []),
    output_display = attr(str, default = "auto"),
    output_intercept = attr(list, default = []),
    output_end = attr(list, default = []),
    output_start = attr(list, default = []),
    output_frame = attr(list, default = []),
)
"#;

    /// Run `body` as the implementation of a task with that trait, after
    /// `prelude` at the top level; `t` in `body` is the task's instance.
    fn run_with_trait(prelude: &str, body: &str) -> anyhow::Result<Option<u8>> {
        let logs = tempfile::tempdir().expect("temp dir");
        let root = logs.path().to_path_buf();
        let body = body.replace("HISTORY", &root.display().to_string());
        let script = format!(
            "{TRAIT}\n{prelude}\ndef _impl(ctx):\n    t = ctx.traits[BazelTrait]\n{body}\nTest = task(implementation = _impl)\n"
        );
        crate::test::with_timeout(Duration::from_secs(60), move || {
            crate::test::eval(&script)
                .with_fake_bazel()
                .with_history(root)
                .with_config("def config(ctx):\n    pass\n")
                .run_task(0)
        })
        .expect("the task hung")
    }

    #[test]
    fn a_processor_states_its_mode_and_the_flags_it_needs() {
        let exit = run(r#"
    shown = bazel.output.processor(display = "curses")
    lines = bazel.output.processor(display = "lines")
    if shown.display != "curses" or "--curses=yes" not in shown.flags: fail("shown %r %r" % (shown.display, shown.flags))
    if lines.display != "lines" or lines.flags != ["--isatty=0", "--curses=yes", "--color=yes", "--show_progress", "--show_progress_rate_limit=0.2"]: fail("flags %r" % (lines.flags,))
    if "--color=yes" in bazel.output.processor(color = False).flags: return 5
    if lines.intercepts: return 3
    if not bazel.output.processor(stages = [bazel.output.intercept({"s": "x"})]).intercepts: return 4
    return 0"#)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// `display = "none"` shows nothing; the frame hooks see what would have
    /// been shown through `output_feed()`, and run once more as it ends.
    #[test]
    fn a_hidden_console_feeds_its_frame_hooks() {
        let exit = run_with_trait(
            "",
            r#"
    if bazel.output.processor(display = "none").display != "none": return 1
    t.output_display = "none"
    t.output_stages.append(bazel.output.observe({"warn": "^WARNING:"}))
    seen = {"frames": 0, "lines": [], "ended_after_frames": False}
    def _frame(ctx, build):
        seen["frames"] += 1
        got = build.output_feed()
        seen["lines"].extend(got["lines"])
    def _end(ctx, build):
        seen["ended_after_frames"] = seen["frames"] > 0
    t.output_frame.append(_frame)
    t.output_end.append(_end)
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"])
    if not build.wait().success: return 2
    if not seen["ended_after_frames"]: return 3
    if "WARNING: deprecated flag used" not in seen["lines"]: fail("lines %r" % seen["lines"])
    if build.output_matches()[:1] != [("warn", "WARNING: deprecated flag used")]: return 5
    plain = ctx.bazel.build(flags = ["--scenario=stderr_chatter"], stderr = None)
    if not plain.wait().success: return 6
    if plain.output_feed() != None: return 7
    return 0"#,
        )
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// Frames run alongside an `intercept` stage's held lines, from
    /// `run_output_hooks` and from `wait()`.
    #[test]
    fn frames_run_while_lines_are_held() {
        let exit = run_with_trait(
            "",
            r#"
    frames = []
    seen = []
    def _keep(ctx, line):
        seen.append(line.id)
        line.keep()
    t.output_intercept.append(_keep)
    t.output_frame.append(lambda ctx, build: frames.append(1))
    processor = bazel.output.processor(display = "none", stages = [
        bazel.output.intercept({"secret": "password"}),
    ])
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"], output = processor)
    build.run_output_hooks()
    if not frames: return 1
    if not build.wait().success: return 2
    if seen != ["secret"]: return 3
    if len(frames) < 2: return 4
    return 0"#,
        )
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// A hidden console is captured even with no stages, so the frame hooks
    /// still get its feed.
    #[test]
    fn a_hidden_console_needs_no_stages() {
        let exit = run_with_trait(
            "",
            r#"
    lines = []
    t.output_display = "none"
    t.output_frame.append(lambda ctx, build: lines.extend(build.output_feed()["lines"]))
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"])
    if not build.wait().success: return 1
    if "WARNING: deprecated flag used" not in lines: fail("lines %r" % lines)
    return 0"#,
        )
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// Frames run only while the console is open: none from a call to
    /// `run_output_hooks` after `wait()`.
    #[test]
    fn no_frame_runs_once_the_console_has_ended() {
        let exit = run_with_trait(
            "",
            r#"
    frames = []
    t.output_display = "none"
    t.output_stages.append(bazel.output.observe({"x": "x"}))
    t.output_frame.append(lambda ctx, build: frames.append(1))
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"])
    build.run_output_hooks(until_ended = True)
    if not build.wait().success: return 1
    after = len(frames)
    if after == 0: return 2
    build.run_output_hooks()
    build.run_output_hooks(until_ended = True)
    if len(frames) != after: return 3
    return 0"#,
        )
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// A frame hook's error is raised by `wait()`, and no frame runs after it.
    #[test]
    fn a_frame_hooks_error_is_raised_by_wait() {
        let err = run_with_trait(
            "",
            r#"
    calls = []
    def _boom(ctx, build):
        calls.append(1)
        if len(calls) > 1:
            fail("a frame ran after the first failed")
        fail("frame boom")
    t.output_display = "none"
    t.output_stages.append(bazel.output.observe({"x": "x"}))
    t.output_frame.append(_boom)
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"])
    build.run_output_hooks()
    build.run_output_hooks()
    build.wait()
    return 0"#,
        )
        .expect_err("the hook's error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("frame boom") && !msg.contains("after the first"),
            "{msg}"
        );
    }

    /// The user's `--show_progress_rate_limit`, the last given, either
    /// spelling; one that is no number of seconds is none.
    #[test]
    fn the_users_progress_rate_is_their_last_flag() {
        let flags = |fs: &[&str]| fs.iter().map(|f| f.to_string()).collect::<Vec<_>>();
        let rate = |fs: &[&str]| super::user_progress_rate(&flags(fs), "build");
        assert_eq!(rate(&[]), None);
        assert_eq!(
            rate(&[
                "--show_progress_rate_limit=1",
                "--show_progress_rate_limit=60"
            ]),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            rate(&["--show_progress_rate_limit", "0.5"]),
            Some(Duration::from_millis(500))
        );
        assert_eq!(
            rate(&[
                "--show_progress_rate_limit=60",
                "--show_progress_rate_limit=-1"
            ]),
            None
        );
        assert_eq!(rate(&["--show_progress_rate_limitx=3"]), None);
        // Plain lines keep the user's rate where it is rarer than their own.
        use bazel::console::{Config, Mode, Output, report::Style};
        let mut config = Config::new(Mode::Pty, vec![], Style::default());
        config.output = Output::Lines {
            status_every: Some(super::STATUS_EVERY),
        };
        super::pace_to_user(
            &mut config,
            &flags(&["--show_progress_rate_limit=60"]),
            "build",
        );
        assert_eq!(
            config.output,
            Output::Lines {
                status_every: Some(Duration::from_secs(60))
            }
        );
    }

    /// The command flags an rc file and the caller's `flags` resolve to for
    /// `command`, as the CLI passes them to Bazel: rc entries restated as
    /// `--default_override` tokens, `--config` expanded, the caller's
    /// literal. No system or home rc is read.
    fn resolved(rc: &str, flags: &[&str], command: &str) -> Vec<String> {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join(".bazelrc"), rc).unwrap();
        let caller: Vec<bazel::rc::RcOption> = flags
            .iter()
            .map(|f| bazel::rc::RcOption {
                value: f.to_string(),
                ..Default::default()
            })
            .collect();
        let rc = bazel::rc::Bazelrc::new(ws.path(), &["--nosystem_rc", "--nohome_rc"], &caller)
            .expect("the rc parses");
        rc.resolve_for_command(command).expect("it resolves").1
    }

    /// A rate or a choice an rc gives counts as Bazel takes it: `common`, a
    /// config `--config` pulls in, a command's own section over `common`,
    /// and the command line over all of them.
    #[test]
    fn the_users_rc_rate_and_choices_count() {
        let rate = |rc: &str, flags: &[&str], command: &str| {
            super::user_progress_rate(&resolved(rc, flags, command), command)
        };
        let secs = |n| Some(Duration::from_secs(n));
        assert_eq!(
            rate("common --show_progress_rate_limit=60\n", &[], "build"),
            secs(60)
        );
        assert_eq!(
            rate(
                "common:ci --show_progress_rate_limit=60\n",
                &["--config=ci"],
                "build"
            ),
            secs(60),
            "a config the command line asks for"
        );
        assert_eq!(
            rate("common:ci --show_progress_rate_limit=60\n", &[], "build"),
            None,
            "a config nobody asked for"
        );
        let sections = "common --show_progress_rate_limit=10\ntest --show_progress_rate_limit=30\n";
        assert_eq!(
            rate(sections, &[], "test"),
            secs(30),
            "a command's own section over common"
        );
        assert_eq!(
            rate(sections, &[], "build"),
            secs(10),
            "another command's section not at all"
        );
        assert_eq!(
            rate(
                "common --show_progress_rate_limit=60\n",
                &["--show_progress_rate_limit=2"],
                "build"
            ),
            secs(2),
            "the command line over the rc"
        );
        let choice = |rc: &str, flags: &[&str], name: &str| {
            super::user_choice(&resolved(rc, flags, "build"), name, "build")
        };
        assert_eq!(choice("common --curses=no\n", &[], "curses"), Some(false));
        assert_eq!(
            choice("common:ci --color=no\n", &["--config=ci"], "color"),
            Some(false)
        );
        assert_eq!(choice("build --nocolor\n", &[], "color"), Some(false));
        assert_eq!(
            choice("common --curses=no\n", &["--curses=yes"], "curses"),
            Some(true)
        );
        assert_eq!(
            choice("common --color=yes\n", &["--color=auto"], "color"),
            None,
            "auto on the command line is no choice, whatever the rc says"
        );
        use crate::engine::bazel::output::DisplayMode;
        assert_eq!(
            DisplayMode::Auto.unless_user_chose(
                &resolved("common --noshow_progress\n", &[], "build"),
                "build"
            ),
            DisplayMode::Lines,
            "an rc's --noshow_progress"
        );
    }

    /// The user's `--curses` picks what is shown, but not over `none`.
    #[test]
    fn the_users_curses_wins_over_all_but_none_and_noshow_progress_over_it() {
        let flags = |f: &str| vec![f.to_string()];
        use crate::engine::bazel::output::DisplayMode;
        assert_eq!(
            DisplayMode::Auto.unless_user_chose(&flags("--curses=yes"), "build"),
            DisplayMode::Curses
        );
        assert_eq!(
            DisplayMode::Curses.unless_user_chose(&flags("--nocurses"), "build"),
            DisplayMode::Lines
        );
        assert_eq!(
            DisplayMode::Lines.unless_user_chose(&[], "build"),
            DisplayMode::Lines
        );
        assert_eq!(
            DisplayMode::None.unless_user_chose(&flags("--curses=yes"), "build"),
            DisplayMode::None
        );
        // Bazel's own spellings of a boolean.
        assert_eq!(
            super::user_choice(&flags("--show_progress=f"), "show_progress", "build"),
            Some(false)
        );
        assert_eq!(
            super::user_choice(&flags("--curses=Y"), "curses", "build"),
            Some(true)
        );
        // No progress wanted: plain lines, as Bazel's curses UI would draw it.
        let mut no_progress = flags("--curses=yes");
        no_progress.extend(flags("--noshow_progress"));
        assert_eq!(
            DisplayMode::Auto.unless_user_chose(&no_progress, "build"),
            DisplayMode::Lines
        );
        assert_eq!(
            DisplayMode::None.unless_user_chose(&no_progress, "build"),
            DisplayMode::None
        );
    }

    #[test]
    fn an_unknown_display_is_an_error() {
        let err = run(r#"
    bazel.output.processor(display = "fancy")
    return 0"#)
        .expect_err("an unknown display");
        assert!(
            format!("{err:#}").contains("unknown console display"),
            "{err:#}"
        );
    }

    /// An observer (and so a tip rule) sees a line as a rewrite left it: what
    /// the rewrite masked is never matched or kept.
    #[test]
    fn an_observer_sees_a_line_as_a_rewrite_left_it() {
        let exit = run(r#"
    o = bazel.output
    processor = o.processor(display = "lines", stages = [
        o.observe({"secret": "password"}),
        o.rewrite(r"password=\S+", "password=<redacted>"),
    ])
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"], output = processor)
    if not build.wait().success: return 1
    matches = [text for _, text in build.output_matches()]
    if not [t for t in matches if "password=<redacted>" in t]: return 2
    if [t for t in matches if "hunter2" in t]: return 3
    return 0"#)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// Listed in any order, stages run by kind.
    #[test]
    fn a_processor_runs_its_stages_in_phase_order() {
        let exit = run(r#"
    o = bazel.output
    processor = o.processor(display = "lines", stages = [
        o.collapse_similar(), o.drop(["d"]), o.relativize_paths(),
        o.intercept({"r": "r"}), o.fatal(["f"]), o.rewrite("a", "b"), o.observe({"m": "m"}),
        o.recap_errors(),
    ])
    if processor.stages != [
        "intercept", "relativize_paths", "rewrite", "fatal", "observe", "drop",
        "recap_errors", "collapse_similar",
    ]: return 1
    if o.drop(["x"]).name != "drop": return 2
    return 0"#)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// The collected errors report what Bazel relays of an action's output:
    /// the build's own `--experimental_ui_max_stdouterr_bytes`, its last.
    #[test]
    fn collected_errors_report_the_builds_relay_cap() {
        let exit = run(r#"
    processor = bazel.output.processor(display = "lines", stages = [bazel.output.collect_errors()])
    flags = ["--scenario=success", "--experimental_ui_max_stdouterr_bytes=9", "--experimental_ui_max_stdouterr_bytes=5"]
    build = ctx.bazel.build(flags = flags + processor.flags, output = processor)
    if not build.wait().success: return 1
    if build.output_collected_errors()["relay_cap"] != 5: return 2
    plain = ctx.bazel.build(flags = ["--scenario=success"] + processor.flags, output = processor)
    if not plain.wait().success: return 3
    if plain.output_collected_errors()["relay_cap"] != 1024 * 1024: return 4
    return 0"#)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    #[test]
    fn a_build_without_console_output_reports_nothing() {
        let exit = run(r#"
    processor = bazel.output.processor(display = "lines", stages = [
        bazel.output.collapse_repeats(),
        bazel.output.observe({"warn": "WARNING:"}),
        bazel.output.fatal(["Server terminated abruptly"]),
    ])
    build = ctx.bazel.build(flags = ["--scenario=success"] + processor.flags, output = processor)
    if build.output_idle_ms < 0: return 1
    status = build.wait()
    if not status.success: return 2
    if build.output_fatal: return 3
    if build.output_fatal_line != None: return 4
    if build.output_matches() != []: return 5
    if build.output_idle_ms != 0: return 6
    return 0"#)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    #[test]
    fn matches_and_fatal_lines_are_recorded_from_the_console() {
        let exit = run(r#"
    processor = bazel.output.processor(display = "lines", stages = [
        bazel.output.observe({"warn": "^WARNING:"}),
        bazel.output.fatal(["completed", "Build"]),
    ])
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"], output = processor)
    if not build.wait().success: return 1
    matches = build.output_matches()
    if len(matches) != 2: return 2
    if matches[0] != ("warn", "WARNING: deprecated flag used"): return 3
    if not build.output_fatal: return 4
    if build.output_fatal_line != "INFO: Build completed successfully": return 5
    if build.output_log != None: return 6
    return 0"#)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// A processor that changes what is shown keeps the console as Bazel
    /// wrote it, as `console.log` in the Bazel invocation's history folder:
    /// one per build.
    #[test]
    fn a_changing_processor_keeps_a_raw_log_in_the_history() {
        let exit = run(r#"
    processor = bazel.output.processor(display = "lines", stages = [
        bazel.output.collapse_similar(),
        bazel.output.rewrite("hunter2", "***"),
    ])
    logs = []
    for _ in range(2):
        build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"], output = processor)
        if not build.wait().success: return 1
        logs.append(build.output_log)
    for n, log in enumerate(logs):
        if log == None or not log.startswith("HISTORY/"): return 2
        if not log.endswith("/bazel/%d/console.log" % (n + 1)): return 3
        if "password=hunter2 leaked" not in ctx.std.fs.read_to_string(log): return 4
    return 0"#)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// Without the builtin module, the runtime knows the console's trait by
    /// its fields: one that has `output_stages` but not the rest is someone
    /// else's, and its stages process nothing.
    #[test]
    fn a_trait_without_every_console_field_is_not_the_consoles() {
        let script = r#"
Lookalike = trait(output_stages = attr(list, default = []))

def _impl(ctx):
    ctx.traits[Lookalike].output_stages.append(bazel.output.rewrite("hunter2", "***"))
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"])
    if not build.wait().success: return 1
    if build.output_log != None: return 2
    return 0
Test = task(implementation = _impl)
"#;
        let exit = crate::test::with_timeout(Duration::from_secs(60), move || {
            crate::test::eval(script)
                .with_fake_bazel()
                .with_config("def config(ctx):\n    pass\n")
                .run_task(0)
        })
        .expect("the task hung")
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// Without the builtin module, the console's trait is found by its
    /// fields even when nothing has read it: its default instance is created
    /// for the build, so its default `output_start` hook adds a stage that
    /// processes the console.
    #[test]
    fn the_consoles_trait_applies_when_nothing_has_read_it() {
        let script = r#"
def _start(ctx):
    return [bazel.output.rewrite("hunter2", "***")]

BazelTrait = trait(
    output_stages = attr(list, default = []),
    output_display = attr(str, default = "auto"),
    output_intercept = attr(list, default = []),
    output_end = attr(list, default = []),
    output_start = attr(list, default = [_start]),
)

def _impl(ctx):
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"])
    if not build.wait().success: return 1
    if build.output_log == None: return 2
    return 0
Test = task(implementation = _impl)
"#;
        let exit = crate::test::with_timeout(Duration::from_secs(60), move || {
            crate::test::eval(script).with_fake_bazel().run_task(0)
        })
        .expect("the task hung")
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// With `@aspect//bazel/trait.axl` loaded, its `BazelTrait` is the
    /// console's trait by identity: a user trait with every console field,
    /// read first, does not take its place.
    #[test]
    fn a_lookalike_does_not_steal_the_builtin_consoles_trait() {
        let builtin = r#"
def _start(ctx):
    return [bazel.output.rewrite("hunter2", "***")]

BazelTrait = trait(
    output_stages = attr(list, default = []),
    output_display = attr(str, default = "auto"),
    output_intercept = attr(list, default = []),
    output_end = attr(list, default = []),
    output_start = attr(list, default = [_start]),
)
"#;
        // In a module whose path sorts first, so shape matching alone would
        // pick it.
        let impostor = r#"
Impostor = trait(
    output_stages = attr(list, default = []),
    output_display = attr(str, default = "auto"),
    output_intercept = attr(list, default = []),
    output_end = attr(list, default = []),
    output_start = attr(list, default = []),
)
"#;
        let script = r#"
load("@acme//impostor.axl", "Impostor")
load("@aspect//bazel/trait.axl", "BazelTrait")

def _impl(ctx):
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"])
    if not build.wait().success: return 1
    if build.output_log == None: return 2
    return 0
Test = task(implementation = _impl)
"#;
        let config = r#"
load("@acme//impostor.axl", "Impostor")

def config(ctx):
    ctx.traits[Impostor].output_display = "auto"
"#;
        let exit = crate::test::with_timeout(Duration::from_secs(60), move || {
            crate::test::eval(script)
                .with_module("acme", &[("impostor.axl", impostor)])
                .with_module("aspect", &[("bazel/trait.axl", builtin)])
                .with_fake_bazel()
                .with_config(config)
                .run_task(0)
        })
        .expect("the task hung")
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// With no history folder to be had (its root is a file), the raw log
    /// goes to a temp folder of its own, never straight into the shared
    /// temp dir, and the build goes on. A task that keeps a history keeps
    /// that folder after it ends, and names the log (`output_log_kept`).
    ///
    /// The folder is in the process's temp dir: setting `TMPDIR` here would
    /// move every other test's running in this binary. The task notes the
    /// log's path first thing, and a guard removes its folder however the
    /// test ends.
    #[test]
    fn a_raw_log_without_a_history_goes_to_a_private_temp_folder() {
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                if let Ok(log) = std::fs::read_to_string(&self.0)
                    && let Some(dir) = std::path::Path::new(&log).parent()
                    && dir.to_string_lossy().contains("/aspect-console-")
                {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
        let scratch = tempfile::tempdir().unwrap();
        let root = scratch.path().join("not-a-dir");
        std::fs::write(&root, "").unwrap();
        let noted = scratch.path().join("log-path");
        let _cleanup = Cleanup(noted.clone());
        let script = format!(
            r#"
def _impl(ctx):
    processor = bazel.output.processor(display = "lines", stages = [bazel.output.rewrite("hunter2", "***")])
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"], output = processor)
    log = build.output_log
    if log != None: ctx.std.fs.write("{noted}", log)
    if not build.wait().success: return 1
    if log == None or not log.endswith("/console.log"): return 2
    if "/aspect-console-" not in log: return 3
    if "password=hunter2 leaked" not in ctx.std.fs.read_to_string(log): return 4
    if not build.output_log_kept: return 5
    return 0
Test = task(implementation = _impl)
"#,
            noted = noted.display()
        );
        let exit = crate::test::with_timeout(Duration::from_secs(60), move || {
            crate::test::eval(&script)
                .with_fake_bazel()
                .with_history(root)
                .run_task(0)
        })
        .expect("the task hung")
        .expect("run_task");
        assert_eq!(exit, Some(0));
        let log = std::path::PathBuf::from(std::fs::read_to_string(&noted).unwrap());
        assert!(log.is_file(), "kept after the task: {}", log.display());
    }

    /// Held lines go to the hooks in order until one answers; one no hook
    /// answers is kept. `wait()` answering them at all proves it stops with
    /// the console, and the end hooks then see the whole console.
    #[test]
    fn held_lines_are_answered_by_the_hooks_and_the_end_hooks_follow() {
        let exit = run_with_trait(
            "",
            r#"
    seen = []
    def _note(ctx, line):
        seen.append(line.id)
    def _answer(ctx, line):
        if line.answered: fail("answered before its turn")
        if line.id == "secret":
            line.replace("(password elided)")
    def _end(ctx, build):
        seen.append("end:%d" % len(build.output_matches()))
    t.output_intercept.extend([_note, _answer])
    t.output_end.append(_end)
    processor = bazel.output.processor(display = "lines", stages = [
        bazel.output.intercept({"secret": "password", "info": "^INFO:"}),
        bazel.output.observe({"warn": "^WARNING:"}),
    ])
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"], output = processor)
    if not build.wait().success: return 2
    if seen != ["info", "secret", "info", "end:2"]: return 3
    return 0"#,
        )
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// With `until_ended`, every line is answered before the call returns,
    /// so the build's `wait()` answers none.
    #[test]
    fn run_output_hooks_until_ended_answers_the_whole_console() {
        let exit = run_with_trait(
            "",
            r#"
    seen = []
    def _keep(ctx, line):
        seen.append(line.id)
        line.keep()
    t.output_intercept.append(_keep)
    processor = bazel.output.processor(display = "lines", stages = [
        bazel.output.intercept({"secret": "password"}),
    ])
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"], output = processor)
    build.run_output_hooks()
    build.run_output_hooks(until_ended = True)
    if seen != ["secret"]: return 1
    if not build.wait().success: return 2
    if seen != ["secret"]: return 3
    return 0"#,
        )
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// A build given no `output =` is processed with the trait's stages.
    #[test]
    fn a_build_without_output_takes_the_traits_stages() {
        let exit = run_with_trait(
            "",
            r#"
    t.output_stages.append(bazel.output.observe({"warn": "^WARNING:"}))
    t.output_display = "lines"
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"])
    if not build.wait().success: return 1
    if build.output_matches()[:1] != [("warn", "WARNING: deprecated flag used")]: return 2
    plain = ctx.bazel.build(flags = ["--scenario=stderr_chatter"], stderr = None)
    if not plain.wait().success: return 3
    if plain.output_matches() != []: return 4
    return 0"#,
        )
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// `output_start` hooks add stages to each build as it starts; a build
    /// whose stdout the task redirects gets no processing at all: no hooks,
    /// no stages, and none of the capture's flags. One that renders plain
    /// lines has the capture's `--show_progress_rate_limit=0.2` after the
    /// user's own, so it wins.
    #[test]
    fn start_hooks_add_stages_and_a_redirected_stdout_turns_processing_off() {
        let argv_log = tempfile::NamedTempFile::new().unwrap();
        // Under the lock build.rs's argv tests hold, which set and clear the
        // same process-wide variable.
        let _serial = super::super::build::tests::EXECLOG_BASIL
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // SAFETY: process-wide, serialized by `EXECLOG_BASIL` against the
        // other tests that set it; a concurrent test's basil lines are told
        // apart by the markers below.
        unsafe { std::env::set_var("BASIL_ARGV_LOG", argv_log.path()) };
        let exit = run_with_trait(
            "",
            r#"
    calls = []
    def _start(ctx):
        calls.append(1)
        return [bazel.output.observe({"warn": "^WARNING:"})]
    t.output_start.append(_start)
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"])
    if not build.wait().success: return 1
    if build.output_matches()[:1] != [("warn", "WARNING: deprecated flag used")]: return 2
    out = ctx.std.fs.create("HISTORY/out.txt")
    t.output_display = "curses"
    redirected = ctx.bazel.build(flags = ["--scenario=stderr_chatter", "--define=probe=redirected-stdout"], stdout = out)
    if not redirected.wait().success: return 3
    if len(calls) != 1: return 4
    if redirected.output_matches(): return 5
    both = ctx.bazel.build(flags = ["--scenario=stderr_chatter"], stdio = ctx.std.io)
    if not both.wait().success: return 6
    if len(calls) != 1 or both.output_matches(): return 7
    paced = ctx.bazel.build(flags = ["--scenario=stderr_chatter", "--show_progress_rate_limit=60", "--define=probe=paced"], output = bazel.output.processor(display = "lines"))
    if not paced.wait().success: return 8
    return 0"#,
        )
        .expect("run_task");
        // SAFETY: as where it was set.
        unsafe { std::env::remove_var("BASIL_ARGV_LOG") };
        assert_eq!(exit, Some(0));
        let argv = std::fs::read_to_string(argv_log.path()).unwrap();
        let line = argv
            .lines()
            .find(|l| l.contains("probe=redirected-stdout"))
            .unwrap_or_else(|| panic!("no redirected build in:\n{argv}"));
        for flag in [
            "--color=yes",
            "--curses=yes",
            "--isatty",
            "--show_progress_rate_limit=0.2",
        ] {
            assert!(!line.contains(flag), "{flag} in {line}");
        }
        // A console the CLI renders: its rate after the user's, so it wins.
        let paced = argv
            .lines()
            .find(|l| l.contains("probe=paced"))
            .unwrap_or_else(|| panic!("no paced build in:\n{argv}"));
        let user = paced
            .find("--show_progress_rate_limit=60")
            .expect("the user's rate");
        let ours = paced
            .find("--show_progress_rate_limit=0.2")
            .expect("the capture's rate");
        assert!(user < ours, "{paced}");
    }

    /// The end hooks run once per build: a second `wait()`, or one from an
    /// end hook, does not run them again.
    #[test]
    fn end_hooks_run_once_however_often_wait_is_called() {
        let exit = run_with_trait(
            "",
            r#"
    ends = []
    def _end(ctx, build):
        ends.append(1)
        build.wait()
    t.output_end.append(_end)
    processor = bazel.output.processor(display = "lines", stages = [bazel.output.observe({"x": "x"})])
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"], output = processor)
    build.wait()
    build.wait()
    if ends != [1]: return 1
    return 0"#,
        )
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    /// An `aggregate` stage counts and groups what its pattern matched, for
    /// `build.output_aggregates()`; a capture its pattern lacks, or an
    /// unknown kind, fails where the stage is made.
    #[test]
    fn aggregate_stages_report_what_they_matched() {
        let exit = run_with_trait(
            "",
            r#"
    stage = bazel.output.aggregate(
        "w",
        r"^(?P<sev>WARNING): (?P<what>\w+)",
        group_by = ["sev"],
        aggregations = {"whats": ["unique", "what"], "n": ["count"], "first": ["first", "line"]},
        samples = 1,
    )
    processor = bazel.output.processor(display = "lines", stages = [stage])
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"], output = processor)
    if not build.wait().success: return 1
    got = build.output_aggregates()
    if len(got) != 1 or got[0]["id"] != "w" or got[0]["count"] < 1: return 2
    g = got[0]["groups"][0]
    if g["key"] != {"sev": "WARNING"} or g["values"]["n"] != g["count"]: return 3
    if g["values"]["whats"][0] != "deprecated" or not g["values"]["first"].startswith("WARNING: deprecated"): return 4
    if len(got[0]["samples"]) != 1 or got[0]["samples"][0]["captures"]["what"] != "deprecated": return 5
    if bazel.output.pattern_groups(r"(?P<a>x)(y)(?P<b>z)") != ["a", "b"]: return 6
    return 0"#,
        )
        .expect("run_task");
        assert_eq!(exit, Some(0));
        for (bad, want) in [
            (
                r#"bazel.output.aggregate("w", "x", group_by = ["pkg"])"#,
                "no named group `pkg`",
            ),
            (
                r#"bazel.output.aggregate("w", "(?P<a>x)", aggregations = {"n": ["median", "a"]})"#,
                "unknown kind \"median\"",
            ),
        ] {
            let err = run_with_trait(
                "",
                &format!(
                    "    {bad}
    return 0"
                ),
            )
            .expect_err("an invalid aggregate stage fails");
            assert!(format!("{err:#}").contains(want), "{err:#}");
        }
    }

    /// A hook failing while `run_output_hooks(until_ended = True)` answers
    /// does not raise there, with the client still running: `wait()` raises
    /// it, once the build is joined.
    #[test]
    fn a_hook_error_waits_for_the_build() {
        let err = run_with_trait(
            "",
            r#"
    def _boom(ctx, line):
        fail("hook kaboom")
    t.output_intercept.append(_boom)
    processor = bazel.output.processor(display = "lines", stages = [
        bazel.output.intercept({"m": "^WARNING:|^INFO:|password"}, timeout_ms = 120000),
    ])
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"], output = processor)
    build.run_output_hooks(until_ended = True)
    print("after the hooks")
    build.wait()
    return 0"#,
        )
        .expect_err("the hook's failure must be raised")
        .to_string();
        assert!(err.contains("hook kaboom"), "{err}");
    }

    /// Lines held for hooks nobody registered would each wait out their
    /// timeout, so the build is refused: a `TaskExit`, which ends the task
    /// with exit 1 and no traceback.
    #[test]
    fn an_intercept_stage_needs_hooks() {
        for script in [
            (
                false,
                "bazel.output.processor(display = \"lines\", stages = [bazel.output.intercept({\"s\": \"x\"})])",
            ),
            (
                true,
                "bazel.output.processor(display = \"lines\", stages = [bazel.output.intercept({\"s\": \"x\"})])",
            ),
        ] {
            let body = format!(
                "    ctx.bazel.build(flags = [\"--scenario=success\"], output = {})\n    return 0",
                script.1
            );
            let exit = if script.0 {
                run_with_trait("", &body)
            } else {
                run(&body)
            }
            .expect("a refusal ends the task rather than raising");
            assert_eq!(exit, Some(1), "the build must be refused");
        }
    }

    /// A hook's error ends `wait()` with it, once the build is joined; the
    /// lines after it are shown at once rather than each waiting its timeout.
    #[test]
    fn a_failing_hook_fails_the_wait() {
        let err = run_with_trait(
            r#"
def _boom(ctx, line):
    fail("hook kaboom")
"#,
            r#"
    t.output_intercept.append(_boom)
    processor = bazel.output.processor(display = "lines", stages = [
        bazel.output.intercept({"m": "^WARNING:|^INFO:|password"}, timeout_ms = 120000),
    ])
    build = ctx.bazel.build(flags = ["--scenario=stderr_chatter"], output = processor)
    build.wait()
    return 0"#,
        )
        .expect_err("the hook's failure must be raised")
        .to_string();
        assert!(err.contains("hook kaboom"), "{err}");
    }

    #[test]
    fn a_line_answered_twice_is_refused() {
        let err = run_with_trait(
            r#"
def _twice(ctx, line):
    line.keep()
    line.drop()
"#,
            r#"
    t.output_intercept.append(_twice)
    processor = bazel.output.processor(display = "lines", stages = [bazel.output.intercept({"secret": "password"})])
    ctx.bazel.build(flags = ["--scenario=stderr_chatter"], output = processor).wait()
    return 0"#,
        )
        .expect_err("a second answer must be refused")
        .to_string();
        assert!(err.contains("already answered"), "{err}");
    }

    #[test]
    fn output_cannot_be_combined_with_stderr_or_stdio() {
        for arg in ["stderr = None", "stdio = ctx.std.io"] {
            let err = run(&format!(
                r#"
    ctx.bazel.build(output = bazel.output.processor(display = "lines"), {arg})
    return 0"#
            ))
            .expect_err("the combination must be refused")
            .to_string();
            assert!(
                err.contains("cannot be combined with stderr or stdio"),
                "{err}"
            );
        }
    }

    /// The collected errors of a replayed console: each `ERROR:` block with
    /// what its header says, the counts of what the caps left out, and
    /// whether Bazel coloured the console.
    #[test]
    fn collected_errors_carry_their_headers_and_the_consoles_colour() {
        let got = crate::test::eval(
            r#"
r = bazel.output._collected_errors("\x1b[31m\x1b[1mERROR: \x1b[0m/ws/a/BUILD:1:2: bad\n")
b = r["blocks"][0]
(b["kind"], b["location"], b["message"], b["coloured"], b["boilerplate"], r["color"], r["not_kept"], r["froms_not_kept"])
"#,
        )
        .repr()
        .unwrap();
        assert_eq!(
            got,
            r#"("error", "/ws/a/BUILD:1:2", "bad", True, False, True, 0, 0)"#
        );
    }

    /// The collected errors carry each of Bazel's warnings that a target
    /// will not be built with the lines that say why.
    #[test]
    fn collected_errors_carry_the_warnings_that_a_target_will_not_be_built() {
        let got = crate::test::eval(
            r#"
r = bazel.output._collected_errors("\x1b[35mWARNING: \x1b[0merrors encountered while analyzing target '//a:b', it will not be built.\nTarget //a:b is incompatible\n\n")
(r["blocks"], r["not_built"], r["not_built_not_kept"])
"#,
        )
        .repr()
        .unwrap();
        assert_eq!(
            got,
            r#"([], [{"message": "errors encountered while analyzing target '//a:b', it will not be built.", "body": ["Target //a:b is incompatible"], "left_out": 0}], 0)"#
        );
    }

    #[test]
    fn pattern_error_explains_a_bad_pattern_without_failing() {
        let exit = run(r#"
    if bazel.output.pattern_error("^ok$") != None: return 1
    err = bazel.output.pattern_error("(")
    if err == None or not err.startswith("invalid regex for '('"): return 2
    return 0"#)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    #[test]
    fn an_invalid_pattern_or_bound_fails_the_stage() {
        for (call, expected) in [
            ("observe({\"bad\": \"(\"})", "invalid regex for 'bad'"),
            ("drop([\"(\"])", "invalid regex for '('"),
            (
                "collapse_similar(groups = {\"g\": \"[\"})",
                "invalid regex for 'g'",
            ),
            ("rewrite(\"(\", \"x\")", "invalid regex for '('"),
            (
                "intercept({\"r\": \"r\"}, timeout_ms = 0)",
                "timeout_ms must be > 0",
            ),
            ("recap_errors(max = 0)", "max must be > 0"),
        ] {
            let err = run(&format!("    bazel.output.{call}\n    return 0"))
                .expect_err("the stage must be refused")
                .to_string();
            assert!(err.contains(expected), "{call}: {err}");
        }
    }
}
