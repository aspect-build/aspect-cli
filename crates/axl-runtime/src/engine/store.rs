use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use starlark::{eval::Evaluator, values::ProvidesStaticType};

use super::r#async::rt::AsyncRuntime;
use super::cancellation::Signals;
use super::history::{History, Retention};
use super::telemetry::TelemetrySources;
use crate::color::StreamColor;

static ASPECT_ROOT_DIR: OnceLock<PathBuf> = OnceLock::new();

/// The Aspect project root this process resolved at startup, recorded by
/// [`Env::new`] for code that has no evaluator to read [`Env`] from.
///
/// `None` in a process that builds no [`Env`]: the `aspect get` credential
/// helper, which Bazel spawns as a bare subprocess and which skips workspace
/// discovery to stay fast. A caller that still wants an answer there resolves
/// one with [`crate::project_root`].
pub fn resolved_aspect_root() -> Option<&'static Path> {
    ASPECT_ROOT_DIR.get().map(PathBuf::as_path)
}

/// Process-wide environment passed to every Starlark evaluator via `eval.extra`.
///
/// `script_path` is intentionally absent — the file currently being evaluated
/// is recovered from the evaluator's call stack by [`Env::current_script_path`].
#[derive(Debug, ProvidesStaticType, Clone)]
pub struct Env {
    pub cli_version: String,
    /// Aspect project root — anchor for axl / config loading.
    pub aspect_root_dir: PathBuf,
    /// Bazel workspace root — anchor for bazelrc discovery,
    /// `bazel info workspace`, and BES output paths. Distinct from
    /// `aspect_root_dir` when a Bazel sub-workspace sits under an
    /// Aspect root.
    pub bazel_root_dir: PathBuf,
    /// Git repository root — directory containing `.git`. `None` when
    /// not inside a git repository.
    pub git_root_dir: Option<PathBuf>,
    pub rt: AsyncRuntime,
    /// The run's cancellation state: the root token the OS cancels and the
    /// children bound to it. The process-wide instance unless a test harness
    /// gives the run one of its own.
    pub signals: Arc<Signals>,
    /// When each Bazel stream becomes spans; set through `ctx.telemetry`.
    pub telemetry: Arc<TelemetrySources>,
    /// Where the task invocation keeps its files (see [`History`]), in the
    /// folder of `aspect_root_dir`'s workspace. At [`History::default_root`]
    /// unless a test harness gives the run its own.
    pub history: Arc<History>,
    /// Whether stdout and stderr may carry ANSI color, behind
    /// `std.io.<stream>.color`. The process's own unless a test harness sets
    /// a snapshot.
    pub stream_color: StreamColor,
    /// The colour theme at the terminal's depth, behind `ctx.std.theme`
    /// ([`crate::theme`]), resolved again once the configs have set
    /// `ctx.theme`. Ungated: a stream's colour is still `stream_color`'s to
    /// allow. The process's own unless a test harness resolves one from a
    /// snapshot.
    pub theme: crate::theme::ThemeSlot,
    /// What [`Env::theme`] is resolved from, and resolved again from: the
    /// process's own unless a test harness sets a snapshot.
    pub theme_inputs: Arc<crate::theme::Inputs>,
    /// What the run's `config.axl` files set through `ctx.theme`.
    pub theme_config: Arc<std::sync::Mutex<crate::theme::AxlLayers>>,
    /// Whether the run is on Buildkite ([`crate::ci::buildkite_from`]), read
    /// once when the `Env` is built. The process's own unless a test harness
    /// sets a snapshot.
    pub buildkite: bool,
    /// Whether the run is on GitHub Actions
    /// ([`crate::ci::github_actions_from`]), read once when the `Env` is
    /// built. The process's own unless a test harness sets a snapshot.
    pub github_actions: bool,
    /// Whether a coding agent runs the process ([`crate::agent::detected`]),
    /// read once when the `Env` is built. The process's own unless a test
    /// harness sets a snapshot.
    pub coding_agent: bool,
    /// The level `ASPECT_VERBOSE` / `ASPECT_DEBUG` set
    /// ([`crate::diag::Verbose::from_env`]), or why the value is invalid,
    /// read once when the `Env` is built. The process's own unless a test
    /// harness sets a snapshot.
    pub verbose: Result<Option<crate::diag::Verbose>, String>,
    /// The `console.editor` of the `config.json` files, the user's over the
    /// repository's, read when a task resolves its console
    /// ([`crate::out::config_link_format`]). A test harness sets its own for
    /// that. Lines written before the console resolves read
    /// `config_link_format` itself, which reads no file in this crate's unit
    /// tests.
    pub config_editor: fn() -> Option<Option<bazel::console::links::LinkFormat>>,
    /// The generate languages the run's modules declare with
    /// `use_generate_language`, and the root's `generate_language_order`,
    /// which `ctx.aspect.generate` loads.
    pub generate_languages: Arc<orion_axl::Declarations>,
    /// Whether the task's console lays out as `agent`, so every mark the run
    /// draws is the built-in one whatever the theme: `theme.mark` reads it,
    /// as the console does ([`crate::console::Console::with_palette`]). Set
    /// when the task's console resolves.
    pub builtin_marks: Arc<std::sync::atomic::AtomicBool>,
}

