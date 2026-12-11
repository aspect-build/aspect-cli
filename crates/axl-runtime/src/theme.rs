//! The process's colour theme: which theme ([`aspect_theme::select`]) at
//! which depth, carried by a run's `Env` as `theme`, behind `ctx.std.theme`
//! in AXL.
//!
//! Its settings come in layers, first match winning, role overrides stacked
//! with the higher on top ([`aspect_theme::Layer`]):
//!
//! 1. `ASPECT_THEME`, a theme or family name for this run.
//! 2. The user's `~/.aspect/config.json`, under `"settings"`
//!    (`crate::config_json::theme`): `theme`, a name or an object of `name`,
//!    `appearance` (`auto`, `light`, `dark`), `bazel_colors` (`theme`,
//!    `bazel`), `show_icons` and `show_logo` (true, false), `color_depth`
//!    (`auto`, 24, 256, 16, 0) and `roles`, or a
//!    theme written in place, with `extends`; and `themes`.
//! 3. The repository's `.aspect/config.json`, the same way: the team's,
//!    below each person's own. A `color_depth` of `auto` in either file
//!    decides nothing, so the other file's, else the terminal, does.
//! 4. The user's `~/.aspect/config.axl`, through `ctx.theme`
//!    ([`crate::engine::config_theme`]).
//! 5. The repository's `.aspect/config.axl`, the same way.
//! 6. The `aspect` family, or on December 25th in local time, when none of
//!    the above names a theme, the `christmas` family ([`default_family`]).
//!
//! Themes by name are one namespace: the user's `config.json`'s `themes`,
//! then `~/.aspect/themes/<name>.json`, then the repository's
//! `config.json`'s `themes`, then the user's `config.axl`, then the
//! repository's, then the built-ins. A repository's themes and roles are
//! checked as the user's are, and every warning quotes their values
//! escaped ([`aspect_theme::quoted`]). A run's theme is first resolved
//! without the `config.axl` layers ([`of_process`]), so both `config.json`
//! files settle the variant before a plain run would ask the terminal its
//! background ([`asked_background`]), and again once its configs have run
//! ([`refresh`]).
//!
//! With `appearance` `auto`, a family's variant comes from [`seen`], asked
//! only then: a CI log viewer known to be dark (GitHub Actions, Buildkite)
//! or `COLORFGBG` is a known background and gets the fixed colours; the
//! system's light or dark preference ([`system_appearance`]) picks the
//! variant but keeps the theme's `follow_terminal` roles on the terminal's
//! own colours; with neither, the dark variant does the same. What the
//! terminal says of its background ([`learn_background`]) is known too, and
//! a plain run asks it when nothing surer says ([`asked_background`]); a
//! TUI's bridged child takes what the TUI's terminal said.
//!
//! A stream that takes no colour ([`crate::color`], which a non-empty
//! `NO_COLOR` turns off) gets plain text. When neither does, no theme is
//! drawn: the palette is `mono` under `NO_COLOR`, for the full-screen console,
//! which needs reverse video and asks for it ungated, and otherwise writes no
//! SGR. The settings are still read and, when anything names or sets a theme,
//! the theme selected, a family's variant from what is known of the
//! background ([`seen`]) without asking the terminal or the system, so a bad
//! setting warns whether or not output is a terminal.
//! Neither has icons or marks of its own, so the console's built-in ones
//! show then too (see `crate::console::Console::with_palette`), as they do
//! for a run a coding agent starts ([`crate::agent::detected`]): its theme
//! keeps its colours but drops its `icons`, `marks`, `show_icons`,
//! `show_logo` and `logo`, so `theme.mark`, the console and the full-screen
//! console all draw `✓`, `✗` and `■`, which an agent reads, and the banner
//! stays one line.
//! Problems with any of it, an icon or mark name the console does not know
//! included ([`crate::console::theme_icon_mark_warnings`]), are warnings naming
//! their source, each printed once; none fails a run.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};

use aspect_theme::{Appearance, Depth, Layer, Library, Palette, Seen, Theme};

use crate::color::StreamColor;

/// The environment variables a theme is resolved from.
const VARS: [&str; 20] = [
    "SSH_CONNECTION",
    "SSH_TTY",
    "ASPECT_THEME",
    "NO_COLOR",
    "COLORFGBG",
    "COLORTERM",
    "TERM",
    "GITHUB_ACTIONS",
    "BUILDKITE",
    "CIRCLECI",
    "GITLAB_CI",
    "CI",
    "TMUX",
    "TERM_PROGRAM",
    "KITTY_WINDOW_ID",
    "WT_SESSION",
    "VTE_VERSION",
    "INSIDE_EMACS",
    "CODESPACES",
    "ASPECT_TEST_TODAY",
];

/// What a theme is resolved from besides the `config.axl` layers: whether
/// each stream takes colour, the environment, the home holding `.aspect/`,
/// the repository's `config.json`, the system appearance probe, and for
/// the process's own, its clock ([`default_family`]).
#[derive(Debug, Clone)]
pub struct Inputs {
    pub color: StreamColor,
    vars: BTreeMap<String, String>,
    pub home: Option<PathBuf>,
    /// The repository's `.aspect/config.json`, `None` outside a repository
    /// or where it is the user's own
    /// ([`crate::settings::repo_read_path`]).
    repo_config: Option<PathBuf>,
    system: fn() -> Option<Appearance>,
    /// Whether these are the process's own, so a resolution is the
    /// process's too ([`refresh`]).
    process: bool,
    /// The background the terminal reported ([`learn_background`]), heeded
    /// where nothing surer says.
    learnt: Option<Appearance>,
    /// Whether a coding agent runs the process ([`crate::agent::detected`]):
    /// its theme then draws the console's built-in icons and marks, and no
    /// logo.
    coding_agent: bool,
}

impl Inputs {
    /// A snapshot: `var` reads one environment variable. No repository's
    /// `config.json` is read ([`Inputs::with_repo_config`]).
    pub fn snapshot(
        color: StreamColor,
        var: impl Fn(&str) -> Option<OsString>,
        home: Option<&Path>,
        system: fn() -> Option<Appearance>,
    ) -> Inputs {
        let vars = VARS
            .iter()
            .filter_map(|name| {
                let value = var(name)?.into_string().ok()?;
                Some((name.to_string(), value))
            })
            .collect();
        Inputs {
            color,
            vars,
            home: home.map(Path::to_path_buf),
            repo_config: None,
            system,
            process: false,
            learnt: None,
            coding_agent: crate::agent::detected(&var),
        }
    }

    /// These inputs with `path` as the repository's `config.json`.
    pub fn with_repo_config(self, path: Option<PathBuf>) -> Inputs {
        Inputs {
            repo_config: path,
            ..self
        }
    }

    /// These inputs with the terminal's background known to be `bg`.
    pub fn with_background(&self, bg: Appearance) -> Inputs {
        Inputs {
            learnt: Some(bg),
            ..self.clone()
        }
    }

    /// These inputs as if both streams took colour: for output the user
    /// asked to colour (`--color=yes`) though it goes to a pipe.
    pub fn coloured(&self) -> Inputs {
        Inputs {
            color: StreamColor {
                stdout: true,
                stderr: true,
            },
            ..self.clone()
        }
    }

    /// The process's own, with the background its terminal said it has
    /// ([`learnt_background`]). A unit test's process has none: no
    /// environment, no home, no colour.
    pub fn of_process() -> Inputs {
        Inputs::of_process_with(learnt_background())
    }

    /// [`Inputs::of_process`] with `learnt` the background known, for a
    /// caller that holds the lock [`learnt_background`] takes.
    fn of_process_with(learnt: Option<Appearance>) -> Inputs {
        if cfg!(test) {
            let off = StreamColor {
                stdout: false,
                stderr: false,
            };
            return Inputs::snapshot(off, |_| None, None, || None);
        }
        let home = dirs::home_dir();
        let user = home.as_ref().map(|h| h.join(".aspect").join("config.json"));
        Inputs {
            process: true,
            learnt,
            repo_config: crate::settings::repo_read_path(user.as_deref()),
            ..Inputs::snapshot(
                StreamColor::of_process(),
                |name| std::env::var_os(name),
                home.as_deref(),
                system_appearance,
            )
        }
    }

    fn text(&self, name: &str) -> Option<String> {
        self.vars.get(name).filter(|v| !v.is_empty()).cloned()
    }

    /// Whether `path`, a `config.axl`, is the user's own (under
    /// `~/.aspect/`) rather than a repository's.
    pub fn is_user_config(&self, path: &Path) -> bool {
        self.home
            .as_ref()
            .is_some_and(|h| path.starts_with(h.join(".aspect")))
    }
}

/// What the `config.axl` files set through `ctx.theme`: the user's and the
/// repository's layers.
#[derive(Debug, Clone, Default)]
pub struct AxlLayers {
    pub user: Layer,
    pub repo: Layer,
}

impl AxlLayers {
    fn is_empty(&self) -> bool {
        unset(&self.user) && unset(&self.repo)
    }
}

/// Whether `layer` sets nothing.
fn unset(layer: &Layer) -> bool {
    layer.theme.is_none()
        && layer.appearance.is_none()
        && layer.bazel_colors.is_none()
        && layer.show_icons.is_none()
        && layer.show_logo.is_none()
        && layer.roles.is_empty()
        && layer.themes.is_empty()
}

/// A run's theme, which its configs may change once they have run: shared by
/// every clone of the run's `Env`.
#[derive(Debug, Clone)]
pub struct ThemeSlot(Arc<RwLock<Arc<Palette>>>);