impl Env {
    pub fn new(
        cli_version: String,
        aspect_root_dir: PathBuf,
        bazel_root_dir: PathBuf,
        git_root_dir: Option<PathBuf>,
    ) -> Self {
        // First one wins: a process resolves the root once, and a later `Env`
        // (the test harness builds several) does not move it.
        let _ = ASPECT_ROOT_DIR.set(aspect_root_dir.clone());
        let history = Arc::new(
            History::at(History::default_root(), Retention::default()).in_workspace(
                &aspect_root_dir,
                crate::project_root::is_aspect_root(&aspect_root_dir),
            ),
        );
        let env = Self {
            cli_version,
            aspect_root_dir,
            bazel_root_dir,
            git_root_dir,
            rt: AsyncRuntime::new(),
            signals: Signals::global().clone(),
            telemetry: Arc::default(),
            history,
            stream_color: StreamColor::of_process(),
            theme: crate::theme::ThemeSlot::new(crate::theme::of_process()),
            theme_inputs: Arc::new(crate::theme::Inputs::of_process()),
            theme_config: Arc::default(),
            buildkite: crate::ci::buildkite_from(|name| std::env::var_os(name)),
            github_actions: crate::ci::github_actions_from(|name| std::env::var_os(name)),
            coding_agent: crate::agent::detected(|name| std::env::var_os(name)),
            verbose: crate::diag::Verbose::from_env(|name| std::env::var_os(name)),
            config_editor: crate::out::config_link_format,
            generate_languages: Arc::default(),
            builtin_marks: Arc::default(),
        };
        crate::theme::register(&env.theme_inputs, &env.theme);
        env
    }

    pub fn from_eval<'v, 'a>(eval: &'a Evaluator<'v, '_, '_>) -> anyhow::Result<&'a Env> {
        let value = eval
            .extra
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("failed to get env (extra is None)"))?;
        value.downcast_ref::<Env>().ok_or_else(|| {
            anyhow::anyhow!(
                "failed to cast env: unexpected type. Actual type: {}",
                std::any::type_name_of_val(value)
            )
        })
    }

    /// Absolute path of the `.axl` file currently being evaluated.
    ///
    /// Reads the topmost call-stack frame, whose filename is whatever was
    /// passed to `AstModule::parse` — `AxlLoader` always passes the absolute
    /// path. Returns an error if there is no Starlark frame on the stack
    /// (i.e. called from native-only context).
    pub fn current_script_path(eval: &Evaluator) -> anyhow::Result<PathBuf> {
        let span = eval.call_stack_top_location().ok_or_else(|| {
            anyhow::anyhow!("no Starlark frame on the call stack; cannot resolve script path")
        })?;
        Ok(PathBuf::from(span.filename()))
    }
}