impl ThemeSlot {
    pub fn new(palette: Arc<Palette>) -> ThemeSlot {
        ThemeSlot(Arc::new(RwLock::new(palette)))
    }

    pub fn get(&self) -> Arc<Palette> {
        self.0
            .read()
            .map(|p| p.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn set(&self, palette: Arc<Palette>) {
        match self.0.write() {
            Ok(mut slot) => *slot = palette,
            Err(e) => *e.into_inner() = palette,
        }
    }
}

/// The process's theme for code with no `Env` to ask (the CLI's help, its
/// `WARNING:` lines): resolved on the first call from [`Inputs::of_process`],
/// then replaced by [`refresh`] once the configs have run, and by
/// [`learn_background`]. Its warnings wait for [`refresh`]: a name it cannot
/// find may be one a `config.axl` defines.
pub fn of_process() -> Arc<Palette> {
    static PROCESS: OnceLock<Arc<Palette>> = OnceLock::new();
    if let Some(p) = REFRESHED.read().ok().and_then(|p| p.clone()) {
        return p;
    }
    PROCESS
        .get_or_init(|| {
            // Resolved under the lock `learn_background` takes, so a
            // background is learnt before these inputs are made, or after
            // they are kept, never between. It is held across a plain
            // run's background query too ([`asked_background`]), which waits
            // for the screen's lock only briefly, so a take, which takes this
            // one under that one, cannot deadlock with it.
            let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
            let state = state.get_or_insert_with(State::default);
            let inputs = Inputs::of_process_with(state.learnt);
            let (palette, warnings) = crate::startup::time("theme", || {
                resolve_for_process(state, inputs, &AxlLayers::default(), &ASKED)
            });
            state.pending = warnings;
            Arc::new(palette)
        })
        .clone()
}

static REFRESHED: RwLock<Option<Arc<Palette>>> = RwLock::new(None);

/// What a later resolution of the process's theme starts from: its inputs,
/// the background its terminal said it has, what its configs set, the
/// runs' slots to update (held weakly, so an ended run's goes), and the
/// first resolution's warnings, not yet printed.
#[derive(Default)]
struct State {
    inputs: Option<Inputs>,
    /// The background the terminal said it has ([`learn_background`]),
    /// which the process's inputs take whenever they are made
    /// ([`Inputs::of_process`]).
    learnt: Option<Appearance>,
    axl: AxlLayers,
    slots: Vec<Weak<RwLock<Arc<Palette>>>>,
    pending: Vec<String>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// Keep `slot` up to date with the process's theme when `inputs` are the
/// process's: for a run's `Env`.
pub fn register(inputs: &Inputs, slot: &ThemeSlot) {
    if !inputs.process {
        return;
    }
    if let Ok(mut state) = STATE.lock() {
        let state = state.get_or_insert_with(State::default);
        state.slots.retain(|s| s.strong_count() > 0);
        state.slots.push(Arc::downgrade(&slot.0));
    }
}

/// Put `palette` behind [`of_process`] and in every registered slot still
/// held.
fn publish(state: &mut State, palette: &Arc<Palette>) {
    if let Ok(mut p) = REFRESHED.write() {
        *p = Some(palette.clone());
    }
    update_slots(state, palette);
}

/// Put `palette` in every registered slot still held, forgetting the rest.
fn update_slots(state: &mut State, palette: &Arc<Palette>) {
    state.slots.retain(|s| match s.upgrade() {
        Some(slot) => {
            ThemeSlot(slot).set(palette.clone());
            true
        }
        None => false,
    });
}

/// The run's theme again, now its configs have set `ctx.theme`: put in
/// `slot`, and when the inputs are the process's, behind [`of_process`] too.
/// Nothing changes when no config set anything. The warnings of the
/// process's first resolution are printed now, or this one's instead.
///
/// For the process, the theme is resolved and published under the lock
/// [`learn_background`] takes, from the inputs as they stand then, so a
/// background learnt meanwhile is never lost.
pub fn refresh(inputs: &Inputs, axl: &AxlLayers, slot: &ThemeSlot) {
    if !inputs.process {
        if !axl.is_empty() {
            let (palette, warnings) = resolve_with(inputs, axl);
            let palette = Arc::new(palette);
            warn_once(&palette, warnings);
            slot.set(palette);
        }
        return;
    }
    let (palette, warnings) = {
        let Ok(mut state) = STATE.lock() else {
            return;
        };
        let state = state.get_or_insert_with(State::default);
        state.axl = axl.clone();
        let pending = std::mem::take(&mut state.pending);
        if axl.is_empty() {
            (slot.get(), pending)
        } else {
            let inputs = state.inputs.clone().unwrap_or_else(|| inputs.clone());
            let (palette, warnings) = resolve_for_process(state, inputs, axl, &ASKED);
            let palette = Arc::new(palette);
            publish(state, &palette);
            slot.set(palette.clone());
            (palette, warnings)
        }
    };
    warn_once(&palette, warnings);
    // The theme is resolved: what the config files hold that nothing reads
    // can be said now.
    crate::config_json::flush_warnings();
}

/// Print the warnings of the process's first resolution that nothing has
/// printed yet: for a run that ended before its configs ran, resolving the
/// theme first if nothing had asked for it.
pub fn flush_warnings() {
    of_process();
    let pending = match STATE.lock() {
        Ok(mut state) => state.as_mut().map(|s| std::mem::take(&mut s.pending)),
        Err(_) => None,
    };
    if let Some(pending) = pending.filter(|p| !p.is_empty()) {
        warn_once(&of_process(), pending);
    }
    crate::config_json::flush_warnings();
}

/// The terminal's background, now the terminal has said it (the full-screen
/// console's OSC 11 query, or the TUI's, in its bridged child): the
/// process's theme is resolved again as if it had been known from the
/// start, so a family's `follow_terminal` roles take their fixed values,
/// and every run's theme (`ctx.std.theme`) follows; before the process has
/// a theme, it is resolved with it when it first is, and the inputs made
/// from then on ([`Inputs::of_process`], a run's) carry it. It changes nothing
/// where something surer decided (an explicit `appearance` or variant,
/// `COLORFGBG`, a CI host). Idempotent, and safe from any thread.
///
/// Palettes already captured are not updated: a console that is running
/// (its `Config::palette`) and output coloured on request ([`shown`]) keep
/// the colours they started with.
pub fn learn_background(bg: Appearance) {
    let Ok(mut state) = STATE.lock() else {
        return;
    };
    learn_into(state.get_or_insert_with(State::default), bg);
}

/// [`learn_background`] into `state`: `bg` recorded, and the theme
/// resolved again and published where `state` has inputs already.
fn learn_into(state: &mut State, bg: Appearance) {
    if state.learnt == Some(bg) {
        return;
    }
    state.learnt = Some(bg);
    let Some(inputs) = state.inputs.as_mut() else {
        return;
    };
    *inputs = inputs.with_background(bg);
    let inputs = inputs.clone();
    let (palette, _) = resolve_with(&inputs, &state.axl);
    publish(state, &Arc::new(palette));
}

/// The background the process's terminal said it has
/// ([`learn_background`]), if it said.
pub fn learnt_background() -> Option<Appearance> {
    STATE.lock().ok()?.as_ref()?.learnt
}

/// The palette for output the user asked to colour (`--color=yes`, so
/// `show_colour`) though its stream takes none, so the run's theme writes no
/// SGR: resolved as if the stream took colour. Otherwise the run's theme.
pub fn shown(env: &crate::engine::store::Env, show_colour: Option<bool>) -> Arc<Palette> {
    let palette = env.theme.get();
    if show_colour != Some(true) || palette.depth().is_some() {
        return palette;
    }
    let axl = env
        .theme_config
        .lock()
        .map(|a| a.clone())
        .unwrap_or_default();
    Arc::new(resolve_with(&env.theme_inputs.coloured(), &axl).0)
}

/// Print each of `warnings` that has not been printed yet, styled with
/// `palette`, not the process's: this runs while that is being resolved.
/// Each is printed once a run (`crate::config_json::not_yet_warned`); what
/// is wrong with `config.json`'s shape the run prints itself
/// (`crate::config_json::queue_warning`).
fn warn_once(palette: &Palette, warnings: Vec<String>) {
    let palette = crate::color::console_supports_color().then_some(palette);
    for w in warnings {
        if crate::config_json::not_yet_warned(&w) {
            crate::diag::emit_with(crate::diag::Severity::Warning, palette, &w);
        }
    }
}

/// [`resolve_with`] over a snapshot and no `config.axl` layers.
pub fn resolve(
    color: StreamColor,
    var: impl Fn(&str) -> Option<OsString>,
    home: Option<&Path>,
    system: fn() -> Option<Appearance>,
) -> (Palette, Vec<String>) {
    resolve_with(
        &Inputs::snapshot(color, var, home, system),
        &AxlLayers::default(),
    )
}

/// The palette `inputs` and `axl` make, and the warnings. Streams that take
/// no colour get no theme, but the settings' warnings: the theme is selected
/// for them alone, when anything names or sets one, a family's variant from
/// what is known of the background ([`seen`]: a dark CI log viewer,
/// `COLORFGBG`, the terminal's earlier answer), asking neither the terminal
/// nor the system.
pub fn resolve_with(inputs: &Inputs, axl: &AxlLayers) -> (Palette, Vec<String>) {
    let text = |name: &str| inputs.text(name);
    let depth = || {
        Some(Depth::detect(
            text("COLORTERM").as_deref(),
            text("TERM").as_deref(),
        ))
    };
    let ci = crate::ci::renders_ansi(|name| text(name).is_some())
        || crate::ci::ci_value_marks_ci(inputs.vars.get("CI"));
    let hyperlinks = aspect_theme::hyperlinks(|name| text(name), ci);
    let mut settings = ThemeSettings::of(inputs, axl);
    if !inputs.color.stdout && !inputs.color.stderr {
        let palette = match text("NO_COLOR") {
            Some(_) => {
                let mono = Theme::builtin("mono").expect("mono is built in");
                Palette::new(mono, depth(), hyperlinks)
            }
            None => Palette::plain(),
        };
        if text("ASPECT_THEME").is_some() || !settings.layers.iter().all(unset) {
            settings.select(inputs, &mut || {
                seen(&|name| text(name), inputs.learnt, || None)
            });
        }
        return (palette, settings.warnings);
    }
    let mut theme = settings.select(inputs, &mut || match seen(
        &|name| text(name),
        inputs.learnt,
        inputs.system,
    ) {
        Seen::Known(bg) => Seen::Known(bg),
        unsure => asked_background(inputs).map_or(unsure, Seen::Known),
    });
    if inputs.coding_agent {
        theme.icons.clear();
        theme.marks.clear();
        theme.show_icons = false;
        theme.show_logo = false;
        theme.logo = None;
    }
    let depth = match settings.color_depth {
        Some(explicit) => explicit,
        None => depth(),
    };
    (Palette::new(theme, depth, hyperlinks), settings.warnings)
}

/// The theme settings of a resolution: the layers, highest first, the themes
/// by name, the depth the `config.json` files' `color_depth` names
/// ([`config_json_layer`]), and what is wrong with any of it.
struct ThemeSettings {
    layers: [Layer; 4],
    library: Library,
    color_depth: Option<Option<Depth>>,
    warnings: Vec<String>,
}

impl ThemeSettings {
    /// The settings `inputs` and `axl` give.
    fn of(inputs: &Inputs, axl: &AxlLayers) -> ThemeSettings {
        let mut warnings = Vec::new();
        let user_path = inputs
            .home
            .as_ref()
            .map(|home| home.join(".aspect").join("config.json"));
        let (user_json, user_depth) = config_json_layer(user_path.as_deref(), &mut warnings);
        let (repo_json, repo_depth) =
            config_json_layer(inputs.repo_config.as_deref(), &mut warnings);
        let dir = inputs
            .home
            .as_ref()
            .map(|h| h.join(".aspect").join("themes"));
        log_clashes(&user_json, &repo_json, dir.as_deref(), axl);
        let library = Library {
            config: user_json.themes.clone(),
            dir,
            extra: vec![
                repo_json.themes.clone(),
                axl.user.themes.clone(),
                axl.repo.themes.clone(),
            ],
        };
        ThemeSettings {
            layers: [user_json, repo_json, axl.user.clone(), axl.repo.clone()],
            library,
            color_depth: user_depth.or(repo_depth),
            warnings,
        }
    }

    /// The theme these settings select, a family's variant from `probe`
    /// ([`aspect_theme::select`]), its warnings added to theirs.
    fn select(&mut self, inputs: &Inputs, probe: &mut dyn FnMut() -> Seen) -> Theme {
        let text = |name: &str| inputs.text(name);
        let mut theme = aspect_theme::select(
            text("ASPECT_THEME").as_deref(),
            &self.layers,
            &self.library,
            &|| default_family(&|name| text(name), inputs.process),
            probe,
        );
        self.warnings.append(&mut theme.warnings);
        self.warnings
            .extend(crate::console::theme_icon_mark_warnings(&theme));
        theme
    }
}

/// The theme settings of the `config.json` at `path` as a layer, named in
/// warnings as the file (`~/.aspect/config.json`), and the depth its
/// `color_depth` names (`Some(None)` for 0, no colour); `None` when it is
/// `auto`, unset or not taken, which decides nothing. What is wrong with
/// the file's shape is the run's to print, once, with every other reader's
/// (`crate::config_json::queue_warning`); what is wrong with a value goes
/// in `warnings`. Empty for no `path`.
fn config_json_layer(
    path: Option<&Path>,
    warnings: &mut Vec<String>,
) -> (Layer, Option<Option<Depth>>) {
    let Some(path) = path else {
        return Default::default();
    };
    let keys = crate::config_json::theme(path).unwrap_or_else(|e| {
        crate::config_json::queue_warning(crate::config_json::Warning {
            path: path.to_path_buf(),
            breaks_at: Some(crate::config_json::ShapeBreak::File),
            text: format!("{e}; ignoring it"),
        });
        Default::default()
    });
    for w in &keys.warnings {
        crate::config_json::queue_warning(w.clone());
    }
    let source = crate::config_json::tilde(path);
    let color_depth = keys.color_depth.as_ref().and_then(|v| {
        aspect_theme::parse_depth(v)
            .map_err(|e| {
                warnings.push(format!(
                    "{source} {}: {e}; ignoring it",
                    aspect_theme::spelled_setting("theme.color_depth")
                ))
            })
            .ok()
            .flatten()
    });
    let layer = Layer::from_config_json(&source, keys.theme.as_ref(), keys.themes, warnings);
    (layer, color_depth)
}

/// The family used when nothing names a theme ([`aspect_theme::select`],
/// and `aspect settings show`'s default): `christmas` on December 25th,
/// else [`aspect_theme::DEFAULT_FAMILY`]. Naming any theme, `aspect`
/// included, in `ASPECT_THEME`, either `config.json` or a `config.axl`,
/// so turns it off. The date is `ASPECT_TEST_TODAY` (`MM-DD`)
/// read through `var` when set, for tests, and none when that does not
/// parse; else, with `read_clock`, the process's local date, on CI the
/// runner's (often UTC) ([`process_today`]); else none.
pub(crate) fn default_family(
    var: &dyn Fn(&str) -> Option<String>,
    read_clock: bool,
) -> &'static str {
    let today = match var("ASPECT_TEST_TODAY").filter(|v| !v.is_empty()) {
        Some(today) => today
            .split_once('-')
            .and_then(|(month, day)| Some((month.parse::<u32>().ok()?, day.parse::<u32>().ok()?))),
        None => read_clock.then(process_today),
    };
    if today == Some((12, 25)) {
        "christmas"
    } else {
        aspect_theme::DEFAULT_FAMILY
    }
}

/// The process's local date as (month, day), read from its clock on the
/// first call.
fn process_today() -> (u32, u32) {
    use chrono::Datelike;
    static TODAY: OnceLock<(u32, u32)> = OnceLock::new();
    *TODAY.get_or_init(|| {
        let now = chrono::Local::now();
        (now.month(), now.day())
    })
}

/// A debug line for each theme name more than one source defines: the first
/// in [`Library`]'s order is the one used.
fn log_clashes(user_json: &Layer, repo_json: &Layer, dir: Option<&Path>, axl: &AxlLayers) {
    let mut sources: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let maps = [
        (user_json.source.as_str(), &user_json.themes),
        (repo_json.source.as_str(), &repo_json.themes),
        (axl.user.source.as_str(), &axl.user.themes),
        (axl.repo.source.as_str(), &axl.repo.themes),
    ];
    for (source, themes) in maps {
        for name in themes.keys() {
            sources.entry(name).or_default().push(source);
        }
    }
    for (name, defined) in sources {
        let file = dir
            .map(|d| d.join(format!("{name}.json")))
            .filter(|f| f.exists());
        let count = defined.len() + usize::from(file.is_some());
        if count > 1 {
            tracing::debug!(
                "theme {name:?} is defined in {}{}; the first is used",
                defined.join(", "),
                file.map(|f| format!(" and {}", f.display()))
                    .unwrap_or_default()
            );
        }
    }
}

/// What the terminal answered when a plain run asked its background
/// ([`asked_background`]): set once, None when it was not asked or did not
/// say.
static ASKED: OnceLock<Option<Appearance>> = OnceLock::new();

/// Set for a bare `aspect` that opens the TUI, which asks the terminal's
/// background itself; if it then cannot open, as after a config error, the
/// help printed instead is not asked ([`leave_background_to_the_tui`]).
static TUI_ASKS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Leave asking the terminal's background to the full-screen TUI, which
/// asks when it takes the terminal: a plain run's theme does not ask too.
/// Called before the theme is first resolved.
pub fn leave_background_to_the_tui() {
    TUI_ASKS.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// The background the process's terminal says it has, asked once per
/// process (`crate::engine::terminal_background`) the first time a
/// theme with `appearance` `auto` finds nothing surer ([`seen`]): so a plain
/// run, which no screen asks for it, gets the fixed colours on a terminal
/// that leaves `COLORFGBG` unset. Asked only where [`asks_terminal`] says.
fn asked_background(inputs: &Inputs) -> Option<Appearance> {
    ask_once_in(
        &ASKED,
        inputs,
        &TUI_ASKS,
        || {
            use std::io::IsTerminal;
            let ttys = [
                std::io::stdin().is_terminal(),
                std::io::stdout().is_terminal(),
                std::io::stderr().is_terminal(),
            ];
            (ttys, crate::engine::bridge::accepted().is_some())
        },
        crate::engine::terminal_background,
    )
}

/// [`asked_background`] kept in `cell`, with `screen` set when the TUI
/// asks, `terminals` saying whether stdin, stdout and stderr are each a
/// terminal and whether this is a TUI's bridged child, and `ask` asking.
/// Nothing for inputs not the process's; once per `cell` otherwise.
fn ask_once_in(
    cell: &OnceLock<Option<Appearance>>,
    inputs: &Inputs,
    screen: &std::sync::atomic::AtomicBool,
    terminals: impl FnOnce() -> ([bool; 3], bool),
    ask: impl FnOnce() -> Option<Appearance>,
) -> Option<Appearance> {
    if !inputs.process {
        return None;
    }
    *cell.get_or_init(|| {
        let (ttys, bridged) = terminals();
        let screen = screen.load(std::sync::atomic::Ordering::SeqCst);
        asks_terminal(inputs, ttys, bridged, screen)
            .then(ask)
            .flatten()
    })
}

/// `inputs` with what a plain run's query got (`asked`) as the background
/// the terminal said, recorded in `state` for the inputs made later
/// ([`Inputs::of_process`]), unless the terminal had said one already.
fn keep_asked(state: &mut State, inputs: Inputs, asked: Option<Appearance>) -> Inputs {
    match asked {
        Some(bg) if state.learnt.is_none() => {
            state.learnt = Some(bg);
            inputs.with_background(bg)
        }
        _ => inputs,
    }
}

/// The terminals known to answer the background query at once, by
/// `TERM_PROGRAM`: only they are asked, so a slow answer is rare.
const ANSWERING_TERMINALS: [&str; 7] = [
    "Apple_Terminal",
    "iTerm.app",
    "WezTerm",
    "ghostty",
    "kitty",
    "tmux",
    "vscode",
];

/// The CI hosts whose log viewer is known to be dark.
const DARK_CI: [&str; 2] = ["GITHUB_ACTIONS", "BUILDKITE"];

/// Where the viewer is not at this machine: another CI host, or SSH. The
/// generic `CI` says so too, by [`crate::ci::ci_value_marks_ci`].
const REMOTE: [&str; 4] = ["CIRCLECI", "GITLAB_CI", "SSH_CONNECTION", "SSH_TTY"];

/// Whether a plain run asks its terminal's background: a terminal known to
/// answer at once ([`ANSWERING_TERMINALS`], or kitty by its
/// `KITTY_WINDOW_ID` or `TERM` of `xterm-kitty`); stdin, stdout and stderr
/// are all a terminal (`ttys`), so no pager such as `less` reads the
/// terminal meanwhile and has its modes undone; not a TUI's bridged child,
/// whose TUI said it (`bridged`); not a bare `aspect` opening the TUI,
/// which asks itself (`screen`); not run by a coding agent, whose output
/// nobody sees on a terminal; not on CI ([`DARK_CI`], [`REMOTE`]), where
/// nobody is at the terminal; not with `COLORFGBG` set, which says it; not
/// over SSH ([`REMOTE`]) or in a Codespace (`CODESPACES`), where a round
/// trip crosses the network and may outlast the wait; and not under Emacs
/// (`INSIDE_EMACS`, or a `TERM` of `eterm…`), whose `term` answers neither
/// query.
fn asks_terminal(inputs: &Inputs, ttys: [bool; 3], bridged: bool, screen: bool) -> bool {
    let answering = inputs
        .text("TERM_PROGRAM")
        .is_some_and(|p| ANSWERING_TERMINALS.contains(&p.as_str()))
        || inputs.text("KITTY_WINDOW_ID").is_some()
        || inputs.text("TERM").as_deref() == Some("xterm-kitty");
    answering
        && !ttys.contains(&false)
        && !bridged
        && !screen
        && !inputs.coding_agent
        && !inputs.text("TERM").is_some_and(|t| t.starts_with("eterm"))
        && !crate::ci::ci_value_marks_ci(inputs.text("CI"))
        && DARK_CI
            .iter()
            .chain(&REMOTE)
            .chain(&["COLORFGBG", "INSIDE_EMACS", "CODESPACES"])
            .all(|name| inputs.text(name).is_none())
}

/// The process's theme resolved from `inputs` and `axl` under `state`'s
/// lock, the inputs then kept in `state` with what a plain run's query got
/// (`asked`, which the resolution may have asked) as the background learnt
/// ([`keep_asked`]), so a later resolution or take does not ask again.
fn resolve_for_process(
    state: &mut State,
    inputs: Inputs,
    axl: &AxlLayers,
    asked: &OnceLock<Option<Appearance>>,
) -> (Palette, Vec<String>) {
    let resolved = resolve_with(&inputs, axl);
    state.inputs = Some(keep_asked(state, inputs, asked.get().copied().flatten()));
    resolved
}

/// What can be told of the terminal's background, surest first: a CI log
/// viewer known to be dark, `COLORFGBG`, what the terminal reported
/// (`learnt`), then the system's appearance, which says nothing certain about
/// the terminal ([`Seen::System`]) and is not asked on another CI host or
/// over SSH, where the system is not the viewer's.
pub fn seen(
    var: &dyn Fn(&str) -> Option<String>,
    learnt: Option<Appearance>,
    system: fn() -> Option<Appearance>,
) -> Seen {
    if DARK_CI.iter().any(|name| var(name).is_some()) {
        return Seen::Known(Appearance::Dark);
    }
    if let Some(bg) = aspect_theme::background(var("COLORFGBG").as_deref()) {
        return Seen::Known(bg);
    }
    if let Some(bg) = learnt {
        return Seen::Known(bg);
    }
    if REMOTE.iter().any(|name| var(name).is_some()) || crate::ci::ci_value_marks_ci(var("CI")) {
        return Seen::Unknown;
    }
    match system() {
        Some(a) => Seen::System(a),
        None => Seen::Unknown,
    }
}

/// The system's light or dark preference. On macOS,
/// `AppleInterfaceStyle` read in process (`Dark`, or absent for light).
/// TODO: Linux's freedesktop `color-scheme` and Windows'
/// `AppsUseLightTheme` are not read yet; there the answer is unknown.
#[cfg(target_os = "macos")]
pub fn system_appearance() -> Option<Appearance> {
    use core_foundation::base::{CFType, CFTypeRef, TCFType};
    use core_foundation::string::{CFString, CFStringRef};

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFPreferencesAnyApplication: CFStringRef;
        fn CFPreferencesCopyAppValue(key: CFStringRef, application: CFStringRef) -> CFTypeRef;
    }
    let key = CFString::from_static_string("AppleInterfaceStyle");
    // SAFETY: both are valid CFStrings; the result follows the create rule,
    // so wrapping it releases it.
    let value = unsafe {
        CFPreferencesCopyAppValue(key.as_concrete_TypeRef(), kCFPreferencesAnyApplication)
    };
    if value.is_null() {
        return Some(Appearance::Light);
    }
    let value = unsafe { CFType::wrap_under_create_rule(value) };
    let style = value.downcast::<CFString>()?.to_string();
    Some(if style == "Dark" {
        Appearance::Dark
    } else {
        Appearance::Light
    })
}

/// See the macOS version.
#[cfg(not(target_os = "macos"))]
pub fn system_appearance() -> Option<Appearance> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const ON: StreamColor = StreamColor {
        stdout: true,
        stderr: true,
    };

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let vars: Vec<(String, OsString)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect();
        move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone())
    }

    fn home(config: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".aspect/themes")).unwrap();
        std::fs::write(dir.path().join(".aspect/config.json"), config).unwrap();
        dir
    }

    fn no_system() -> Option<Appearance> {
        None
    }

    fn system_light() -> Option<Appearance> {
        Some(Appearance::Light)
    }

    fn never() -> Option<Appearance> {
        panic!("the system probe must not run")
    }

    /// Streams that take no colour get no theme, and no SGR, or `mono`
    /// under `NO_COLOR`, but the same warnings as coloured ones, asking
    /// nothing of the system or the terminal for them.
    #[test]
    fn plain_streams_warn_as_coloured_ones_and_no_color_keeps_mono_for_the_full_screen() {
        let dir = home(r#"{"settings": {"theme": {"name": "nope", "appearance": "dim"}}}"#);
        let off = StreamColor {
            stdout: false,
            stderr: false,
        };
        let (plain, w) = resolve(off, env(&[]), Some(dir.path()), never);
        assert_eq!(plain.depth(), None);
        assert_eq!(plain.sgr("error"), "");
        let (_, coloured) = resolve(ON, env(&[("COLORFGBG", "15;0")]), Some(dir.path()), never);
        assert_eq!(w, coloured);
        assert_eq!(w.len(), 2, "{w:?}");
        let (_, w) = resolve(off, env(&[("ASPECT_THEME", "drak")]), None, never);
        assert!(w.iter().any(|w| w.contains("\"drak\"")), "{w:?}");
        let (mono, w) = resolve(off, env(&[("NO_COLOR", "1")]), Some(dir.path()), never);
        assert_eq!(mono.theme().name, "mono");
        assert_eq!(mono.params("active"), "7");
        assert_eq!(w, coloured);
        let (_, w) = resolve(off, env(&[]), None, never);
        assert!(w.is_empty(), "{w:?}");
    }

    /// With colour off, a family's variant follows what is known of the
    /// background as a coloured run's does: `COLORFGBG` light finds the
    /// family's only light variant, dark warns there is no dark one, both
    /// piped and coloured, asking the system neither way.
    #[test]
    fn plain_streams_pick_the_variant_a_known_background_does() {
        let dir = home(
            r#"{"settings": {"theme": "solo", "themes": {"solo-light": {"extends": "aspect-light"}}}}"#,
        );
        let off = StreamColor {
            stdout: false,
            stderr: false,
        };
        for (colorfgbg, warns) in [("0;15", false), ("15;0", true)] {
            let vars = [("COLORFGBG", colorfgbg)];
            let (_, plain) = resolve(off, env(&vars), Some(dir.path()), never);
            let (_, coloured) = resolve(ON, env(&vars), Some(dir.path()), never);
            assert_eq!(plain, coloured, "{colorfgbg}");
            assert_eq!(
                plain.iter().any(|w| w.contains("has no dark variant")),
                warns,
                "{colorfgbg}: {plain:?}"
            );
        }
    }

    #[test]
    fn a_known_background_gets_fixed_colours() {
        for vars in [
            &[("GITHUB_ACTIONS", "true")][..],
            &[("BUILDKITE", "true")][..],
            &[("COLORFGBG", "15;0")][..],
        ] {
            let (p, w) = resolve(ON, env(vars), None, never);
            assert!(w.is_empty(), "{w:?}");
            assert_eq!(p.theme().name, "aspect-dark", "{vars:?}");
            assert!(!p.theme().follows_terminal, "{vars:?}");
            assert_eq!(p.params("label.error"), "1;38;5;203", "{vars:?}");
        }
        let (p, _) = resolve(ON, env(&[("COLORFGBG", "0;15")]), None, never);
        assert_eq!(p.theme().name, "aspect-light");
        assert!(!p.theme().follows_terminal);
    }

    #[test]
    fn the_system_appearance_picks_the_variant_only() {
        let (p, _) = resolve(ON, env(&[]), None, system_light);
        assert_eq!(p.theme().name, "aspect-light");
        assert!(p.theme().follows_terminal);
        assert_eq!(p.params("label.error"), "1;31");
        let (p, _) = resolve(ON, env(&[]), None, no_system);
        assert_eq!(p.theme().name, "aspect-dark");
        assert!(p.theme().follows_terminal, "unknown");
        assert_eq!(p.params("muted"), "90");
    }

    #[test]
    fn config_json_chooses_family_appearance_depth_and_bazel_colors() {
        let dir = home(
            r#"{"settings": {"theme": {"name": "colorblind", "appearance": "light", "color_depth": 16, "bazel_colors": "bazel"}}}"#,
        );
        let (p, w) = resolve(ON, env(&[]), Some(dir.path()), never);
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(p.theme().name, "colorblind-light");
        assert!(!p.theme().follows_terminal, "a forced appearance is known");
        assert_eq!(p.depth(), Some(Depth::Ansi16));
        assert_eq!(p.bazel_colors(), aspect_theme::BazelColors::Bazel);
        let (p, _) = resolve(
            ON,
            env(&[("ASPECT_THEME", "high-contrast-dark")]),
            Some(dir.path()),
            never,
        );
        assert_eq!(p.theme().name, "high-contrast-dark");
        let (p, _) = resolve(ON, env(&[("COLORTERM", "truecolor")]), None, no_system);
        assert_eq!(p.depth(), Some(Depth::TrueColor));
        let (p, _) = resolve(ON, env(&[]), None, no_system);
        assert_eq!(p.depth(), Some(Depth::Ansi256));
    }

    #[test]
    fn a_user_family_from_theme_files() {
        let dir = home(r#"{"settings": {"theme": "night"}}"#);
        for (variant, accent) in [("dark", "#ff0000"), ("light", "#0000ff")] {
            std::fs::write(
                dir.path().join(format!(".aspect/themes/night-{variant}.json")),
                format!(
                    r#"{{"family": "night", "extends": "aspect-{variant}", "roles": {{"accent": "{accent}"}}}}"#
                ),
            )
            .unwrap();
        }
        let (p, w) = resolve(ON, env(&[("COLORFGBG", "0;15")]), Some(dir.path()), never);
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(p.theme().name, "night-light");
        assert_eq!(p.params("accent"), "38;5;21");
    }

    #[test]
    fn bad_config_values_warn_and_fall_back() {
        let dir = home(
            r#"{"settings": {"theme": {"name": "nope", "appearance": "dim", "bazel_colors": "off", "color_depth": 8}}}"#,
        );
        let (p, w) = resolve(ON, env(&[("COLORFGBG", "15;0")]), Some(dir.path()), never);
        assert_eq!(p.theme().name, "aspect-dark");
        assert_eq!(p.depth(), Some(Depth::Ansi256));
        assert_eq!(p.bazel_colors(), aspect_theme::BazelColors::Theme);
        assert_eq!(w.len(), 4, "{w:?}");
        // What is wrong with the file is the run's to print, with every
        // reader's (`crate::config_json::queue_warning`), not the theme's.
        let dir = home("[]");
        let (p, w) = resolve(ON, env(&[]), Some(dir.path()), no_system);
        assert_eq!(p.theme().name, "aspect-dark");
        assert!(w.is_empty(), "{w:?}");
    }

    #[test]
    fn hyperlinks_follow_the_terminal() {
        let (p, _) = resolve(
            ON,
            env(&[("TERM_PROGRAM", "iTerm.app"), ("COLORFGBG", "15;0")]),
            None,
            never,
        );
        assert_eq!(p.params("link.file"), "4");
        let (p, _) = resolve(
            ON,
            env(&[("TERM_PROGRAM", "Apple_Terminal"), ("COLORFGBG", "15;0")]),
            None,
            never,
        );
        assert_eq!(p.params("link.file"), "");
        let (p, _) = resolve(
            ON,
            env(&[("TERM_PROGRAM", "iTerm.app"), ("BUILDKITE", "true")]),
            None,
            never,
        );
        assert_eq!(p.params("link.file"), "", "CI");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_macos_probe_answers() {
        assert!(system_appearance().is_some());
    }
}

#[cfg(test)]
mod layer_tests {
    use super::*;
    use serde_json::json;

    const KNOWN_DARK: &[(&str, &str)] = &[("COLORFGBG", "15;0"), ("TERM", "xterm-256color")];

    fn inputs(home: &Path) -> Inputs {
        let on = StreamColor {
            stdout: true,
            stderr: true,
        };
        let var = |name: &str| {
            KNOWN_DARK
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        };
        Inputs::snapshot(on, var, Some(home), || None)
    }

    fn axl_layer(source: &str, theme: Option<&str>, roles: serde_json::Value) -> Layer {
        Layer {
            source: source.into(),
            theme: theme.map(|t| json!(t)),
            roles: roles.as_object().cloned().unwrap_or_default(),
            ..Layer::default()
        }
    }

    /// `show_icons` and `show_logo` are selection settings, as
    /// `bazel_colors` is: a `config.json` selection, else a `config.axl`
    /// `select`, over the theme's own, on or off; a run a coding agent
    /// starts shows no icons and no logo card whatever either says.
    #[test]
    fn a_selection_sets_show_icons_and_show_logo_over_the_themes_own() {
        for key in ["show_icons", "show_logo"] {
            let lit =
                format!(r#""themes": {{"lit": {{"extends": "aspect-dark", "{key}": true}}}}"#);
            let shows = |config: &str, axl: Option<bool>, agent: bool| {
                let home = tempfile::tempdir().unwrap();
                std::fs::create_dir_all(home.path().join(".aspect")).unwrap();
                std::fs::write(home.path().join(".aspect/config.json"), config).unwrap();
                let var = |name: &str| {
                    KNOWN_DARK
                        .iter()
                        .find(|(k, _)| *k == name)
                        .map(|(_, v)| OsString::from(v))
                        .or_else(|| (agent && name == "CLAUDECODE").then(|| "1".into()))
                };
                let on = StreamColor {
                    stdout: true,
                    stderr: true,
                };
                let inputs = Inputs::snapshot(on, var, Some(home.path()), || None);
                let mut repo = Layer {
                    source: ".aspect/config.axl ctx.theme".into(),
                    ..Layer::default()
                };
                if key == "show_icons" {
                    repo.show_icons = axl;
                } else {
                    repo.show_logo = axl;
                }
                let axl = AxlLayers {
                    repo,
                    ..AxlLayers::default()
                };
                let (p, w) = resolve_with(&inputs, &axl);
                assert!(w.is_empty(), "{config}: {w:?}");
                if key == "show_icons" {
                    p.theme().show_icons
                } else {
                    p.theme().show_logo
                }
            };
            let named = |name: &str, show: Option<bool>| {
                let show = show.map_or(String::new(), |b| format!(r#", "{key}": {b}"#));
                format!(r#"{{"settings": {{"theme": {{"name": "{name}"{show}}}, {lit}}}}}"#)
            };
            assert!(!shows("{}", None, false), "{key}: aspect's is off");
            assert!(shows(&named("aspect", Some(true)), None, false), "{key}");
            assert!(shows(&named("lit", None), None, false), "{key}: lit's own");
            assert!(!shows(&named("lit", Some(false)), None, false), "{key}");
            assert!(shows("{}", Some(true), false), "{key}: config.axl on");
            assert!(
                !shows(&named("lit", None), Some(false), false),
                "{key}: config.axl off"
            );
            assert!(
                !shows(&named("aspect", Some(false)), Some(true), false),
                "{key}: config.json over config.axl"
            );
            assert!(
                !shows(&named("aspect", Some(true)), Some(true), true),
                "{key}: a coding agent's run"
            );
        }
    }

    /// The ways `docs/themes.md` gives a theme of your own icons work over
    /// every built-in family and single theme: a theme written in place,
    /// extending each theme the name stands for, and a theme of your own in
    /// `"settings"."themes"`, selected (for a family, a `-dark` and `-light`
    /// pair, so the appearance stays `auto`). Each loads with no warning,
    /// the icon its own and `show_icons` on.
    #[test]
    fn a_theme_of_your_own_with_icons_loads_over_every_built_in() {
        let lib = aspect_theme::Library::default();
        let icons = r#""show_icons": true, "icons": {"lint": "x"}"#;
        for name in aspect_theme::FAMILIES {
            let variants: Vec<String> = ["dark", "light"]
                .iter()
                .map(|v| format!("{name}-{v}"))
                .filter(|v| lib.load(v).is_ok())
                .collect();
            let single = variants.is_empty();
            let parents = if single {
                vec![name.to_owned()]
            } else {
                variants
            };
            let mut configs: Vec<(String, Option<String>)> = parents
                .iter()
                .map(|parent| {
                    (
                        format!(
                            r#"{{"settings": {{"theme": {{"extends": "{parent}", {icons}}}}}}}"#
                        ),
                        None,
                    )
                })
                .collect();
            let mine = |parent: &str| {
                let own = parent.replacen(name, &format!("my-{name}"), 1);
                format!(r#""{own}": {{"extends": "{parent}", {icons}}}"#)
            };
            let themes: Vec<String> = parents.iter().map(|p| mine(p)).collect();
            configs.push((
                format!(
                    r#"{{"settings": {{"theme": "my-{name}", "themes": {{{}}}}}}}"#,
                    themes.join(", ")
                ),
                Some(if single {
                    format!("my-{name}")
                } else {
                    format!("my-{name}-dark")
                }),
            ));
            for (config, chosen) in configs {
                let home = tempfile::tempdir().unwrap();
                std::fs::create_dir_all(home.path().join(".aspect")).unwrap();
                std::fs::write(home.path().join(".aspect/config.json"), &config).unwrap();
                let (p, w) = resolve_with(&inputs(home.path()), &AxlLayers::default());
                assert!(w.is_empty(), "{config}: {w:?}");
                assert_eq!(
                    p.theme().icons.get("lint").map(String::as_str),
                    Some("x"),
                    "{config}"
                );
                assert!(p.theme().show_icons, "{config}");
                if let Some(chosen) = chosen {
                    assert_eq!(p.theme().name, chosen, "{config}");
                }
            }
        }
    }

    fn on() -> StreamColor {
        StreamColor {
            stdout: true,
            stderr: true,
        }
    }

    fn asks_nothing() -> Option<Appearance> {
        panic!("the system probe must not run")
    }

    /// The repository's `config.json` is read as the user's is, below it
    /// and above both `config.axl` files: its name, appearance, depth,
    /// `themes` and role overrides each apply where nothing above sets
    /// them.
    #[test]
    fn the_repositorys_config_json_is_below_the_users_and_above_config_axl() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".aspect")).unwrap();
        let user = home.path().join(".aspect/config.json");
        let repo_dir = tempfile::tempdir().unwrap();
        let repo = repo_dir.path().join("config.json");
        std::fs::write(
            &repo,
            r#"{"settings": {
                "theme": {"name": "team", "color_depth": 24, "bazel_colors": "bazel",
                          "roles": {"accent": 46, "error": 160}},
                "themes": {"team-dark": {"extends": "aspect-dark", "roles": {"success": 21}},
                           "team-light": {"extends": "aspect-light"}}}}"#,
        )
        .unwrap();
        let axl = AxlLayers {
            user: axl_layer(
                "~/.aspect/config.axl ctx.theme",
                Some("colorblind"),
                json!({"accent": 201, "warning": 99}),
            ),
            ..AxlLayers::default()
        };
        let resolved = |config: &str| {
            std::fs::write(&user, config).unwrap();
            let inputs = inputs(home.path()).with_repo_config(Some(repo.clone()));
            let (p, w) = resolve_with(&inputs, &axl);
            assert!(w.is_empty(), "{config}: {w:?}");
            p
        };
        let p = resolved("{}");
        assert_eq!(
            p.theme().name,
            "team-dark",
            "the repository's, over config.axl's"
        );
        assert_eq!(p.params("success"), "38;5;21", "its own theme's role");
        assert_eq!(
            p.params("accent"),
            "38;5;46",
            "its override, over config.axl's"
        );
        assert_eq!(
            p.params("warning"),
            "38;5;99",
            "config.axl's below it applies"
        );
        assert_eq!(p.depth(), Some(Depth::TrueColor));
        assert_eq!(p.bazel_colors(), aspect_theme::BazelColors::Bazel);
        let p = resolved(
            r#"{"settings": {"theme": {"name": "ansi", "color_depth": 256, "bazel_colors": "theme",
                "roles": {"error": 196}}}}"#,
        );
        assert_eq!(p.theme().name, "ansi", "the user's wins");
        assert_eq!(p.depth(), Some(Depth::Ansi256));
        assert_eq!(p.bazel_colors(), aspect_theme::BazelColors::Theme);
        assert_eq!(p.params("error"), "38;5;196", "the user's override on top");
        assert_eq!(p.params("accent"), "38;5;46", "the repository's under it");
        let p = resolved(r#"{"settings": {"theme": {"color_depth": "auto"}}}"#);
        assert_eq!(
            p.depth(),
            Some(Depth::TrueColor),
            "the user's auto decides nothing"
        );
        let p = resolved(r#"{"settings": {"theme": "team-light"}}"#);
        assert_eq!(
            p.theme().name,
            "team-light",
            "the repository's themes, by name"
        );
        let (p, w) = resolve_with(&inputs(home.path()), &axl);
        assert_eq!(
            p.theme().name,
            "aspect-dark",
            "with no repository, its themes cannot be had"
        );
        assert!(
            w[0].contains("no theme or family named \"team-light\""),
            "{w:?}"
        );
    }

    /// A repository's `config.json` that settles the variant (an
    /// `appearance`, or a variant's name) is read at the first lookup, so
    /// neither the system nor the terminal is asked, and the fixed colours
    /// apply.
    #[test]
    fn the_repositorys_appearance_or_variant_asks_nothing() {
        let home = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let repo = repo_dir.path().join("config.json");
        for (config, chosen) in [
            (
                r#"{"settings": {"theme": {"appearance": "light"}}}"#,
                "aspect-light",
            ),
            (r#"{"settings": {"theme": "aspect-light"}}"#, "aspect-light"),
        ] {
            std::fs::write(&repo, config).unwrap();
            let inputs = Inputs::snapshot(on(), |_| None, Some(home.path()), asks_nothing)
                .with_repo_config(Some(repo.clone()));
            let (p, w) = resolve_with(&inputs, &AxlLayers::default());
            assert!(w.is_empty(), "{w:?}");
            assert_eq!(p.theme().name, chosen, "{config}");
            assert!(!p.theme().follows_terminal, "{config}: settled, so known");
        }
    }

    /// A repository's theme values are checked as the user's are, and the
    /// warnings name its file and quote its values escaped.
    #[test]
    fn the_repositorys_bad_values_warn_escaped() {
        let home = tempfile::tempdir().unwrap();
        let repo_dir = tempfile::tempdir().unwrap();
        let repo = repo_dir.path().join("config.json");
        std::fs::write(
            &repo,
            r#"{"settings": {"theme": {"name": "t", "appearance": "\u001b[2J\u009b",
              "color_depth": "\u009b"},
              "themes": {"t": {"extends": "aspect-dark", "show_icons": "\u009b",
                "roles": {"accent": "\u009b"}}}}}"#,
        )
        .unwrap();
        let dark = |name: &str| (name == "COLORFGBG").then(|| OsString::from("15;0"));
        let inputs = Inputs::snapshot(on(), dark, Some(home.path()), asks_nothing)
            .with_repo_config(Some(repo.clone()));
        let (p, w) = resolve_with(&inputs, &AxlLayers::default());
        assert_eq!(p.theme().name, "t");
        assert_eq!(w.len(), 4, "{w:#?}");
        for warning in &w {
            assert!(!warning.chars().any(char::is_control), "{warning:?}");
            assert!(warning.contains("\\u{9b}"), "{warning:?}");
        }
        assert!(
            w.iter()
                .any(|w| w.starts_with(&format!("{} \"settings\"", repo.display()))),
            "names the file: {w:#?}"
        );
    }

    /// Personal beats team: `config.json`, then the user's `config.axl`, then
    /// the repository's, each role override stacked on the one below.
    #[test]
    fn config_json_then_the_users_config_axl_then_the_repos() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".aspect")).unwrap();
        std::fs::write(
            home.path().join(".aspect/config.json"),
            r#"{"settings": {"theme": {"roles": {"accent": 201}}}}"#,
        )
        .unwrap();
        let axl = AxlLayers {
            user: axl_layer(
                "~/.aspect/config.axl ctx.theme",
                Some("colorblind"),
                json!({"error": 196}),
            ),
            repo: axl_layer(
                ".aspect/config.axl ctx.theme",
                Some("high-contrast"),
                json!({"accent": 46, "error": 160, "success": 21, "warning": "purple"}),
            ),
        };
        let (p, w) = resolve_with(&inputs(home.path()), &axl);
        assert_eq!(
            p.theme().name,
            "colorblind-dark",
            "the user's config.axl picks"
        );
        assert_eq!(p.params("accent"), "38;5;201", "config.json over both");
        assert_eq!(
            p.params("error"),
            "38;5;196",
            "the user's config.axl over the repo's"
        );
        assert_eq!(
            p.params("success"),
            "38;5;21",
            "the repo's applies to the user's pick"
        );
        assert_eq!(
            p.params("warning"),
            "38;5;221",
            "a bad value keeps the theme's"
        );
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(
            w[0].starts_with(".aspect/config.axl ctx.theme \"roles\": role \"warning\""),
            "{w:?}"
        );
    }

    #[test]
    fn a_config_axl_family_and_a_clash_with_config_json() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".aspect")).unwrap();
        std::fs::write(
            home.path().join(".aspect/config.json"),
            r#"{"settings": {"themes": {"team-dark": {"extends": "ansi"}}}}"#,
        )
        .unwrap();
        let mut repo = axl_layer(".aspect/config.axl ctx.theme", Some("team"), json!({}));
        repo.themes.insert(
            "team-dark".into(),
            json!({"extends": "aspect-dark", "roles": {"accent": 208}}),
        );
        repo.themes
            .insert("team-light".into(), json!({"extends": "aspect-light"}));
        let axl = AxlLayers {
            user: Layer::default(),
            repo,
        };
        let (p, w) = resolve_with(&inputs(home.path()), &axl);
        assert!(w.is_empty(), "{w:?}");
        assert_eq!(p.theme().name, "team-dark");
        assert_eq!(
            p.params("accent"),
            "36",
            "config.json's team-dark (ansi) wins the name"
        );
    }

    #[test]
    fn no_layers_set_leaves_the_slot_alone() {
        let home = tempfile::tempdir().unwrap();
        let slot = ThemeSlot::new(Arc::new(Palette::plain()));
        refresh(&inputs(home.path()), &AxlLayers::default(), &slot);
        assert_eq!(slot.get().depth(), None);
        let axl = AxlLayers {
            user: Layer::default(),
            repo: axl_layer("r", Some("ansi"), json!({})),
        };
        refresh(&inputs(home.path()), &axl, &slot);
        assert_eq!(slot.get().theme().name, "ansi");
    }
}

#[cfg(test)]
mod background_tests {
    use super::*;

    const ON: StreamColor = StreamColor {
        stdout: true,
        stderr: true,
    };

    fn inputs(vars: &[(&str, &str)], home: Option<&Path>) -> Inputs {
        let vars: Vec<(String, OsString)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), OsString::from(v)))
            .collect();
        let var = move |name: &str| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
        Inputs::snapshot(ON, var, home, || None)
    }

    fn never() -> Option<Appearance> {
        panic!("the system probe must not run")
    }

    const TERM: (&str, &str) = ("TERM", "xterm-256color");

    /// A terminal known to answer the background query.
    const ITERM: (&str, &str) = ("TERM_PROGRAM", "iTerm.app");

    /// The process's query is asked once, and not at all in a TUI's bridged
    /// child, for a TUI that asks itself, or for inputs not the process's.
    #[test]
    fn the_plain_run_query_is_asked_once_where_the_gate_allows() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let process = Inputs {
            process: true,
            ..inputs(&[TERM, ITERM], None)
        };
        let asks = AtomicUsize::new(0);
        let ask = || {
            asks.fetch_add(1, Ordering::SeqCst);
            Some(Appearance::Dark)
        };
        let ttys = || ([true; 3], false);
        let no_screen = AtomicBool::new(false);
        let cell = OnceLock::new();
        assert_eq!(
            ask_once_in(&cell, &process, &no_screen, ttys, ask),
            Some(Appearance::Dark)
        );
        assert_eq!(
            ask_once_in(&cell, &process, &no_screen, ttys, ask),
            Some(Appearance::Dark)
        );
        assert_eq!(asks.load(Ordering::SeqCst), 1, "once");
        let bridged = || ([true; 3], true);
        assert_eq!(
            ask_once_in(&OnceLock::new(), &process, &no_screen, bridged, ask),
            None
        );
        let screen = AtomicBool::new(true);
        assert_eq!(
            ask_once_in(&OnceLock::new(), &process, &screen, ttys, ask),
            None
        );
        let other = inputs(&[TERM], None);
        assert_eq!(
            ask_once_in(&OnceLock::new(), &other, &no_screen, ttys, ask),
            None
        );
        assert_eq!(asks.load(Ordering::SeqCst), 1, "not asked again");
    }

    /// What the query got becomes the background learnt, for the inputs
    /// made later, unless the terminal had said one already.
    #[test]
    fn the_answer_is_kept_as_the_learnt_background() {
        let mut state = State::default();
        let kept = keep_asked(&mut state, inputs(&[TERM], None), Some(Appearance::Dark));
        assert_eq!(
            (state.learnt, kept.learnt),
            (Some(Appearance::Dark), Some(Appearance::Dark))
        );
        let kept = keep_asked(&mut state, inputs(&[TERM], None), Some(Appearance::Light));
        assert_eq!((state.learnt, kept.learnt), (Some(Appearance::Dark), None));
        let mut state = State::default();
        let kept = keep_asked(&mut state, inputs(&[TERM], None), None);
        assert_eq!((state.learnt, kept.learnt), (None, None));
    }

    /// A plain run asks its terminal only with stdin, stdout and stderr all
    /// a terminal, outside CI, SSH, a Codespace, Emacs, a coding agent, a
    /// TUI's bridged child and a TUI that asks itself, and without
    /// `COLORFGBG`.
    #[test]
    fn a_plain_run_asks_its_terminal_only_where_nothing_surer_says() {
        let plain = inputs(&[TERM, ITERM], None);
        let ttys = [true; 3];
        assert!(asks_terminal(&plain, ttys, false, false));
        assert!(
            !asks_terminal(&plain, [false, true, true], false, false),
            "stdin"
        );
        assert!(
            !asks_terminal(&plain, [true, false, true], false, false),
            "stdout piped, to a pager"
        );
        assert!(
            !asks_terminal(&plain, [true, true, false], false, false),
            "stderr"
        );
        assert!(!asks_terminal(&plain, ttys, true, false), "bridged");
        assert!(!asks_terminal(&plain, ttys, false, true), "the TUI asks");
        for var in [
            "GITHUB_ACTIONS",
            "BUILDKITE",
            "CI",
            "COLORFGBG",
            "SSH_CONNECTION",
            "SSH_TTY",
            "CIRCLECI",
            "GITLAB_CI",
            "INSIDE_EMACS",
            "CODESPACES",
            "CLAUDECODE",
        ] {
            let set = inputs(&[TERM, ITERM, (var, "1")], None);
            assert!(!asks_terminal(&set, ttys, false, false), "{var}");
        }
        let eterm = inputs(&[("TERM", "eterm-color"), ITERM], None);
        assert!(!asks_terminal(&eterm, ttys, false, false), "Emacs term");
    }

    /// Only a terminal known to answer at once is asked: each of the list,
    /// and kitty by its `KITTY_WINDOW_ID` or `TERM`, but no other, nor one
    /// that does not say.
    #[test]
    fn only_terminals_known_to_answer_are_asked() {
        let ttys = [true; 3];
        for known in ANSWERING_TERMINALS {
            let set = inputs(&[TERM, ("TERM_PROGRAM", known)], None);
            assert!(asks_terminal(&set, ttys, false, false), "{known}");
        }
        let kitty = inputs(&[("TERM", "xterm-kitty")], None);
        assert!(asks_terminal(&kitty, ttys, false, false), "kitty's TERM");
        let kitty = inputs(&[TERM, ("KITTY_WINDOW_ID", "1")], None);
        assert!(asks_terminal(&kitty, ttys, false, false), "kitty's window");
        for unknown in [
            &[TERM, ("TERM_PROGRAM", "Hyper")][..],
            &[TERM, ("TERM_PROGRAM", "WarpTerminal")],
            &[TERM],
        ] {
            let set = inputs(unknown, None);
            assert!(!asks_terminal(&set, ttys, false, false), "{unknown:?}");
        }
    }

    /// A resolution for the process keeps what the query got as the
    /// background learnt, the first one's and a refresh's alike.
    #[test]
    fn a_process_resolution_keeps_the_answer() {
        let asked = OnceLock::new();
        let _ = asked.set(Some(Appearance::Dark));
        let mut state = State::default();
        resolve_for_process(
            &mut state,
            inputs(&[TERM], None),
            &AxlLayers::default(),
            &asked,
        );
        assert_eq!(state.learnt, Some(Appearance::Dark));
        assert_eq!(
            state.inputs.as_ref().unwrap().learnt,
            Some(Appearance::Dark)
        );
    }

    /// The terminal's answer makes an unknown background known: the
    /// `follow_terminal` roles take their fixed values.
    #[test]
    fn a_learnt_background_gives_the_fixed_colours() {
        let unknown = inputs(&[TERM], None);
        let (p, _) = resolve_with(&unknown, &AxlLayers::default());
        assert_eq!(p.params("search.match"), "1;4");
        assert_eq!(p.theme().background, None);
        let (p, _) = resolve_with(
            &unknown.with_background(Appearance::Dark),
            &AxlLayers::default(),
        );
        assert_eq!(p.params("search.match"), "38;5;230;48;5;58");
        assert_eq!(p.params("label.error"), "1;38;5;203");
        assert_eq!(p.theme().background, Some(Appearance::Dark));
        let (p, _) = resolve_with(
            &unknown.with_background(Appearance::Light),
            &AxlLayers::default(),
        );
        assert_eq!(p.theme().name, "aspect-light");
    }

    #[test]
    fn colorfgbg_and_an_explicit_appearance_beat_a_learnt_background() {
        let light = inputs(&[TERM, ("COLORFGBG", "0;15")], None);
        let (p, _) = resolve_with(
            &light.with_background(Appearance::Dark),
            &AxlLayers::default(),
        );
        assert_eq!(p.theme().name, "aspect-light");
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".aspect")).unwrap();
        std::fs::write(
            home.path().join(".aspect/config.json"),
            r#"{"settings": {"theme": {"appearance": "light"}}}"#,
        )
        .unwrap();
        let forced = inputs(&[TERM], Some(home.path()));
        let (p, _) = resolve_with(
            &forced.with_background(Appearance::Dark),
            &AxlLayers::default(),
        );
        assert_eq!(p.theme().name, "aspect-light");
        assert_eq!(p.theme().background, None, "chosen, not seen");
    }

    /// Learnt before the process has a theme, a background is recorded for
    /// the inputs made later, and nothing is resolved yet. On a state of its
    /// own, not the process's, which other tests read.
    #[test]
    fn a_background_learnt_before_the_theme_waits_for_it() {
        let mut state = State::default();
        learn_into(&mut state, Appearance::Light);
        assert_eq!(state.learnt, Some(Appearance::Light));
        assert!(state.inputs.is_none());
    }

    #[test]
    fn the_system_appearance_is_not_asked_on_ci_or_over_ssh() {
        for var in ["CI", "CIRCLECI", "GITLAB_CI", "SSH_CONNECTION", "SSH_TTY"] {
            let text = |name: &str| (name == var).then(|| "1".to_string());
            assert_eq!(seen(&text, None, never), Seen::Unknown, "{var}");
        }
        let ci_zero = |name: &str| (name == "CI").then(|| "0".to_string());
        let light = || Some(Appearance::Light);
        assert_eq!(
            seen(&ci_zero, None, light),
            Seen::System(Appearance::Light),
            "CI=0"
        );
    }

    /// `--color=yes` into a pipe: the run's theme writes nothing, so the
    /// console asks for one as if the stream took colour.
    #[test]
    fn coloured_inputs_resolve_a_theme_for_a_piped_stream() {
        let off = StreamColor {
            stdout: false,
            stderr: false,
        };
        let piped = Inputs::snapshot(
            off,
            |n| (n == "TERM").then(|| "xterm-256color".into()),
            None,
            || None,
        );
        assert_eq!(resolve_with(&piped, &AxlLayers::default()).0.depth(), None);
        let (p, _) = resolve_with(&piped.coloured(), &AxlLayers::default());
        assert_eq!(p.depth(), Some(Depth::Ansi256));
        assert_eq!(p.params("label.error"), "1;31", "background unknown");
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;

    /// A run's slot is held weakly: one whose `Env` has gone is dropped at
    /// the next publish, and the living ones take the palette.
    #[test]
    fn publish_updates_living_slots_and_drops_ended_ones() {
        let living = ThemeSlot::new(Arc::new(Palette::plain()));
        let ended = ThemeSlot::new(Arc::new(Palette::plain()));
        let mut state = State {
            slots: vec![Arc::downgrade(&living.0), Arc::downgrade(&ended.0)],
            ..State::default()
        };
        drop(ended);
        let dark = Arc::new(Palette::aspect_dark(Depth::Ansi256));
        update_slots(&mut state, &dark);
        assert_eq!(state.slots.len(), 1);
        assert_eq!(living.get().params("error"), "38;5;203");
    }
}

#[cfg(test)]
mod christmas_tests {
    use super::*;

    /// The theme on `today` (`MM-DD`, through `ASPECT_TEST_TODAY`) under
    /// `vars` on a known dark background, with `config` as the user's
    /// `config.json` and `axl` the `config.axl` layers.
    fn on(today: &str, config: &str, vars: &[(&str, &str)], axl: &AxlLayers) -> Theme {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".aspect")).unwrap();
        std::fs::write(home.path().join(".aspect/config.json"), config).unwrap();
        let mut all = vec![
            ("ASPECT_TEST_TODAY", today),
            ("COLORFGBG", "15;0"),
            ("TERM", "xterm-256color"),
        ];
        all.extend_from_slice(vars);
        let var = |name: &str| {
            all.iter()
                .rev()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        };
        let on = StreamColor {
            stdout: true,
            stderr: true,
        };
        let inputs = Inputs::snapshot(on, var, Some(home.path()), || None);
        let (p, w) = resolve_with(&inputs, axl);
        assert!(w.is_empty(), "{config} {vars:?}: {w:?}");
        p.theme().clone()
    }

    fn name(today: &str, config: &str, vars: &[(&str, &str)]) -> String {
        on(today, config, vars, &AxlLayers::default()).name
    }

    fn selects(source: &str, select: impl FnOnce(&mut Layer)) -> Layer {
        let mut layer = Layer {
            source: source.into(),
            ..Layer::default()
        };
        select(&mut layer);
        layer
    }

    #[test]
    fn december_25th_with_nothing_chosen_is_christmas() {
        assert_eq!(name("12-25", "{}", &[]), "christmas-dark");
        assert_eq!(
            name("12-25", "{}", &[("COLORFGBG", "0;15")]),
            "christmas-light"
        );
        assert_eq!(
            name("12-25", "{}", &[("BUILDKITE", "true"), ("CI", "true")]),
            "christmas-dark",
            "on CI too"
        );
        for other in ["12-24", "12-26", "01-25", "12-5", "xmas"] {
            assert_eq!(name(other, "{}", &[]), "aspect-dark", "{other}");
        }
    }

    /// Naming any theme, in any source, turns it off.
    #[test]
    fn a_chosen_theme_turns_it_off() {
        for (config, vars, chosen) in [
            (
                r#"{"settings": {"theme": "aspect"}}"#,
                &[][..],
                "aspect-dark",
            ),
            (
                r#"{"settings": {"theme": {"name": "colorblind", "appearance": "light"}}}"#,
                &[],
                "colorblind-light",
            ),
            (
                r#"{"settings": {"theme": {"extends": "ansi"}}}"#,
                &[],
                "(config.json)",
            ),
            ("{}", &[("ASPECT_THEME", "aspect")], "aspect-dark"),
            (
                "{}",
                &[("ASPECT_THEME", "high-contrast")],
                "high-contrast-dark",
            ),
        ] {
            assert_eq!(name("12-25", config, vars), chosen, "{config} {vars:?}");
        }
        let named = |source: &str| {
            selects(source, |l| {
                l.theme = Some(serde_json::Value::String("aspect".into()))
            })
        };
        for axl in [
            AxlLayers {
                user: named("~/.aspect/config.axl ctx.theme"),
                ..AxlLayers::default()
            },
            AxlLayers {
                repo: named(".aspect/config.axl ctx.theme"),
                ..AxlLayers::default()
            },
        ] {
            assert_eq!(on("12-25", "{}", &[], &axl).name, "aspect-dark", "{axl:?}");
        }
    }

    /// A theme the repository's `config.json` names turns it off too; its
    /// appearance alone does not.
    #[test]
    fn a_theme_the_repositorys_config_json_names_turns_it_off() {
        let repo = tempfile::tempdir().unwrap();
        let path = repo.path().join("config.json");
        let theme = |config: &str| {
            std::fs::write(&path, config).unwrap();
            let home = tempfile::tempdir().unwrap();
            let var = |name: &str| {
                [("ASPECT_TEST_TODAY", "12-25"), ("COLORFGBG", "15;0")]
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| OsString::from(v))
            };
            let on = StreamColor {
                stdout: true,
                stderr: true,
            };
            let inputs = Inputs::snapshot(on, var, Some(home.path()), || None)
                .with_repo_config(Some(path.clone()));
            let (p, w) = resolve_with(&inputs, &AxlLayers::default());
            assert!(w.is_empty(), "{config}: {w:?}");
            p.theme().name.clone()
        };
        assert_eq!(theme(r#"{"settings": {"theme": "aspect"}}"#), "aspect-dark");
        assert_eq!(
            theme(r#"{"settings": {"theme": {"name": "colorblind"}}}"#),
            "colorblind-dark"
        );
        assert_eq!(
            theme(r#"{"settings": {"theme": {"appearance": "dark"}}}"#),
            "christmas-dark",
            "no name, so still Christmas Day"
        );
    }

    /// `appearance`, `bazel_colors`, `show_icons` and role overrides choose
    /// no theme: the default family is still christmas, under them.
    #[test]
    fn a_selection_without_a_name_keeps_it() {
        let config = r#"{"settings": {"theme": {"appearance": "light", "bazel_colors": "bazel", "show_icons": false, "roles": {"accent": 46}}}}"#;
        let theme = on("12-25", config, &[], &AxlLayers::default());
        assert_eq!(theme.name, "christmas-light");
        assert!(!theme.show_icons);
        let axl = AxlLayers {
            repo: selects(".aspect/config.axl ctx.theme", |l| {
                l.appearance = Some(Some(Appearance::Light))
            }),
            ..AxlLayers::default()
        };
        assert_eq!(on("12-25", "{}", &[], &axl).name, "christmas-light");
    }

    /// A coding agent's run gets christmas's colours with the console's
    /// built-in icons and marks, and no logo; `NO_COLOR` is still mono.
    #[test]
    fn a_coding_agent_gets_it_without_icons_and_no_color_is_mono() {
        let theme = on("12-25", "{}", &[("CLAUDECODE", "1")], &AxlLayers::default());
        assert_eq!(theme.name, "christmas-dark");
        assert!(theme.icons.is_empty() && theme.marks.is_empty());
        assert!(!theme.show_icons);
        assert!(theme.logo.is_none());
        let off = StreamColor {
            stdout: false,
            stderr: false,
        };
        let var = |name: &str| match name {
            "ASPECT_TEST_TODAY" => Some("12-25".into()),
            "NO_COLOR" => Some("1".into()),
            _ => None,
        };
        let (p, _) = resolve(off, var, None, || None);
        assert_eq!(p.theme().name, "mono");
    }
}
