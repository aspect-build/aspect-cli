//! The terminal status surface: the lines Aspect itself prints around a task.
//!
//! Eight slots cover them, `banner`, `header`, `phase`, `progress`,
//! `verdict`, `outcome`, `section` and `tip`, each a Jinja2 template rendered
//! with the context documented on [`Slot`]. The runtime renders `banner`,
//! `header`, `verdict` and `outcome`; AXL renders the rest through `ctx.console.render(...)` (see
//! `lib/lifecycle.axl` and `lib/tips.axl`). Bazel's own output, `warn()` / `error()` diagnostics
//! and stdout never pass through here.
//!
//! The `Console` feature (`feature/console.axl`) selects the templates the same
//! way the CI status surfaces do, through four args: `template_preset` names a
//! built-in [`Preset`], `templates` overrides single slots on top of it for
//! every task, and `task_presets` and `task_templates` do the same for one
//! task, keyed by task kind (`lint`) or command path (`worktree add`), the
//! command path winning. A task may also declare its own preset
//! (`task(console_template_preset = ...)`, a [`DeclaredPreset`]), per audience. The preset
//! a task renders with is the first of these that applies:
//!
//! 1. `template_preset` typed on the command line, for every task;
//! 2. the task's `task_presets` entry;
//! 3. `template_preset` set in a `config.axl`;
//! 4. the preset the task declares for the audience ([`Host::coding_agent`]);
//! 5. [`AGENT_PRESET`] for a coding agent, else [`DEFAULT_PRESET`].
//!
//! `templates` apply on top unless the preset came from 2 or 4, and
//! `task_templates` always do, the command path's over the kind's:
//!
//! ```text
//! preset (+ templates)  <  task_templates[<task kind>]  <  task_templates[<command path>]
//! ```
//!
//! A task that pins its preset (`console_template_preset = pinned(...)`) skips 2 and 3
//! and takes neither `templates` nor `task_templates`, nor a `config.axl`'s
//! `verbose`, prints no warning about a config's near-miss task key, and
//! keeps its preset with the `Console` feature disabled: only a preset typed
//! on its own command line changes it (and a typed `--console:verbose` or the
//! environment's level its detail lines). A task pins its preset when another
//! program, not a person, runs it and copies its stderr into its own output.
//!
//! A key that names no task here is inert, so a user-level `config.axl` can
//! name tasks only some repos have; one that is a near miss of a task here
//! (`tset`) gets a warning naming the task it likely meant. Slots and presets
//! are closed sets, so an unknown one fails, naming the near miss when there
//! is one (see [`crate::suggest`]).
//!
//! Two rules keep a template from costing the reader the task's outcome or the
//! log's structure:
//!
//! - An override that fails to render falls back to the selected preset's
//!   template for that slot, with one warning per slot.
//! - Where Buildkite sections open ([`Console::buildkite_groups`]: on
//!   Buildkite, unless the `Console` feature turned them off), `header`,
//!   `phase`, `outcome` and `section` open log sections, their rendered text
//!   the section's title with its leading whitespace dropped. A slot that
//!   renders blank prints no line and opens no section, under every preset,
//!   so a layout that leaves the header out (`answer`, `bare`) leaves the
//!   log as the task's own output alone.
//!
//! An agent that wants another layout sets `template_preset` either way; even
//! `full` set in config keeps detection out.
//!
//! The preset a task renders with also decides whether detail lines (the
//! `INFO:` asides AXL's `detail()` prints) show (see [`crate::diag::verbose`]),
//! unless a verbose level overrides it. The level is the first of these set:
//! the feature's `verbose` arg typed on the command line, `ASPECT_DEBUG` or
//! `ASPECT_VERBOSE` ([`Host::verbose`]), the arg set in a `config.axl`. Only
//! the `debug` level shows AXL's `DEBUG:` lines. Other `INFO:` lines and
//! `WARNING:` and `ERROR:` lines always print.
//!
//! Overrides are compiled when the console is resolved, so a syntax error fails
//! the run before the task starts rather than mid-task.
//!
//! A console never reads the process: whether it colors, which CI host it is
//! on, whether a coding agent runs it and the environment's verbose level
//! come from the [`Host`] it is built with,
//! which a run takes from its [`Env`] ([`Host::of`]) and a test spells out.
//! Whether it folds the log into that host's sections or groups also takes
//! the `Console` feature's switches ([`Console::with_log_groups`]).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Mutex;

use minijinja::{Environment, Value as JinjaValue};

use crate::diag::Verbose;
use crate::engine::store::Env;
use crate::suggest;

/// One line-shaped piece of the terminal surface.
///
/// Every slot's context also carries `buildkite` (bool: whether Buildkite
/// sections open, [`Console::buildkite_groups`], so false under
/// `buildkite_groups = False`), `group_title` (bool: whether this line titles
/// a log group: every `header`, `phase`, `outcome` and `section` line where
/// Buildkite sections open, and the `phase` or `section` line that opens a
/// GitHub Actions group), `github_group_title` (bool: whether this line is
/// the title of a GitHub Actions group, `::group::<title>`, before which
/// GitHub draws its own disclosure triangle, so a built-in layout leaves the
/// heading glyph out of a phase's), `task` (`kind`, `group`, `name`, `path`),
/// `marks` (each verdict's mark, `passed`, `flagged`, `failed` and
/// `cancelled`: `✓`, `✓`, `✗` and `■`, or the theme's `marks`) and
/// `icons_on` (bool: the console shows icons, under `emoji` or a theme that
/// sets `show_icons` under any preset but `agent`, [`Console::shows_icons`];
/// a built-in layout then puts a phase's emoji after the `▸` of its heading
/// and group title (before the title alone in a GitHub Actions group's),
/// and a task's own section's icon before its title, and
/// the verdict's `timings` carry the phases' emoji).
///
/// On CI a slot prints exactly what its template renders: a non-blank
/// `header`, `phase`, `outcome` or `section` line also opens the log group,
/// with that text as its title (on Buildkite; a folded `phase` and a
/// `section` on GitHub Actions); a blank one prints nothing and opens
/// nothing. Where a slot has `highlight_style`, it
/// is the ANSI escape that opens the line's highlight and `highlight_reset`
/// the one that closes it; both are empty when color is off. Every slot also
/// gets a `<role>_style` key for each of [`LAYOUT_ROLES`], a `.` in the role
/// read as `_` (`phase.title` is `phase_title_style`), the escape that opens
/// the theme's role, and `reset`, which closes any of them; all are empty when
/// color is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Slot {
    /// Identity line above the header, shown only on a TTY or a recognized CI
    /// host. Context: `line` (the whole built-in line, pre-styled), `version`,
    /// `debug_build` (bool), `docs_url`, `highlight_style`, `highlight_reset`,
    /// and `card`: the logo card's rows, pre-styled, for the first banner of
    /// a process under a theme with `show_logo`, else empty
    /// ([`crate::banner::runtime_card`]). `full` and `emoji` print the card
    /// where there is one, else the line.
    Banner,
    /// Opening line. Context: `label`, `icon` (the task's: the theme's
    /// `task` icon, else 🎬, or empty where the theme hides it; a built-in
    /// layout shows it after the `▸` where `icons_on`), `theme_sets_icon`
    /// (whether the theme sets that icon, so a layout can keep a default of
    /// its own otherwise, as `emoji`'s Buildkite title keeps `:aspect:`),
    /// `highlight_style`, `highlight_reset`.
    Header,
    /// A phase entry, or the title of a phase's log group where groups open:
    /// a Buildkite section ([`Console::buildkite_groups`]) or a GitHub
    /// Actions group (`group_title`). As a title, the phase's first update
    /// (`text`) prints after it as a `progress` line in the group, without
    /// the phase's `title` and `emoji`.
    /// Context: `name` (the phase's id), `retry_of` (the id of the phase it
    /// retries, or empty), `title`, `emoji` (the theme's `phase.<name>`
    /// icon, else its `phase.<retry_of>` one, else the phase's own),
    /// `highlight_style`,
    /// `highlight_reset`, `text`, `continued` (an update to the phase
    /// already shown, rather than its start).
    Phase,
    /// A mid-phase update. Context: `text`; `name`, `retry_of`, `title`, `emoji`,
    /// `highlight_style`, `highlight_reset` when the update names its phase,
    /// but not for an update inside its phase's own group.
    Progress,
    /// Closing line, styled in the verdict's color. Context: `verdict`
    /// (`passed` | `flagged` | `failed`; a cancelled run is `failed`),
    /// `cancelled` (the run was cancelled, as by Ctrl+C or SIGTERM, before it
    /// concluded, and exited non-zero, whatever the code: `verb` is then
    /// `Cancelled`, `glyph` the cancelled mark, `■` unless the theme says
    /// otherwise, and `shortcode` `:no_entry:`), `glyph` (`✓` passed or
    /// flagged, `✗` failed, or the theme's mark, as `marks` has it, which
    /// the built-in presets draw in `verdict.*`), `shortcode` (a Buildkite
    /// emoji, `:white_check_mark:`, `:warning:` or `:x:`, for a user's
    /// template; no built-in preset prints it), `verb`, `highlight_style`, `highlight_reset`, `label`,
    /// `exit_code`, `exit`, `elapsed`, `elapsed_ms`, `timing`, `conclusion`,
    /// `breakdown` (` — 🔨 Build 1.0s`, each phase's emoji the theme's
    /// `phase.<id>` icon if it has one), `plain_breakdown` (the same without
    /// phase emojis), `timings` (` · Build 1.0s`, with the emojis when
    /// `icons_on`, ` · 🔨 Build 1.0s`) and `phases` (every recorded phase,
    /// the synthetic `init` included: `name`, `title`, `emoji`,
    /// `description`, `duration`, `duration_ms`, `interrupted`).
    Verdict,
    /// The heading of the log group everything after the task's own code
    /// prints in (its exit message, the post-task hooks and defers, a hard
    /// error, the verdict line), printed only where Buildkite sections open
    /// ([`Console::open_outcome_group`]): `✓ Passed`. The outcome is settled
    /// by then, since nothing after the task's code can change it. Context:
    /// the verdict's (see `verdict`) but its timing: `verdict`, `cancelled`,
    /// `glyph`, `shortcode`, `verb`, `highlight_style`, `highlight_reset`,
    /// `label`, `exit_code`, `exit`, `conclusion`.
    Outcome,
    /// The title of a log group a task or feature opens itself
    /// (`ctx.console.open_group("section", ...)`), such as the Workflows
    /// runner metadata's; rendered only where log groups open, Buildkite's
    /// or GitHub Actions' (`group_title`). Context: `icon` (an emoji, or
    /// empty), `title`.
    Section,
    /// A tip's first line; its body prints indented under it, and a blank
    /// render prints neither. Context: `id`, `severity` (`warning`,
    /// `important`, `suggestion` or `note`), `emoji` (the severity's),
    /// `icon` (the theme's `tip` icon, empty unless it sets one: `full`
    /// shows it where `icons_on`, and under `emoji` it replaces the
    /// severity's emoji), `title`, `tip_style`
    /// and `id_style` (the escapes that open `TIP` and the id),
    /// `highlight_style` (the severity's), `highlight_reset`, `show` (how
    /// the tip's id shows: `each`, `first` or `end`, an end-of-run tip; empty
    /// for the line saying how to silence a tip) and `verdict` (the run's, as
    /// the verdict's context has it, for a line printed once the task's own
    /// code has ended; empty for one printed while it runs).
    Tip,
}

impl Slot {
    pub const ALL: [Slot; 8] = [
        Slot::Banner,
        Slot::Header,
        Slot::Phase,
        Slot::Progress,
        Slot::Verdict,
        Slot::Outcome,
        Slot::Section,
        Slot::Tip,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Slot::Banner => "banner",
            Slot::Header => "header",
            Slot::Phase => "phase",
            Slot::Progress => "progress",
            Slot::Verdict => "verdict",
            Slot::Outcome => "outcome",
            Slot::Section => "section",
            Slot::Tip => "tip",
        }
    }

    pub fn from_name(name: &str) -> Option<Slot> {
        Slot::ALL.into_iter().find(|s| s.name() == name)
    }

    fn opens_buildkite_section(self) -> bool {
        matches!(
            self,
            Slot::Header | Slot::Phase | Slot::Outcome | Slot::Section
        )
    }

    fn parse(name: &str, at: &str) -> Result<Slot, String> {
        Slot::from_name(name).ok_or_else(|| {
            format!(
                "Console {at}: {name:?} is not a slot{}",
                suggest::did_you_mean_then(
                    name,
                    Slot::ALL.map(Slot::name),
                    "; ",
                    &format!("expected one of {}", Slot::ALL.map(Slot::name).join(", ")),
                ),
            )
        })
    }
}

/// A named built-in layout: one template per [`Slot`]. The `Console` feature's
/// `template_preset` arg lists the same names and describes each.
pub struct Preset {
    pub name: &'static str,
    /// Detail lines print under it unless the `verbose` arg says otherwise.
    verbose: bool,
    banner: &'static str,
    header: &'static str,
    phase: &'static str,
    progress: &'static str,
    verdict: &'static str,
    outcome: &'static str,
    section: &'static str,
    tip: &'static str,
}

impl Preset {
    fn template(&self, slot: Slot) -> &'static str {
        match slot {
            Slot::Banner => self.banner,
            Slot::Header => self.header,
            Slot::Phase => self.phase,
            Slot::Progress => self.progress,
            Slot::Verdict => self.verdict,
            Slot::Outcome => self.outcome,
            Slot::Section => self.section,
            Slot::Tip => self.tip,
        }
    }
}

/// The verdict after its leading `→ ` and its icon, up to the phase
/// breakdown.
macro_rules! verdict_text {
    () => {
        concat!(
            "{{ highlight_style }}{{ verb }}{{ highlight_reset }} ",
            "{{ label }}{{ exit }}{{ timing }}",
            "{% if conclusion %} · {{ conclusion }}{% endif %}",
        )
    };
}

/// A tip's first line, `TIP[id] <emoji> severity: title`; `$emoji` is the
/// emoji and its space, or nothing.
macro_rules! tip_line {
    ($emoji:expr) => {
        concat!(
            "{{ tip_style }}TIP{{ highlight_reset }}{{ id_style }}[{{ id }}]{{ highlight_reset }} ",
            $emoji,
            "{{ highlight_style }}{{ severity }}{{ highlight_reset }}: {{ title }}",
        )
    };
}

/// A slot's named icon, its `icon` key ([`ICONS`]), and a space where the
/// console shows icons (`icons_on`) and the icon isn't empty, else nothing:
/// the header's (the theme's `task` icon or 🎬, which the task's heading
/// takes, [`task_heading`]) and a tip's (the theme's `tip` icon, which the
/// layouts without `emoji`'s tip emoji take).
macro_rules! named_icon {
    () => {
        "{% if icons_on and icon %}{{ icon }} {% endif %}"
    };
}

/// The verdict's mark in its role, the `marks` key's (`✓` passed or
/// flagged, `✗` failed, `■` cancelled, unless the theme says otherwise):
/// every built-in preset that marks its verdict uses it.
macro_rules! verdict_mark {
    () => {
        concat!(
            "{% if cancelled %}",
            styled!("verdict_cancelled_style", "{{ marks.cancelled }}"),
            "{% elif verdict == 'failed' %}",
            styled!("verdict_failure_style", "{{ marks.failed }}"),
            "{% elif verdict == 'flagged' %}",
            styled!("verdict_success_style", "{{ marks.flagged }}"),
            "{% else %}",
            styled!("verdict_success_style", "{{ marks.passed }}"),
            "{% endif %}",
        )
    };
}

/// The verdict's verb in its outcome's role, `verdict.verb.passed`,
/// `.flagged`, `.failed` or `.cancelled`, each `@verdict.verb` unless the
/// theme says otherwise, picked as [`verdict_mark`] picks the mark.
macro_rules! verdict_verb {
    () => {
        concat!(
            "{% if cancelled %}",
            styled!("verdict_verb_cancelled_style", "{{ verb }}"),
            "{% elif verdict == 'failed' %}",
            styled!("verdict_verb_failed_style", "{{ verb }}"),
            "{% elif verdict == 'flagged' %}",
            styled!("verdict_verb_flagged_style", "{{ verb }}"),
            "{% else %}",
            styled!("verdict_verb_passed_style", "{{ verb }}"),
            "{% endif %}",
        )
    };
}

/// The `full` layout's verdict glyph and verb, `✓ Passed`, in the verdict's
/// roles: the verdict line's start and the whole `outcome` heading.
macro_rules! full_verdict_head {
    () => {
        concat!(verdict_mark!(), " ", verdict_verb!())
    };
}

/// The `full` layout's verdict line, set off by a blank line above it,
/// ending on the phase timings (` · 🔧 Setup 0ms` where the console shows
/// icons).
macro_rules! full_verdict {
    () => {
        concat!(
            "\n",
            full_verdict_head!(),
            " {{ label }}{% if exit_code %} (exit {{ exit_code }}){% endif %}{{ timing }}",
            "{% if conclusion %} · {{ conclusion }}{% endif %}{{ timings }}",
        )
    };
}

/// The error for a verdict [`verdict_mark`] doesn't know, naming the near
/// miss and the known ones.
pub fn unknown_verdict_error(verdict: &str) -> String {
    format!(
        "unknown verdict {verdict:?}{} (known: {})",
        crate::suggest::did_you_mean(verdict, VERDICTS),
        VERDICTS.join(", ")
    )
}

/// The theme roles the `full` layout styles its parts with: the task's line
/// (`task` for its glyph and verb, `task.label` for what runs), a phase's
/// heading (`phase`, `phase.title`), its updates (`phase.update` for the
/// glyph, `phase.text`), and the verdict (`verdict.success`,
/// `verdict.failure`, `verdict.cancelled` for its glyph, `verdict.verb` and
/// the verb's role for each outcome, `verdict.verb.passed`, `.flagged`,
/// `.failed` and `.cancelled`, which the built-in layouts draw it in).
/// Every slot gets their escapes ([`Slot`]). With the glyph macros below,
/// the one place the layout's look is chosen.
pub const LAYOUT_ROLES: [&str; 14] = [
    "task",
    "task.label",
    "phase",
    "phase.title",
    "phase.update",
    "phase.text",
    "verdict.success",
    "verdict.failure",
    "verdict.cancelled",
    "verdict.verb",
    "verdict.verb.passed",
    "verdict.verb.flagged",
    "verdict.verb.failed",
    "verdict.verb.cancelled",
];

/// The Aspect logo's Buildkite shortcode: `emoji`'s task icon where its
/// header titles a Buildkite section and the theme sets no `task` icon, as
/// the logo has no Unicode emoji.
macro_rules! aspect_logo {
    () => {
        ":aspect:"
    };
}

/// A heading's glyph, the task's and each phase's.
macro_rules! heading_glyph {
    () => {
        "▸"
    };
}

/// An update's glyph.
macro_rules! update_glyph {
    () => {
        "▹"
    };
}

/// A passed or flagged verdict's glyph.
macro_rules! success_glyph {
    () => {
        "✓"
    };
}

/// A failed verdict's glyph.
macro_rules! failure_glyph {
    () => {
        "✗"
    };
}

/// A cancelled verdict's glyph, the mark the TUI draws a cancelled run with.
macro_rules! cancelled_glyph {
    () => {
        "■"
    };
}

/// A verdict's built-in glyph, from the glyph macros above, and the
/// `<role>_style` key it is drawn in: `✓` `passed` or `flagged`, `✗`
/// `failed`, `■` `cancelled`. With those macros the one place the default
/// marks are chosen; a theme's `marks` replace them ([`theme_mark`]), and
/// the `glyph` and `marks` context keys and `ctx.console.mark` read from
/// that.
pub fn verdict_mark(verdict: &str) -> Option<(&'static str, &'static str)> {
    match verdict {
        "passed" | "flagged" => Some((success_glyph!(), "verdict_success_style")),
        "failed" => Some((failure_glyph!(), "verdict_failure_style")),
        "cancelled" => Some((cancelled_glyph!(), "verdict_cancelled_style")),
        _ => None,
    }
}

/// The verdicts a mark is drawn for, as `ctx.console.mark` and a theme's
/// `marks` name them.
pub const VERDICTS: [&str; 4] = ["passed", "flagged", "failed", "cancelled"];

/// The mark `theme` draws `verdict` with: its `marks` entry, a flagged
/// run's falling back to its passed one as the built-in marks do, else
/// [`verdict_mark`]'s. `None` for a verdict not in [`VERDICTS`].
pub fn theme_mark<'t>(theme: &'t aspect_theme::Theme, verdict: &str) -> Option<&'t str> {
    let (default, _) = verdict_mark(verdict)?;
    let own = |v: &str| theme.marks.get(v).map(String::as_str);
    Some(match verdict {
        "flagged" => own("flagged").or_else(|| own("passed")).unwrap_or(default),
        _ => own(verdict).unwrap_or(default),
    })
}

/// `$text` in the role whose escape is the context key `$style`, closed only
/// when the role has one.
macro_rules! styled {
    ($style:literal, $text:expr) => {
        concat!(
            "{{ ",
            $style,
            " }}",
            $text,
            "{% if ",
            $style,
            " %}{{ reset }}{% endif %}"
        )
    };
}

/// A phase's text or a later update, `▹ text`.
macro_rules! update_line {
    () => {
        concat!(
            styled!("phase_update_style", update_glyph!()),
            " ",
            styled!("phase_text_style", "{{ text }}")
        )
    };
}

/// The task's header after its glyph (and icon), or after `emoji`'s
/// `:aspect:` on Buildkite: `Running <label>`, in the theme's `task` and
/// `task.label` roles.
macro_rules! task_heading_text {
    () => {
        concat!(
            styled!("task_style", "Running"),
            " ",
            styled!("task_label_style", "{{ label }}"),
        )
    };
}

/// A phase's title in its role.
macro_rules! phase_title {
    () => {
        styled!("phase_title_style", "{{ title }}")
    };
}

/// The task's heading, `▸ Running <label>`, with no shortcode: every
/// preset's header that prints one, on a terminal and as a log group's
/// title, its icon after the glyph where the console shows icons
/// ([`task_icon`], `▸ 🎬 Running <label>`). It and its
/// siblings ([`group_phase`], [`group_section`], [`group_outcome`]) are the
/// one title each kind of log group takes under `full`, `emoji`, `compact`
/// and `agent`, so they never drift apart, but for `emoji`'s Buildkite
/// header, `:aspect: Running <label>`. The task's and each phase's title
/// lead with the heading glyph, as `full`'s terminal headings do, so a
/// phase stands out from a task's own sections, which have none; a GitHub
/// Actions group's title leaves it out, as GitHub draws its own triangle
/// before every group ([`group_phase`]). Where the
/// console shows icons, a phase's emoji follows the glyph and a section's
/// icon leads its title. A preset uses them where `group_title`
/// holds (a Buildkite section, unless `buildkite_groups` is off, or a GitHub
/// Actions group; the header titles only the former) and keeps its own form
/// elsewhere.
macro_rules! task_heading {
    () => {
        concat!(
            styled!("task_style", heading_glyph!()),
            " ",
            named_icon!(),
            task_heading_text!(),
        )
    };
}

/// A phase's heading, `▸ <title>`: `full`'s on a terminal and its group
/// title (see [`task_heading`]), with the phase's emoji between the glyph
/// and the title where the console shows icons ([`phase_icon`]),
/// `▸ 🔨 Build`. Every preset's phase heading has that one shape.
macro_rules! phase_heading {
    () => {
        concat!(
            styled!("phase_style", heading_glyph!()),
            " ",
            phase_icon!(),
            phase_title!()
        )
    };
}

/// A phase's emoji and a space where the console shows icons (`icons_on`)
/// and the phase has one, else nothing: the one icon a phase's heading and
/// group title take ([`phase_heading`]).
macro_rules! phase_icon {
    () => {
        "{% if icons_on and emoji %}{{ emoji }} {% endif %}"
    };
}

/// A phase's group title (see [`task_heading`]): its heading, `▸ <title>`,
/// or nothing for a phase without a title, so it opens no group. A GitHub
/// Actions group's title (`github_group_title`) leaves the glyph out, as
/// GitHub draws its own disclosure triangle before every group: `<title>`, or
/// `🔨 <title>` where the console shows icons. A phase's first update is no
/// part of it: it is the phase's first progress line, inside the group,
/// rather than its name.
macro_rules! group_phase {
    () => {
        concat!(
            "{% if title %}{% if github_group_title %}",
            phase_icon!(),
            phase_title!(),
            "{% else %}",
            phase_heading!(),
            "{% endif %}{% endif %}"
        )
    };
}

/// A task's own section's group title (see [`task_heading`]): its title,
/// with no glyph, led by its icon where the console shows icons
/// (`🚀 Runner metadata`). A section without a title stays blank, icon or
/// not, so it opens no group.
macro_rules! group_section {
    () => {
        "{% if icons_on and icon and title %}{{ icon }} {% endif %}{{ title }}"
    };
}

/// The outcome's group title (see [`task_heading`]): `✓ Passed`,
/// `✓ Flagged`, `✗ Failed` or `■ Cancelled`.
macro_rules! group_outcome {
    () => {
        full_verdict_head!()
    };
}

/// The default layout, without emojis. The same text on a terminal and in a
/// plain CI log.
///
/// The header is `▸ Running <label>` everywhere. Off CI a phase starts with
/// its heading, `▸ Title`, set off by a blank line; its text and every later
/// update are `▹ …` lines. They are not indented: indented lines after a
/// progress row are taken for Bazel's progress area. On CI the log groups
/// take the shared titles ([`task_heading`], [`group_phase`],
/// [`group_section`], [`group_outcome`]), the header and a phase titled by
/// the same headings as on a terminal (a GitHub Actions group's phase
/// title without the glyph, `Build`), and a phase's updates are `▹ …` lines
/// in its group.
const FULL: Preset = Preset {
    name: "full",
    verbose: true,
    // Jinja drops one trailing newline, so two keep the blank line under it.
    banner: concat!(
        "{% if card %}{% for row in card %}{{ row }}{% if not loop.last %}\n{% endif %}",
        "{% endfor %}{% else %}{{ line }}{% endif %}\n\n",
    ),
    header: task_heading!(),
    phase: concat!(
        "{% if group_title %}",
        group_phase!(),
        "{% else %}",
        "{% if not continued %}\n",
        phase_heading!(),
        "{% if text %}\n{% endif %}{% endif %}",
        "{% if text %}",
        update_line!(),
        "{% endif %}",
        "{% endif %}",
    ),
    progress: update_line!(),
    verdict: full_verdict!(),
    outcome: group_outcome!(),
    section: group_section!(),
    tip: tip_line!(named_icon!()),
};

/// `full` with icons on ([`Console::shows_icons`]), plus a header and
/// tips of its own: `full`'s lines, blank lines, styles and roles, with a
/// phase's emoji after the glyph of its heading and group title
/// (`▸ 🔨 Build`, `▸ Setup` for a phase without one; `🔨 Build` and `Setup`
/// as a GitHub Actions group's title), a task's own
/// section's icon before its title (`🚀 Runner metadata`), the phases'
/// emoji in the verdict's timings (`✓ Passed … · 🔨 Build 1.0s`), an
/// emoji on its tips and a task's own lines' `ctx.console.icon` icons. Its
/// header on a terminal is `full`'s with icons on, `▸ 🎬 Running <label>`
/// (the theme's `task` icon in place of 🎬). No host but Buildkite
/// titles a group with the header; there it is `:aspect: Running <label>`,
/// as the Aspect logo has no Unicode emoji and Buildkite draws the
/// shortcode, or the theme's `task` icon in its place
/// (`🎄 Running <label>`). Elsewhere, GitHub Actions included, the header prints in
/// view. As under every preset, a phase that runs Bazel and the outcome
/// open expanded (`+++`); the markers are the runtime's, not the
/// templates'.
const EMOJI: Preset = Preset {
    name: "emoji",
    verbose: true,
    banner: FULL.banner,
    header: concat!(
        "{% if group_title %}{% if not theme_sets_icon %}",
        aspect_logo!(),
        " {% elif icon %}{{ icon }} {% endif %}",
        task_heading_text!(),
        "{% else %}",
        task_heading!(),
        "{% endif %}"
    ),
    phase: FULL.phase,
    progress: FULL.progress,
    verdict: FULL.verdict,
    outcome: FULL.outcome,
    section: FULL.section,
    tip: tip_line!("{% if icon %}{{ icon }}{% else %}{{ emoji }}{% endif %} "),
};

/// The verdict alone on a terminal, on one line, led by `full`'s glyph
/// (`→ ✓ Passed …`). On CI it titles its log
/// groups as `full` does, so its sections and the failing phase's expansion
/// stay; none of those lines print elsewhere.
const COMPACT: Preset = Preset {
    name: "compact",
    verbose: false,
    banner: "",
    header: concat!("{% if group_title %}", task_heading!(), "{% endif %}"),
    phase: concat!("{% if group_title %}", group_phase!(), "{% endif %}"),
    progress: "",
    verdict: concat!("→ ", verdict_mark!(), " ", verdict_text!()),
    outcome: group_outcome!(),
    section: group_section!(),
    tip: FULL.tip,
};

/// `compact` without emojis, for a coding agent reading the output. Its own
/// preset so it can change without changing `compact`. On CI its log groups
/// take `full`'s titles, as `compact`'s do.
const AGENT: Preset = Preset {
    name: "agent",
    verbose: false,
    banner: "",
    header: concat!("{% if group_title %}", task_heading!(), "{% endif %}"),
    phase: concat!("{% if group_title %}", group_phase!(), "{% endif %}"),
    progress: "",
    verdict: concat!("→ ", verdict_text!()),
    outcome: group_outcome!(),
    section: group_section!(),
    tip: FULL.tip,
};

/// No line of Aspect's own around a task: no banner, header, phase,
/// progress, verdict, outcome or section, and detail lines hidden. A tip
/// still prints, with its severity's emoji. The exit code, the task's own
/// output and Bazel's console carry the result. On Buildkite it opens no
/// section; a failure still re-opens the one left open (`^^^ +++`), which
/// is the runtime's, not a template's.
const BARE: Preset = Preset {
    name: "bare",
    verbose: false,
    banner: "",
    header: "",
    phase: "",
    progress: "",
    verdict: "",
    outcome: "",
    section: "",
    tip: EMOJI.tip,
};

/// For a small task whose output is its answer (`aspect auth status`):
/// nothing of Aspect's around a passing run but the banner, tips and INFO
/// lines.
/// `full`'s banner; no header, phase
/// or progress lines, which print before the outcome is known, and no
/// section of its own, so its output never folds under one; `full`'s
/// verdict, outcome and end-of-run tips only when the run did not pass.
/// Detail lines hidden, as under `compact`.
const ANSWER: Preset = Preset {
    name: "answer",
    verbose: false,
    banner: FULL.banner,
    header: "",
    phase: "",
    progress: "",
    verdict: concat!(
        "{% if verdict != 'passed' %}",
        full_verdict!(),
        "{% endif %}"
    ),
    outcome: concat!(
        "{% if verdict != 'passed' %}",
        full_verdict_head!(),
        "{% endif %}"
    ),
    section: "",
    tip: concat!(
        "{% if not (show == 'end' and verdict == 'passed') %}",
        tip_line!(named_icon!()),
        "{% endif %}",
    ),
};

/// The icons a task's own lines can lead with, by what they mark, for
/// `ctx.console.icon`: printed under the `emoji` preset, and under every
/// other but `agent` for a theme that sets `show_icons`; and `day`, the
/// full-screen console's day dividers' (`theme.icon`), and `tip`, a tip's
/// first line's ([`Slot::Tip`]), none unless a theme sets one. The names
/// are public and stable: a theme's `icons` replace them by name
/// ([`IconsAndMarks`]). The one place that knows the default characters.
pub const ICONS: [(&str, &str); 8] = [
    ("task", "🎬"),
    ("lint", "🧹"),
    ("release", "📦"),
    ("dependency", "📐"),
    ("fix", "🛠️"),
    ("reproduce", "🔁"),
    ("day", ""),
    ("tip", ""),
];

/// The icon `theme` draws [`ICONS`]' `name` with ([`icon_over`]).
pub fn theme_icon<'t>(theme: &'t aspect_theme::Theme, name: &str) -> Option<&'t str> {
    icon_over(&theme.icons, name)
}

/// [`ICONS`]' `name` as `icons` (a theme's) draw it: its entry (`""`
/// where it hides the icon), else the built-in one. `None` for a name
/// [`ICONS`] doesn't hold.
fn icon_over<'t>(icons: &'t BTreeMap<String, String>, name: &str) -> Option<&'t str> {
    let (_, builtin) = ICONS.iter().find(|(n, _)| *n == name)?;
    Some(icons.get(name).map_or(*builtin, String::as_str))
}

/// The prefix of a theme icon that replaces a phase's declared emoji:
/// `phase.build` for the phase whose id is `build`.
const PHASE_ICON_PREFIX: &str = "phase.";

/// What is wrong with the names in `theme`'s `icons` and `marks`, one
/// warning each, with a did-you-mean: an icon is one of [`ICONS`] or
/// `phase.<id>`, a mark one of [`VERDICTS`]. Such an entry is inert; the
/// theme's values were checked when it was read
/// ([`aspect_theme::Theme::icons`]).
pub fn theme_icon_mark_warnings(theme: &aspect_theme::Theme) -> Vec<String> {
    let icon_names = ICONS.map(|(n, _)| n);
    let icons = theme.icons.keys().filter(|name| {
        !(icon_names.contains(&name.as_str())
            || name
                .strip_prefix(PHASE_ICON_PREFIX)
                .is_some_and(|id| !id.is_empty()))
    });
    let icons = icons.map(|name| {
        format!(
            "theme {:?}: \"icons\" names {name:?}, which is not an icon{} (known: {}, {PHASE_ICON_PREFIX}<phase id>)",
            theme.name,
            crate::suggest::did_you_mean(name, icon_names),
            icon_names.join(", ")
        )
    });
    let marks = theme
        .marks
        .keys()
        .filter(|name| !VERDICTS.contains(&name.as_str()))
        .map(|name| {
            format!(
                "theme {:?}: \"marks\" names {name:?}, which is not a verdict{} (known: {})",
                theme.name,
                crate::suggest::did_you_mean(name, VERDICTS),
                VERDICTS.join(", ")
            )
        });
    icons.chain(marks).collect()
}

/// The theme's icons and marks as a console draws them: the run's theme's
/// ([`Console::with_palette`]), else the built-in ones.
#[derive(Debug, Clone, Default)]
struct IconsAndMarks {
    /// The theme's `icons`, over [`ICONS`] and a phase's declared emoji.
    icons: BTreeMap<String, String>,
    /// Each of [`VERDICTS`]' mark ([`theme_mark`]).
    marks: BTreeMap<String, String>,
    /// The theme's `show_icons`.
    show_icons: bool,
}

impl IconsAndMarks {
    /// The built-in icons and marks.
    fn builtin() -> IconsAndMarks {
        IconsAndMarks {
            marks: VERDICTS
                .iter()
                .filter_map(|v| Some((v.to_string(), verdict_mark(v)?.0.to_owned())))
                .collect(),
            ..IconsAndMarks::default()
        }
    }

    /// `theme`'s icons and marks over the built-in ones.
    fn of(theme: &aspect_theme::Theme) -> IconsAndMarks {
        IconsAndMarks {
            icons: theme.icons.clone(),
            marks: VERDICTS
                .iter()
                .filter_map(|v| Some((v.to_string(), theme_mark(theme, v)?.to_owned())))
                .collect(),
            show_icons: theme.show_icons,
        }
    }
}

/// Built-in presets, in the order `--help` lists them.
pub const PRESETS: [&Preset; 6] = [&FULL, &EMOJI, &COMPACT, &AGENT, &ANSWER, &BARE];

/// Every built-in preset's template for each slot, in [`PRESETS`] and
/// [`Slot::ALL`] order: what the `Console` feature's `CONSOLE_TEMPLATE_PRESETS`
/// holds, so a config can copy one slot of a preset into `templates`.
pub fn preset_templates() -> impl Iterator<
    Item = (
        &'static str,
        [(&'static str, &'static str); Slot::ALL.len()],
    ),
> {
    PRESETS
        .into_iter()
        .map(|p| (p.name, Slot::ALL.map(|s| (s.name(), p.template(s)))))
}

/// A preset that is gone, and what to say in its place.
const REMOVED_PRESETS: [(&str, &str); 1] = [(
    "plain",
    "was removed: \"full\" is the layout without emojis, and \"emoji\" the one with them",
)];

/// The preset a run uses when nothing selects another.
pub const DEFAULT_PRESET: &str = FULL.name;

/// The preset a run under a coding agent uses when neither the command line
/// nor a `config.axl` selects one.
pub const AGENT_PRESET: &str = AGENT.name;

/// The `Console` feature's `templates`, `task_presets` and `task_templates`,
/// before they are narrowed to one task.
#[derive(Debug, Default, Clone)]
pub struct Overrides {
    templates: BTreeMap<Slot, String>,
    /// Keyed by a task kind or command path, as is `task_presets`.
    task_templates: BTreeMap<String, BTreeMap<Slot, String>>,
    task_presets: BTreeMap<String, String>,
    /// The feature's preset came from the command line, so it beats
    /// `task_presets` and the task's own.
    preset_from_cli: bool,
    /// The feature's preset was set in a `config.axl`, so it beats the
    /// task's own unless the task pins it.
    preset_from_config: bool,
    /// The verbose level, when the command line, the environment or a
    /// `config.axl` overrides the preset's.
    verbose: Option<Verbose>,
}

impl Overrides {
    /// Override `slot` (a slot name) for every task.
    pub fn set(&mut self, slot: &str, template: String) -> Result<(), String> {
        let slot = Slot::parse(slot, "templates")?;
        self.templates.insert(slot, template);
        Ok(())
    }

    /// Override `slot` (a slot name) for the tasks `task` names: a task kind
    /// (`lint`) or a command path (`worktree add`).
    pub fn set_for_task(&mut self, task: &str, slot: &str, template: String) -> Result<(), String> {
        let label = format!("task_templates[{task:?}]");
        task_key(task, &label)?;
        let slot = Slot::parse(slot, &label)?;
        self.task_templates
            .entry(task.to_owned())
            .or_default()
            .insert(slot, template);
        Ok(())
    }

    /// Start the tasks `task` names from the preset `name`, in place of the
    /// feature's preset and `templates`. The name is checked when the console
    /// is resolved.
    pub fn set_preset_for_task(&mut self, task: &str, name: String) -> Result<(), String> {
        task_key(task, &format!("task_presets[{task:?}]"))?;
        self.task_presets.insert(task.to_owned(), name);
        Ok(())
    }

    /// Apply the feature's preset to every task, over `task_presets`: it was
    /// typed on the command line.
    pub fn preset_from_cli(&mut self) {
        self.preset_from_cli = true;
    }

    /// Apply the feature's preset over the task's own unless the task pins
    /// it: a `config.axl` set it.
    pub fn preset_from_config(&mut self) {
        self.preset_from_config = true;
    }

    /// Set the verbose level whatever the preset.
    pub fn set_verbose(&mut self, level: Verbose) {
        self.verbose = Some(level);
    }

    /// Every override with the arg path naming it.
    fn iter(&self) -> impl Iterator<Item = (String, &str)> {
        let flat = self
            .templates
            .iter()
            .map(|(slot, t)| (format!("templates[{:?}]", slot.name()), t.as_str()));
        let scoped = self.task_templates.iter().flat_map(|(task, block)| {
            block.iter().map(move |(slot, t)| {
                (
                    format!("task_templates[{task:?}][{:?}]", slot.name()),
                    t.as_str(),
                )
            })
        });
        flat.chain(scoped)
    }

    /// The preset `task` renders with when it is not the feature's (its
    /// `task_presets` entry or the preset it declares for `host`'s audience),
    /// and the overrides it renders with, by the precedence the module docs
    /// give: `templates` unless the preset is one of those two, then its
    /// kind's `task_templates`, then its command path's; neither for a task
    /// that pins its preset.
    fn for_task<'a>(
        &'a self,
        task: &TaskIdentity,
        own: &'a DeclaredPreset,
        host: &Host,
    ) -> (Option<&'a str>, BTreeMap<Slot, String>) {
        let declared = own.for_audience(host.coding_agent);
        if own.pinned {
            let preset = if self.preset_from_cli { None } else { declared };
            return (preset, BTreeMap::new());
        }
        let preset = self
            .preset_for(task)
            .or(if self.preset_from_cli || self.preset_from_config {
                None
            } else {
                declared
            });
        let mut resolved = match preset {
            Some(_) => BTreeMap::new(),
            None => self.templates.clone(),
        };
        for key in task.scope_keys() {
            if let Some(block) = self.task_templates.get(key) {
                resolved.extend(block.iter().map(|(slot, t)| (*slot, t.clone())));
            }
        }
        (preset, resolved)
    }

    /// A warning for each `task_presets` / `task_templates` key that names no
    /// task here but is a near miss of one that does (see
    /// [`closest_task_key`]), naming every arg the key appears in. A key far
    /// from every task stays silent: a user-level `config.axl` applies to
    /// every repo, and only some of them define the task.
    pub fn near_miss_warnings(&self, task_paths: &[String]) -> Vec<String> {
        let keys: BTreeSet<&str> = self
            .task_presets
            .keys()
            .chain(self.task_templates.keys())
            .map(String::as_str)
            .collect();
        keys.into_iter()
            .filter_map(|key| {
                let closest = closest_task_key(key, task_paths)?;
                let args: Vec<String> = [
                    ("task_presets", self.task_presets.contains_key(key)),
                    ("task_templates", self.task_templates.contains_key(key)),
                ]
                .into_iter()
                .filter(|(_, has)| *has)
                .map(|(arg, _)| format!("{arg}[{key:?}]"))
                .collect();
                let verb = if args.len() == 1 { "names" } else { "name" };
                Some(format!(
                    "Console {} {verb} no task here; did you mean {closest:?}?",
                    args.join(" and ")
                ))
            })
            .collect()
    }

    /// `task`'s `task_presets` entry, the command path's over the kind's.
    fn preset_for(&self, task: &TaskIdentity) -> Option<&str> {
        if self.preset_from_cli {
            return None;
        }
        task.scope_keys()
            .rev()
            .find_map(|key| self.task_presets.get(key))
            .map(String::as_str)
    }
}

/// Identity of the running task, shared by every slot's context.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct TaskIdentity {
    pub kind: String,
    pub group: Vec<String>,
    pub name: String,
    /// `<group…> <kind>`, as typed on the command line.
    pub path: String,
}

/// The console preset a task declares, `task(console_template_preset = ...)` or
/// `pinned(...)` of it: one for people and one for coding agents,
/// either left to the default ([`DEFAULT_PRESET`], [`AGENT_PRESET`]), and
/// whether it is pinned, so that only a preset typed on the task's command
/// line changes it (see the module docs).
#[derive(Debug, Clone, Default, PartialEq, Eq, allocative::Allocative)]
pub struct DeclaredPreset {
    pub human: Option<String>,
    pub agent: Option<String>,
    pub pinned: bool,
}

/// The audiences a task's preset may name, as `console_template_preset`'s dict keys.
pub const AUDIENCES: [&str; 2] = ["human", "agent"];

impl DeclaredPreset {
    /// The preset declared for a coding agent (`agent`) or a person.
    pub fn for_audience(&self, agent: bool) -> Option<&str> {
        if agent {
            self.agent.as_deref()
        } else {
            self.human.as_deref()
        }
    }
}

/// Fail unless `name` is a built-in preset, the error starting with `what`
/// (where it was named, `task console_template_preset`) and naming the near miss.
pub fn check_preset_name(name: &str, what: &str) -> Result<(), String> {
    preset_named(name, what).map(|_| ())
}

impl TaskIdentity {
    /// The keys `task_presets` and `task_templates` name this task by, least
    /// specific first: its kind, then its command path when that differs.
    fn scope_keys(&self) -> impl DoubleEndedIterator<Item = &str> {
        let path = (self.path != self.kind).then_some(self.path.as_str());
        std::iter::once(self.kind.as_str()).chain(path)
    }
}

/// What the console takes from the host it runs on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Host {
    /// Whether the console lines may carry ANSI color: the run's
    /// `std.io.stderr.color`, so every slot, whether the runtime or AXL
    /// renders it, agrees with AXL's own stderr lines.
    pub color: bool,
    /// Whether the run is on Buildkite, where the section slots open log
    /// sections unless [`Console::with_log_groups`] turns them off.
    pub buildkite: bool,
    /// Whether the run is on GitHub Actions ([`crate::ci::github_actions_from`]),
    /// where each phase not shown expanded opens a log group once
    /// [`Console::with_log_groups`] turns them on.
    pub github_actions: bool,
    /// Whether a coding agent runs the process ([`crate::agent`]), so the
    /// base preset is [`AGENT_PRESET`] when nothing chooses one.
    pub coding_agent: bool,
    /// The level `ASPECT_VERBOSE` / `ASPECT_DEBUG` set, which beats a
    /// `config.axl`'s `verbose` and loses to the command line's.
    pub verbose: Option<Verbose>,
}

impl Host {
    /// The host of the run `env` describes: its stderr color, its Buildkite
    /// and GitHub Actions snapshots, whether a coding agent runs it and the
    /// verbose level its environment sets, all resolved once for the run (the process's own, or a test
    /// harness's). Fails on an invalid `ASPECT_VERBOSE`.
    pub fn of(env: &Env) -> Result<Host, String> {
        Ok(Host {
            color: env.stream_color.stderr,
            buildkite: env.buildkite,
            github_actions: env.github_actions,
            coding_agent: env.coding_agent,
            verbose: env.verbose.clone()?,
        })
    }
}

/// The resolved surface for one task run.
#[derive(Debug)]
pub struct Console {
    preset: &'static Preset,
    overrides: BTreeMap<Slot, String>,
    host: Host,
    /// The verbose level: the overridden one, else the preset's.
    verbose: Verbose,
    task: TaskIdentity,
    warned: Mutex<HashSet<Slot>>,
    /// Config warnings, printed under the header; see [`Console::warnings`].
    warnings: Vec<String>,
    /// The `<role>_style` keys and `reset` every slot's context gets; see
    /// [`Console::with_palette`].
    styles: BTreeMap<String, String>,
    /// The theme's icons and marks; see [`Console::with_palette`].
    icons_and_marks: IconsAndMarks,
    /// The log group that is open and whether the task's own code has ended;
    /// see [`Console::open_group`].
    groups: Mutex<Groups>,
    /// The phase ids shown expanded and collapsed whatever their
    /// `Phase.expanded` says; see [`Console::with_group_overrides`].
    expand_groups: BTreeSet<String>,
    collapse_groups: BTreeSet<String>,
    /// Whether Buildkite sections and GitHub Actions groups open on their
    /// host; see [`Console::with_log_groups`].
    log_groups: LogGroups,
    /// The `Console` feature's `expand_last_phase_group_on_failure`: `None` for
    /// `auto`; see [`Console::expand_last_phase_group_on_failure`].
    expand_last_phase_group_on_failure: Option<bool>,
    /// The `verdict` slot's context as the task's own code ended; see
    /// [`Console::set_closing_context`].
    closing: Mutex<Option<JinjaValue>>,
}

/// The log groups a task has opened so far.
#[derive(Debug, Default)]
struct Groups {
    /// The open group, by its id and its plain title and text (`<title> ·
    /// <text>`, its GitHub Actions title), whatever the layout renders around
    /// them on Buildkite. `None` before the first, and on GitHub Actions once
    /// a shown phase or the task's end has ended the last.
    open: Option<String>,
    /// The task's own code has ended ([`Console::open_outcome_group`]), so
    /// no group opens any more.
    ended: bool,
}

/// Which hosts' log folding a console keeps: Buildkite's sections unless the
/// `Console` feature turns them off, GitHub Actions' groups only when it
/// turns them on, since GitHub shows every closed group collapsed and has no
/// way to open one.
#[derive(Debug, Clone, Copy)]
struct LogGroups {
    buildkite: bool,
    github: bool,
}

impl std::fmt::Debug for Preset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

impl Console {
    /// The `full` layout with no overrides, on `host`: what a run without the
    /// `Console` feature (or with it disabled) prints; a task that pins its
    /// preset (`own`) keeps that one.
    pub fn builtin(task: TaskIdentity, own: &DeclaredPreset, host: Host) -> Console {
        let pinned = own
            .pinned
            .then(|| own.for_audience(host.coding_agent))
            .flatten()
            .and_then(|name| preset_named(name, "task console_template_preset").ok());
        Console::new(
            pinned.unwrap_or(&FULL),
            BTreeMap::new(),
            host.verbose,
            task,
            host,
        )
    }

    /// The `bare` layout, no header or verdict, whatever the config says:
    /// for one of the CLI's internal tasks, whose own screen is all it
    /// shows.
    pub fn bare(task: TaskIdentity, host: Host) -> Console {
        Console::new(&BARE, BTreeMap::new(), host.verbose, task, host)
    }

    /// Resolve `preset_name` plus `overrides` for `task`, which declares
    /// `own`, on `host`, by the precedence the module docs give.
    ///
    /// Fails on an unknown preset or an override that does not compile,
    /// wherever it is scoped. An entry for a task this repo lacks is checked but
    /// otherwise inert, as on the CI surfaces: a user-level `config.axl` applies
    /// to every repo, and only some of them define that task. A near miss of a
    /// task here is no error either; [`Overrides::near_miss_warnings`] names it.
    pub fn resolve(
        preset_name: &str,
        overrides: &Overrides,
        task: TaskIdentity,
        own: &DeclaredPreset,
        host: Host,
    ) -> Result<Console, String> {
        for (key, name) in &overrides.task_presets {
            preset_named(name, &format!("Console task_presets[{key:?}]"))?;
        }
        let (own_preset, resolved) = overrides.for_task(&task, own, &host);
        let preset = match own_preset {
            Some(name) => preset_named(name, "task console_template_preset")?,
            None => preset_named(preset_name, "Console template_preset")?,
        };
        let env = Environment::new();
        for (at, template) in overrides.iter() {
            env.template_from_str(template)
                .map_err(|e| format!("Console {at} does not compile: {e}"))?;
        }
        Ok(Console::new(
            preset,
            resolved,
            overrides.verbose,
            task,
            host,
        ))
    }

    fn new(
        preset: &'static Preset,
        overrides: BTreeMap<Slot, String>,
        verbose: Option<Verbose>,
        task: TaskIdentity,
        host: Host,
    ) -> Console {
        Console {
            preset,
            overrides,
            host,
            verbose: verbose.unwrap_or(if preset.verbose {
                Verbose::On
            } else {
                Verbose::Off
            }),
            task,
            warned: Mutex::new(HashSet::new()),
            warnings: Vec::new(),
            styles: layout_styles(None),
            icons_and_marks: IconsAndMarks::builtin(),
            groups: Mutex::new(Groups::default()),
            log_groups: LogGroups {
                buildkite: true,
                github: false,
            },
            expand_groups: BTreeSet::new(),
            collapse_groups: BTreeSet::new(),
            expand_last_phase_group_on_failure: None,
            closing: Mutex::new(None),
        }
    }

    /// This console with Buildkite's log sections and GitHub Actions' log
    /// groups each on or off for its own host. Off, the console lays out as in
    /// a plain log there; [`Console::buildkite`] and [`Console::github_actions`]
    /// still say which host the run is on.
    pub fn with_log_groups(mut self, buildkite: bool, github: bool) -> Console {
        self.log_groups = LogGroups { buildkite, github };
        self
    }

    /// This console with the `Console` feature's
    /// `expand_last_phase_group_on_failure`: `Some` for `true` or `false`, `None` for
    /// `auto` ([`Console::expand_last_phase_group_on_failure`]).
    pub fn with_expand_last_phase_group_on_failure(mut self, expand: Option<bool>) -> Console {
        self.expand_last_phase_group_on_failure = expand;
        self
    }

    /// Whether a failed task (a hard error or a non-zero exit) shows its last
    /// phase's log group expanded ([`Console::open_outcome_group`]): on
    /// Buildkite, `^^^ +++` re-opens the section the task ended in; on GitHub
    /// Actions that group is left unclosed, which GitHub shows expanded when
    /// the step fails. `auto` is on
    /// for Buildkite, whose marker only changes the display, and off for
    /// GitHub Actions, where an unclosed group takes in whatever the step runs
    /// next, so the task must end its step and its failure fail the step.
    /// Asked only where that host's groups are on
    /// ([`Console::buildkite_groups`], [`Console::github_groups`]).
    pub fn expand_last_phase_group_on_failure(&self) -> bool {
        self.expand_last_phase_group_on_failure
            .unwrap_or(self.host.buildkite)
    }

    /// This console with the phase ids the `Console` feature's
    /// `expand_groups` and `collapse_groups` name, which override a phase's
    /// own `Phase.expanded` ([`Console::expand_groups`],
    /// [`Console::collapse_groups`]).
    pub fn with_group_overrides(
        mut self,
        expand: BTreeSet<String>,
        collapse: BTreeSet<String>,
    ) -> Console {
        self.expand_groups = expand;
        self.collapse_groups = collapse;
        self
    }

    /// The phase ids shown expanded whatever their `Phase.expanded` says: an
    /// expanded section on Buildkite, no group on GitHub Actions.
    pub fn expand_groups(&self) -> &BTreeSet<String> {
        &self.expand_groups
    }

    /// The phase ids shown collapsed whatever their `Phase.expanded` says,
    /// over [`Console::expand_groups`] too: a collapsed section on Buildkite,
    /// a group on GitHub Actions.
    pub fn collapse_groups(&self) -> &BTreeSet<String> {
        &self.collapse_groups
    }

    /// This console with [`LAYOUT_ROLES`] styled from `palette`, when the
    /// console lines carry color ([`Host::color`]), and with the icons and
    /// marks of `palette`'s theme. Those are not gated on colour: they are
    /// the run's theme's as `theme.mark` gives them, which under `NO_COLOR`,
    /// or with neither stream taking colour, is a theme with none of its
    /// own, so the built-in ones show, as in a run a coding agent starts,
    /// whose theme has none either (`crate::theme`). Under the `agent`
    /// preset, which a person can pick too, they are always the built-in
    /// ones: its reader takes `✗` for a failure, not a theme's `🪨`. They
    /// are taken once, here: a family's variants share their
    /// icons and marks, so a variant the run switches to later draws the
    /// same, and only a test's `theme.testonly_pin` makes `theme.mark` and
    /// this console differ.
    pub fn with_palette(mut self, palette: &aspect_theme::Palette) -> Console {
        self.styles = layout_styles(self.host.color.then_some(palette));
        self.icons_and_marks = if self.preset.name == AGENT.name {
            IconsAndMarks::builtin()
        } else {
            IconsAndMarks::of(palette.theme())
        };
        self
    }

    /// This console with `warnings` about its config, such as
    /// [`Overrides::near_miss_warnings`], to print under the header.
    pub fn with_warnings(mut self, warnings: Vec<String>) -> Console {
        self.warnings = warnings;
        self
    }

    /// Warnings about the config this console was resolved from. They print
    /// under the header rather than when the console resolves, so on
    /// Buildkite they land in the task's log section with the feature
    /// warnings rather than in whatever section came before it.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Name of the selected preset.
    pub fn preset(&self) -> &'static str {
        self.preset.name
    }

    /// `ctx.console.mark(verdict)`: the verdict's mark ([`Console::plain_mark`])
    /// in its theme role when colour is on, the same under every preset; an
    /// error naming the near miss for another verdict.
    pub fn mark(&self, verdict: &str) -> Result<String, String> {
        let Some((_, role)) = verdict_mark(verdict) else {
            return Err(unknown_verdict_error(verdict));
        };
        let style = self.styles.get(role).map(String::as_str).unwrap_or("");
        let reset = self.styles.get("reset").map(String::as_str).unwrap_or("");
        Ok(format!("{style}{}{reset}", self.plain_mark(verdict)))
    }

    /// The mark of `verdict`, one of [`VERDICTS`], unstyled: the theme's
    /// ([`theme_mark`]), else the built-in one. The verdict context's
    /// `glyph`.
    pub fn plain_mark(&self, verdict: &str) -> &str {
        self.icons_and_marks
            .marks
            .get(verdict)
            .map_or("", String::as_str)
    }

    /// Whether this console shows icons: under `emoji`, and under any other
    /// preset but `agent` where the theme sets `show_icons`. The slots'
    /// `icons_on` context key and the verdict's `timings`' phase emoji.
    pub fn shows_icons(&self) -> bool {
        self.preset.name == EMOJI.name || self.theme_shows_icons()
    }

    /// Whether the theme puts icons where a layout without emoji has a place
    /// for them: its `show_icons`, under every preset but `agent`, whose
    /// reader is a coding agent.
    fn theme_shows_icons(&self) -> bool {
        self.icons_and_marks.show_icons && self.preset.name != AGENT.name
    }

    /// `ctx.console.icon(name)`: the theme's icon of that name, else
    /// [`ICONS`]', and a space where this console shows icons
    /// ([`Console::shows_icons`]); `""` where it does not, or for an icon
    /// the theme hides with `""`. An error naming the near miss for a name
    /// [`ICONS`] doesn't hold.
    pub fn icon(&self, name: &str) -> Result<String, String> {
        let Some(icon) = self.named_icon(name) else {
            return Err(format!(
                "unknown icon {name:?}{} (known: {})",
                crate::suggest::did_you_mean(name, ICONS.map(|(n, _)| n)),
                ICONS.map(|(n, _)| n).join(", ")
            ));
        };
        Ok(if self.shows_icons() && !icon.is_empty() {
            format!("{icon} ")
        } else {
            String::new()
        })
    }

    /// The icon of [`ICONS`]' `name` as the theme draws it: its `icons` entry
    /// (`""` where it hides the icon), else the built-in one; `None` for a
    /// name [`ICONS`] doesn't hold. Whether it shows is the caller's.
    fn named_icon(&self, name: &str) -> Option<&str> {
        icon_over(&self.icons_and_marks.icons, name)
    }

    /// The emoji a phase whose id is `id` shows: the theme's `phase.<id>`
    /// icon, else for a retry its `phase.<retry_of>` one (`phase.build`
    /// for `build_retry_2`), else `declared`, its `Phase.emoji`.
    pub fn phase_emoji<'a>(&'a self, id: &str, retry_of: &str, declared: &'a str) -> &'a str {
        let icon = |id: &str| {
            self.icons_and_marks
                .icons
                .get(&format!("{PHASE_ICON_PREFIX}{id}"))
        };
        icon(id)
            .or_else(|| (!retry_of.is_empty()).then(|| icon(retry_of)).flatten())
            .map_or(declared, String::as_str)
    }

    /// Whether the run is on Buildkite ([`Host::buildkite`]).
    pub fn buildkite(&self) -> bool {
        self.host.buildkite
    }

    /// Whether the section slots open Buildkite log sections: on Buildkite,
    /// unless [`Console::with_log_groups`] turned them off.
    pub fn buildkite_groups(&self) -> bool {
        self.host.buildkite && self.log_groups.buildkite
    }

    /// Whether the run is on GitHub Actions ([`Host::github_actions`]).
    pub fn github_actions(&self) -> bool {
        self.host.github_actions
    }

    /// Whether a task's phases that are not shown expanded open GitHub Actions
    /// log groups: on GitHub Actions, where [`Console::with_log_groups`]
    /// turned them on. Never on Buildkite: a `GITHUB_ACTIONS` an agent's
    /// environment carries does not make its log GitHub's.
    pub fn github_groups(&self) -> bool {
        self.host.github_actions && self.log_groups.github && !self.host.buildkite
    }

    /// GitHub Actions only: annotate the run with the workflow command
    /// `::<level> <properties>::<message>` (`level` is `error`, `warning` or
    /// `notice`), which the run's summary lists, placed at line `line` of
    /// `file` when `file` is not empty (an absolute `file` made relative to
    /// the checkout, see [`annotation_path`]): on a line of its own on the
    /// terminal, never in the task's recorded output, so a history replayed
    /// in a later step does not annotate again. Nothing elsewhere, Buildkite
    /// included.
    pub fn github_annotation(&self, level: &str, message: &str, file: &str, line: usize) {
        if !self.host.github_actions || self.host.buildkite {
            return;
        }
        let file = checkout_path(file).unwrap_or_default();
        let file = file.as_str();
        let escape = |text: &str| {
            text.replace('%', "%25")
                .replace('\r', "%0D")
                .replace('\n', "%0A")
        };
        let properties = if file.is_empty() {
            String::new()
        } else {
            let file = escape(file).replace(':', "%3A").replace(',', "%2C");
            if line > 0 {
                format!(" file={file},line={line}")
            } else {
                format!(" file={file}")
            }
        };
        github_command(&format!("::{level}{properties}::{}", escape(message)), "");
    }

    /// Open a log group, folded or shown, titled by `slot` (`phase` or
    /// `section`) rendered with `context`, and return whether it opened (or
    /// continues), so the caller prints what follows as lines in it. The title
    /// is exactly what the template renders; one that renders blank opens
    /// nothing. One group is open at a time, as GitHub's do not nest; it runs
    /// to the next. A group of the same `id` (a phase's name) and the same
    /// plain `title` and `text` still open is kept, whatever the layout
    /// renders around them ([`group_key`]), so a phase continues the one
    /// opened for it ahead of time (`ph.open_setup_group()`); another phase,
    /// or a layout that renders every phase alike, still opens its own.
    ///
    /// - Where Buildkite sections open ([`Console::buildkite_groups`]): a
    ///   `---` (folded) or `+++` (shown) section titled by the rendered slot.
    /// - Where GitHub Actions groups open ([`Console::github_groups`]): the
    ///   open group ends; a folded one opens `::group::<title>`, the slot
    ///   rendered with `group_title` and `github_group_title` true and its
    ///   ANSI escapes dropped (GitHub prints them as they are in a title); a
    ///   shown one, or one whose title renders blank, opens none, GitHub
    ///   showing what is not in a group. The task's recorded output gets the
    ///   title rendered with `github_group_title` false in the command's
    ///   place, as a replay prints it in view, with no triangle of GitHub's
    ///   before it.
    ///
    /// A phase whose title renders blank on Buildkite opens no section, so
    /// its lines land in the section still open, the previous phase's.
    ///
    /// Nothing opens elsewhere, or once the task's own code has ended
    /// ([`Console::open_outcome_group`]).
    pub fn open_group(&self, slot: Slot, folded: bool, id: &str, context: JinjaValue) -> bool {
        let mut groups = self.groups.lock().expect("log groups");
        if groups.ended {
            return false;
        }
        let key = group_key(id, &context);
        if self.buildkite_groups() {
            let title = self.render(slot, context);
            if is_blank_title(&title) {
                return false;
            }
            if groups.open.as_deref() != Some(key.as_str()) {
                let marker = if folded { "---" } else { "+++" };
                crate::errln!("{marker} {title}");
                groups.open = Some(key);
            }
            return true;
        }
        if !self.github_groups() {
            return false;
        }
        if !folded {
            end_github_group(&mut groups);
            return false;
        }
        let plain_title = |github_group_title: bool| {
            let rendered = self.render(
                slot,
                minijinja::value::merge_maps([
                    context.clone(),
                    minijinja::context! { group_title => true, github_group_title },
                ]),
            );
            // GitHub prints a group title's escapes as they are.
            String::from_utf8_lossy(&bazel::console::ansi::strip(rendered.trim().as_bytes()))
                .into_owned()
        };
        let title = plain_title(true);
        if is_blank_title(&title) {
            // Its lines would land in the open group otherwise.
            end_github_group(&mut groups);
            return false;
        }
        if groups.open.as_deref() == Some(key.as_str()) {
            return true;
        }
        let escaped = title
            .replace('%', "%25")
            .replace('\r', "%0D")
            .replace('\n', "%0A");
        // Ending the open group and opening this one are one write, so no
        // other writer's line lands between them, outside both.
        let end = if groups.open.take().is_some() {
            "::endgroup::\n"
        } else {
            ""
        };
        github_command(&format!("{end}::group::{escaped}"), &plain_title(false));
        groups.open = Some(key);
        true
    }

    /// The task's own code has ended: start the log group everything after
    /// it prints in, its exit message, post-task hooks, defers, hard error
    /// and verdict line, and open no other group from here. `context` is the
    /// `outcome` slot's. Where the task failed on its own and its last group
    /// shows expanded ([`Console::expand_last_phase_group_on_failure`],
    /// `expand_last`), that group is shown first.
    ///
    /// - On Buildkite: `^^^ +++` re-opens the section the task ended in when
    ///   `expand_last`, as it applies to the current section (whatever section
    ///   is open holds the task's output, one it opened or not); then a `+++`
    ///   section titled by the `outcome` slot, `✓ Passed`, unless it renders
    ///   blank.
    /// - On GitHub Actions: the last group ends, so what follows is in view,
    ///   unless `expand_last` leaves it open to the step's end, which GitHub
    ///   shows expanded as the step fails; what follows then prints in it.
    pub fn open_outcome_group(&self, expand_last: bool, context: JinjaValue) {
        let mut groups = self.groups.lock().expect("log groups");
        if groups.ended {
            return;
        }
        groups.ended = true;
        if self.buildkite_groups() {
            if expand_last {
                crate::errln!("^^^ +++");
            }
            let title = self.render(Slot::Outcome, context);
            if !is_blank_title(&title) {
                crate::errln!("+++ {title}");
            }
            groups.open = None;
        } else if !expand_last {
            end_github_group(&mut groups);
        }
    }

    /// Whether the console lines carry ANSI color ([`Host::color`]).
    pub fn color(&self) -> bool {
        self.host.color
    }

    /// Whether detail lines print for this task.
    pub fn verbose(&self) -> bool {
        self.verbose.shows_detail()
    }

    /// The verbose level for this task, which also says whether debug lines
    /// print.
    pub fn verbosity(&self) -> Verbose {
        self.verbose
    }

    /// Render `slot` with `context`, plus the shared `buildkite` and `task`
    /// keys; `buildkite` is whether the section slots open Buildkite sections
    /// ([`Console::buildkite_groups`]), which is what picks their layout.
    /// Returns `""` for a slot the layout leaves blank; where Buildkite
    /// sections open, a section slot's leading whitespace is dropped, as its
    /// text titles the section.
    pub fn render(&self, slot: Slot, context: JinjaValue) -> String {
        self.render_warning(slot, context, true)
    }

    /// The `emoji` of a `phase` or `progress` render's `context` where the
    /// theme replaces it: the theme's icon for the phase the context's
    /// `name` is the id of, or its `retry_of` ([`Console::phase_emoji`]); `None`
    /// where the context names no phase or the theme keeps its emoji.
    fn themed_phase_emoji(&self, slot: Slot, context: &JinjaValue) -> Option<JinjaValue> {
        if !matches!(slot, Slot::Phase | Slot::Progress) {
            return None;
        }
        let text = |key: &str| {
            context
                .get_attr(key)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
        };
        let id = text("name")?;
        let retry_of = text("retry_of").unwrap_or_default();
        let declared = text("emoji").unwrap_or_default();
        let emoji = self.phase_emoji(&id, &retry_of, &declared);
        (emoji != declared).then(|| minijinja::context! { emoji => emoji })
    }

    /// [`Console::render`], a template that fails to render warning about it
    /// once when `warn`, silently falling back to the preset's when not.
    fn render_warning(&self, slot: Slot, context: JinjaValue, warn: bool) -> String {
        let themed_emoji = self.themed_phase_emoji(slot, &context);
        // `merge_maps` takes a key from the last map that has it, so a
        // context's own `group_title` or header `icon` beats the default.
        let context = minijinja::value::merge_maps([
            minijinja::context! {
                group_title => self.buildkite_groups() && slot.opens_buildkite_section(),
                github_group_title => false,
            },
            match slot {
                Slot::Header => minijinja::context! {
                    icon => self.named_icon("task"),
                    theme_sets_icon => self.icons_and_marks.icons.contains_key("task"),
                },
                Slot::Tip => minijinja::context! { icon => self.named_icon("tip") },
                _ => JinjaValue::default(),
            },
            minijinja::context! {
                buildkite => self.buildkite_groups(),
                task => JinjaValue::from_serialize(&self.task),
                marks => JinjaValue::from_serialize(&self.icons_and_marks.marks),
                icons_on => self.shows_icons(),
                ..context
            },
            themed_emoji.unwrap_or_default(),
            JinjaValue::from_serialize(&self.styles),
        ]);
        let rendered = match self.overrides.get(&slot) {
            None => render_builtin(self.preset, slot, &context),
            Some(template) => render_str(template, &context).unwrap_or_else(|e| {
                if warn {
                    self.warn_once(slot, &e);
                }
                render_builtin(self.preset, slot, &context)
            }),
        };
        if self.buildkite_groups() && slot.opens_buildkite_section() {
            // The text after a section marker: leading whitespace, such as the
            // line break a terminal layout sets a line off with, would leave
            // the marker untitled.
            return rendered.trim_start().to_owned();
        }
        rendered
    }

    /// Record the `verdict` slot's context as the runtime will render it,
    /// timed as the task's own code ended, for [`Console::shows_verdict`] in
    /// the post-task hooks.
    pub fn set_closing_context(&self, context: JinjaValue) {
        *self.closing.lock().expect("closing context") = Some(context);
    }

    /// Whether a run that ended with `verdict` (`passed`, `flagged` or
    /// `failed`), `cancelled` and `exit_code` gets a closing verdict line:
    /// whether the `verdict` slot renders anything for it, with the rest of
    /// the context the runtime renders it with ([`Console::set_closing_context`];
    /// nothing more before the task's own code ends). For a post-task hook
    /// that prints around every task and should stay as quiet as the layout.
    /// A template that fails to render is not warned about here: the verdict
    /// line itself warns.
    pub fn shows_verdict(&self, verdict: &str, cancelled: bool, exit_code: i32) -> bool {
        let closing = self.closing.lock().expect("closing context").clone();
        // `merge_maps` takes a key from the last map that has it.
        let context = minijinja::value::merge_maps([
            closing.unwrap_or_default(),
            minijinja::context! { verdict => verdict, cancelled => cancelled, exit_code => exit_code },
        ]);
        !self
            .render_warning(Slot::Verdict, context, false)
            .trim()
            .is_empty()
    }

    fn warn_once(&self, slot: Slot, error: &minijinja::Error) {
        if self
            .warned
            .lock()
            .expect("console warning set")
            .insert(slot)
        {
            crate::diag::warn(&format!(
                "Console template for {:?} failed to render ({error}); using the '{}' layout",
                slot.name(),
                self.preset.name
            ));
        }
    }

    /// Print `slot` to stderr, unless it renders blank, its URLs and paths
    /// linked as `print()`'s are (the banner's docs URL). Where Buildkite
    /// sections open ([`Console::buildkite_groups`]) a section slot, the
    /// header, opens a collapsed (`---`) section, unless it renders blank.
    pub fn emit(&self, slot: Slot, context: JinjaValue) {
        let text = self.render(slot, context);
        if text.is_empty() {
            return;
        }
        if self.buildkite_groups() && slot.opens_buildkite_section() {
            crate::errln!("--- {text}");
        } else {
            crate::errln!("{}", crate::out::linked(&text));
            Self::said(slot, &text);
        }
    }

    /// Note a closing line printed (`verdict`, `text` as rendered), for the
    /// bridge's `exit`: none where it rendered empty.
    fn said(slot: Slot, text: &str) {
        if slot == Slot::Verdict && !text.is_empty() {
            crate::engine::bridge::note_closing_line();
        }
    }
}

/// End the GitHub Actions log group `groups` has open, if any.
fn end_github_group(groups: &mut Groups) {
    if groups.open.take().is_some() {
        github_command("::endgroup::", "");
    }
}

/// Whether a rendered group title says nothing: empty once its ANSI escapes
/// are dropped and it is trimmed, as a styled empty title is. Such a title
/// opens no group.
fn is_blank_title(title: &str) -> bool {
    bazel::console::ansi::strip(title.as_bytes())
        .trim_ascii()
        .is_empty()
}

/// What tells one log group from another, whatever the layout renders around
/// it: `id` (a phase's name) and the context's plain `title` and `text`.
fn group_key(id: &str, context: &JinjaValue) -> String {
    let field = |key: &str| {
        context
            .get_attr(key)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_default()
    };
    format!("{id}\n{}\n{}", field("title"), field("text"))
}

/// Write the GitHub Actions workflow command `command` to stderr on a line of
/// its own: GitHub reads a command only at the start of a line, so the line
/// is ended first where stderr may be mid-line (a partial write of the CLI's,
/// or a child given stderr itself), under the same turn as the write. The
/// task's recorded output gets `recorded` as a line instead (a group's
/// title, which stands in for its phase's heading), or nothing when empty.
fn github_command(command: &str, recorded: &str) {
    let recorded = if recorded.is_empty() {
        String::new()
    } else {
        format!("{recorded}\n")
    };
    let _ = crate::out::write_ci_command(2, format!("{command}\n").as_bytes(), recorded.as_bytes());
}

/// The `<role>_style` key of each of [`LAYOUT_ROLES`] and `reset`, from
/// `palette`, or all empty without one.
fn layout_styles(palette: Option<&aspect_theme::Palette>) -> BTreeMap<String, String> {
    let mut styles: BTreeMap<String, String> = LAYOUT_ROLES
        .iter()
        .map(|role| {
            let key = format!("{}_style", role.replace('.', "_"));
            (key, palette.map(|p| p.sgr(role)).unwrap_or_default())
        })
        .collect();
    let reset = if palette.is_some() {
        aspect_theme::RESET
    } else {
        ""
    };
    styles.insert("reset".into(), reset.into());
    styles
}

/// Refuse a `task_presets` / `task_templates` key that is a slot name: it would
/// name no task, so the entry would silently do nothing.
fn task_key(key: &str, label: &str) -> Result<(), String> {
    match Slot::from_name(key) {
        Some(_) => Err(format!(
            "Console {label} names a slot, not a task; key by task kind or command path"
        )),
        None => Ok(()),
    }
}

/// The task key `key` is most likely a typo of, given the command path of
/// every task here (`worktree add`), or `None`: [`suggest::closest`] over
/// every task key, a kind (a path's last word) or a command path.
/// `template_presets.axl` applies the same rule on the CI surfaces.
fn closest_task_key(key: &str, task_paths: &[String]) -> Option<String> {
    let known: BTreeSet<&str> = task_paths
        .iter()
        .flat_map(|path| [path.as_str(), path.rsplit(' ').next().unwrap_or(path)])
        .collect();
    suggest::closest(key, known).map(str::to_owned)
}

/// The built-in preset `name`, or an error starting with `what`, where it was
/// asked for (`Console template_preset`).
fn preset_named(name: &str, what: &str) -> Result<&'static Preset, String> {
    if let Some((_, why)) = REMOVED_PRESETS.iter().find(|(gone, _)| *gone == name) {
        return Err(format!("{what}: template preset {name:?} {why}"));
    }
    PRESETS.into_iter().find(|p| p.name == name).ok_or_else(|| {
        format!(
            "{what}: unknown template preset {name:?}{}",
            suggest::did_you_mean_then(
                name,
                PRESETS.map(|p| p.name),
                "; ",
                &format!("expected one of {}", PRESETS.map(|p| p.name).join(", ")),
            ),
        )
    })
}

fn render_str(template: &str, context: &JinjaValue) -> Result<String, minijinja::Error> {
    Environment::new().render_str(template, context)
}

/// Built-in templates are covered by this module's tests, so a failure here is
/// a bug in a preset; it renders nothing rather than aborting the task.
fn render_builtin(preset: &Preset, slot: Slot, context: &JinjaValue) -> String {
    render_str(preset.template(slot), context).unwrap_or_default()
}

/// `file` relative to the checkout, as a GitHub annotation names it: see
/// [`annotation_path`], with the checkout's `GITHUB_WORKSPACE`. `None` for a
/// file outside the checkout.
pub fn checkout_path(file: &str) -> Option<String> {
    let workspace = std::env::var_os("GITHUB_WORKSPACE").map(std::path::PathBuf::from);
    annotation_path(file, workspace.as_deref())
}

/// `file` as an annotation's `file=` names it: relative to the checkout. A
/// relative `file` is taken as relative to it already. An absolute one is
/// made relative to `workspace` (`GITHUB_WORKSPACE`, the checkout) when that
/// is set, else to the git toplevel that holds it. `None` for an absolute
/// `file` outside the checkout, which GitHub could not place.
fn annotation_path(file: &str, workspace: Option<&std::path::Path>) -> Option<String> {
    let path = std::path::Path::new(file);
    if !path.is_absolute() {
        return Some(file.to_owned());
    }
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let relative = |root: &std::path::Path| {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_owned());
        path.strip_prefix(&root)
            .ok()
            .map(|rest| rest.to_string_lossy().into_owned())
    };
    match workspace.filter(|w| !w.as_os_str().is_empty()) {
        Some(workspace) => relative(workspace),
        None => path
            .ancestors()
            .skip(1)
            .find(|dir| dir.join(".git").exists())
            .and_then(relative),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An absolute path is made relative to the workspace when one is set,
    /// else to the git toplevel holding it; one outside the checkout, an rc
    /// in another repository among them, is not placed.
    #[test]
    fn annotation_path_is_relative_to_the_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let rc = repo.join("examples/nested/.bazelrc");
        std::fs::create_dir_all(rc.parent().unwrap()).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(&rc, "").unwrap();
        let file = rc.to_str().unwrap();

        assert_eq!(
            annotation_path(file, Some(&repo)).as_deref(),
            Some("examples/nested/.bazelrc")
        );
        assert_eq!(
            annotation_path(file, None).as_deref(),
            Some("examples/nested/.bazelrc")
        );
        assert_eq!(
            annotation_path(file, Some(&repo.join("examples"))).as_deref(),
            Some("nested/.bazelrc")
        );
        assert_eq!(
            annotation_path(".bazelrc", None).as_deref(),
            Some(".bazelrc")
        );

        let outside = dir.path().join("home.bazelrc");
        std::fs::write(&outside, "").unwrap();
        assert_eq!(
            annotation_path(outside.to_str().unwrap(), Some(&repo)),
            None
        );
        assert_eq!(annotation_path(outside.to_str().unwrap(), None), None);

        // An rc in another repository: outside the workspace, though a git
        // toplevel holds it.
        let other = dir.path().join("other");
        std::fs::create_dir_all(other.join(".git")).unwrap();
        let other_rc = other.join(".bazelrc");
        std::fs::write(&other_rc, "").unwrap();
        assert_eq!(
            annotation_path(other_rc.to_str().unwrap(), Some(&repo)),
            None
        );
    }

    fn task() -> TaskIdentity {
        TaskIdentity {
            kind: "test".into(),
            group: vec![],
            name: "test".into(),
            path: "test".into(),
        }
    }

    fn console(preset: &str, overrides: &Overrides, buildkite: bool) -> Console {
        let host = Host {
            buildkite,
            ..Host::default()
        };
        Console::resolve(preset, overrides, task(), &DeclaredPreset::default(), host).unwrap()
    }

    fn verdict(failed: bool) -> JinjaValue {
        minijinja::context! {
            verdict => if failed { "failed" } else { "passed" },
            glyph => if failed { "✗" } else { "✓" },
            shortcode => if failed { ":x:" } else { ":white_check_mark:" },
            verb => if failed { "Failed" } else { "Passed" },
            highlight_style => "", highlight_reset => "",
            label => "test task",
            exit_code => if failed { 3 } else { 0 },
            exit => if failed { " (exit 3)" } else { "" },
            elapsed => "1.2s", elapsed_ms => 1200,
            timing => " in 1.2s",
            conclusion => "4 tests",
            breakdown => " — 🔨 Build 1.0s",
            plain_breakdown => " — Build 1.0s",
            timings => " · Build 1.0s",
            cancelled => false,
            phases => Vec::<JinjaValue>::new(),
        }
    }

    /// A run that failed once it was cancelled, with the runtime's cancelled
    /// verb, glyph and shortcode.
    fn cancelled_verdict() -> JinjaValue {
        minijinja::context! {
            exit_code => 8, exit => " (exit 8)", cancelled => true,
            verb => "Cancelled", glyph => "■", shortcode => ":no_entry:",
            ..verdict(true)
        }
    }

    /// A `phase` render of the Build phase: its start, or with `continued` a
    /// later update to it.
    fn phase(text: &str, continued: bool) -> JinjaValue {
        minijinja::context! {
            title => "Build", emoji => "🔨", highlight_style => "<s>", highlight_reset => "<r>",
            text => text, continued => continued,
        }
    }

    fn header() -> JinjaValue {
        minijinja::context! { label => "test task", highlight_style => "<c>", highlight_reset => "<r>" }
    }

    /// `theme` at 256 colours.
    fn palette(theme: aspect_theme::Theme) -> aspect_theme::Palette {
        aspect_theme::Palette::new(theme, Some(aspect_theme::Depth::Ansi256), false)
    }

    /// The theme `def` defines, as a user's `themes` entry would, with no
    /// warnings.
    fn theme(def: serde_json::Value) -> aspect_theme::Theme {
        let library = aspect_theme::Library {
            config: [("t".to_owned(), def)].into(),
            ..Default::default()
        };
        let theme = library.load("t").unwrap();
        assert_eq!(theme.warnings, Vec::<String>::new());
        theme
    }

    /// A festive theme of the test's own: a mark for each verdict, icons
    /// for `lint` and the `build` phase, and `show_icons`.
    fn festive() -> aspect_theme::Palette {
        palette(theme(serde_json::json!({
            "extends": "aspect-dark",
            "show_icons": true,
            "icons": {"lint": "📜", "phase.build": "🧸"},
            "marks": {"passed": "🎄", "flagged": "🔔", "failed": "🪨", "cancelled": "⛄"},
        })))
    }

    /// The built-in `christmas` theme's dark variant.
    fn christmas() -> aspect_theme::Palette {
        palette(aspect_theme::Theme::builtin("christmas-dark").unwrap())
    }

    /// `preset` on Buildkite or not, drawing with `palette`'s glyphs.
    fn themed(preset: &str, buildkite: bool, palette: &aspect_theme::Palette) -> Console {
        console(preset, &Overrides::default(), buildkite).with_palette(palette)
    }

    /// A Build phase's render with its id, `build`, for a theme's
    /// `phase.build` icon to replace its 🔨.
    fn named_phase(text: &str) -> JinjaValue {
        minijinja::context! { name => "build", ..phase(text, false) }
    }

    fn text(t: &str) -> JinjaValue {
        minijinja::context! { text => t }
    }

    /// `emoji` on a terminal is `full` with emojis: the header and a phase's
    /// heading with an emoji after the glyph (`▸ 🎬 Running`, `▸ 🔨 Build`;
    /// a phase without one is `full`'s), and `full`'s `▹` updates, progress
    /// lines and verdict, the phases' emoji in its `timings` coming from the
    /// runtime. Its slots but the header and tip are `full`'s own templates.
    #[test]
    fn emoji_is_full_with_emojis_on_a_terminal() {
        for slot in [
            Slot::Banner,
            Slot::Phase,
            Slot::Progress,
            Slot::Verdict,
            Slot::Outcome,
            Slot::Section,
        ] {
            assert_eq!(EMOJI.template(slot), FULL.template(slot), "{slot:?}");
        }
        let c = console("emoji", &Overrides::default(), false);
        let full = console("full", &Overrides::default(), false);
        let both = |slot, context: JinjaValue| {
            (c.render(slot, context.clone()), full.render(slot, context))
        };
        assert_eq!(
            c.render(
                Slot::Banner,
                minijinja::context! { line => "Aspect CLI v1" }
            ),
            "Aspect CLI v1\n"
        );
        assert_eq!(
            both(Slot::Header, header()),
            (
                "▸ 🎬 Running test task".to_owned(),
                "▸ Running test task".to_owned()
            )
        );
        assert_eq!(
            both(Slot::Phase, phase("Building", false)),
            (
                "\n▸ 🔨 Build\n▹ Building".to_owned(),
                "\n▸ Build\n▹ Building".to_owned()
            )
        );
        assert_eq!(c.render(Slot::Phase, phase("", false)), "\n▸ 🔨 Build");
        let unmarked = [
            minijinja::context! { title => "Work", emoji => "", text => "" },
            phase("12 of 40", true),
        ];
        for context in unmarked {
            let (emoji, full) = both(Slot::Phase, context);
            assert_eq!(emoji, full);
        }
        for context in [
            text("12 of 40"),
            minijinja::context! { title => "Build", emoji => "🔨", text => "12 of 40" },
        ] {
            assert_eq!(
                both(Slot::Progress, context),
                ("▹ 12 of 40".to_owned(), "▹ 12 of 40".to_owned())
            );
        }
        let (emoji, full) = both(Slot::Verdict, verdict(true));
        assert_eq!(emoji, full);
    }

    /// `context` as a slot renders for a GitHub Actions group title when
    /// `github`, `group_title` and `github_group_title` set as the runtime
    /// sets them there; as is for a Buildkite render, which takes `group_title`
    /// from the console.
    fn with_group_title(context: JinjaValue, github: bool) -> JinjaValue {
        if github {
            minijinja::value::merge_maps([
                context,
                minijinja::context! { group_title => true, github_group_title => true },
            ])
        } else {
            context
        }
    }

    /// A phase's render context, with an emoji, passed through
    /// [`with_group_title`].
    fn phase_title_context(github: bool) -> JinjaValue {
        with_group_title(
            minijinja::context! { title => "Build", emoji => "🔨", highlight_style => "<s>", highlight_reset => "<r>", text => "Building" },
            github,
        )
    }

    /// A task's own section's render context, with an icon, passed through
    /// [`with_group_title`].
    fn section_title_context(github: bool) -> JinjaValue {
        with_group_title(
            minijinja::context! { icon => "🚀", title => "Runner metadata" },
            github,
        )
    }

    /// `full`, `compact` and `agent` title their log groups alike, with
    /// `full`'s titles from the shared fragments: the header with the
    /// heading glyph (no `:aspect:`), a phase's heading (the glyph and its
    /// title, no emoji, `:aspect:` or first update), a task's own section's
    /// title alone (no glyph or icon) and the outcome. They are the same on
    /// Buildkite and for a line that titles a GitHub Actions group, but for
    /// the phase's glyph, which a GitHub Actions group's title leaves out.
    /// On a terminal `compact` and `agent` print
    /// no header or phase line; `answer` and `bare` title no group anywhere.
    /// A phase without a title titles no group under any preset, on
    /// Buildkite or GitHub Actions, the glyph or `emoji`'s emoji
    /// notwithstanding.
    #[test]
    fn group_opening_presets_share_fulls_ci_titles() {
        let bk_titles = |preset: &str| {
            let bk = console(preset, &Overrides::default(), true);
            [
                bk.render(Slot::Header, header()),
                bk.render(Slot::Phase, phase_title_context(false)),
                bk.render(Slot::Section, section_title_context(false)),
                bk.render(Slot::Outcome, verdict(false)),
                bk.render(Slot::Outcome, verdict(true)),
            ]
        };
        let gh_titles = |preset: &str| {
            let gh = console(preset, &Overrides::default(), false);
            [
                gh.render(Slot::Phase, phase_title_context(true)),
                gh.render(Slot::Section, section_title_context(true)),
            ]
        };
        let full = bk_titles("full");
        assert_eq!(
            full,
            [
                "▸ Running test task",
                "▸ Build",
                "Runner metadata",
                "✓ Passed",
                "✗ Failed",
            ]
        );
        assert_eq!(gh_titles("full"), ["Build", "Runner metadata"]);
        for preset in ["compact", "agent"] {
            assert_eq!(bk_titles(preset), full, "{preset}");
            assert_eq!(gh_titles(preset), gh_titles("full"), "{preset}");
        }
        for preset in ["compact", "agent"] {
            let plain = console(preset, &Overrides::default(), false);
            assert_eq!(plain.render(Slot::Header, header()), "", "{preset}");
            assert_eq!(
                plain.render(Slot::Phase, phase_title_context(false)),
                "",
                "{preset}"
            );
        }
        for preset in ["answer", "bare"] {
            for buildkite in [false, true] {
                let c = console(preset, &Overrides::default(), buildkite);
                for github in [false, true] {
                    assert_eq!(
                        c.render(Slot::Phase, phase_title_context(github)),
                        "",
                        "{preset}"
                    );
                    assert_eq!(
                        c.render(Slot::Section, section_title_context(github)),
                        "",
                        "{preset}"
                    );
                }
                assert_eq!(c.render(Slot::Header, header()), "", "{preset}");
            }
        }
        for preset in PRESETS {
            for (buildkite, github) in [(true, false), (false, true)] {
                let c = console(preset.name, &Overrides::default(), buildkite);
                let untitled = with_group_title(
                    minijinja::context! { title => "", emoji => "🔨", text => "Building" },
                    github,
                );
                assert_eq!(
                    c.render(Slot::Phase, untitled),
                    "",
                    "{} (buildkite {buildkite}, github {github})",
                    preset.name
                );
            }
        }
    }

    /// A phase's heading glyph is left out of a GitHub Actions group's title
    /// alone, where GitHub draws its own triangle before every group: under
    /// every preset, with icons shown or not, a group-titling preset's
    /// GitHub Actions title is the phase's emoji where icons show and its
    /// title (`🔨 Build`, `Build`), while its Buildkite title, a terminal's
    /// heading and the lines GitHub Actions shows in view keep the glyph: a
    /// phase line with `github_groups` off, or one for a phase shown
    /// expanded with it on, which opens no group.
    #[test]
    fn only_a_github_actions_group_title_drops_the_heading_glyph() {
        let plain = |line: String| {
            String::from_utf8_lossy(&bazel::console::ansi::strip(line.trim().as_bytes()))
                .into_owned()
        };
        let shown = palette(theme(
            serde_json::json!({"extends": "aspect-dark", "show_icons": true}),
        ));
        let hidden = palette(aspect_theme::Theme::aspect_dark());
        for preset in PRESETS {
            for (icons, p) in [(true, &shown), (false, &hidden)] {
                let at = format!("{} show_icons={icons}", preset.name);
                let titles = matches!(preset.name, "full" | "emoji" | "compact" | "agent");
                let icon = (preset.name == "emoji" || icons) && preset.name != "agent";
                let title = if icon { "🔨 Build" } else { "Build" };
                let bk = themed(preset.name, true, p);
                let bk_title = plain(bk.render(Slot::Phase, phase_title_context(false)));
                assert_eq!(
                    bk_title,
                    if titles {
                        format!("▸ {title}")
                    } else {
                        String::new()
                    },
                    "{at} Buildkite"
                );
                for (github_actions, github_groups) in [(false, false), (true, false), (true, true)]
                {
                    let gh = Console::resolve(
                        preset.name,
                        &Overrides::default(),
                        task(),
                        &DeclaredPreset::default(),
                        Host {
                            github_actions,
                            ..Host::default()
                        },
                    )
                    .unwrap()
                    .with_log_groups(true, github_groups)
                    .with_palette(p);
                    let at = format!("{at} github={github_actions} github_groups={github_groups}");
                    let in_view = plain(gh.render(Slot::Phase, phase("", false)));
                    if matches!(preset.name, "full" | "emoji") {
                        assert_eq!(in_view, format!("▸ {title}"), "{at} in view");
                    } else {
                        assert!(!in_view.contains('▸'), "{at} in view: {in_view:?}");
                    }
                    let group = plain(gh.render(Slot::Phase, phase_title_context(true)));
                    assert_eq!(group, if titles { title } else { "" }, "{at} group title");
                }
            }
        }
    }

    /// `emoji` titles its log groups alike on Buildkite and GitHub Actions,
    /// but for the glyph a GitHub Actions group's title leaves out: a phase
    /// with its own emoji takes it after the glyph (`▸ 🔨 Build`; `🔨 Build`
    /// on GitHub Actions), one without the glyph alone (`▸ Setup`; `Setup`),
    /// a task's own section with an icon leads with it
    /// (`🚀 Runner metadata`) and one without is plain.
    /// The header, which titles a group on Buildkite alone, is
    /// `:aspect: Running` there. The outcome takes the shared title for each
    /// verdict, whatever shortcode the context carries.
    #[test]
    fn emoji_titles_phases_and_sections_by_their_own_emoji_on_both_hosts() {
        for (buildkite, github) in [(true, false), (false, true)] {
            let host = if buildkite { "buildkite" } else { "github" };
            let c = console("emoji", &Overrides::default(), buildkite);
            let render = |slot, context| c.render(slot, with_group_title(context, github));
            if buildkite {
                assert_eq!(render(Slot::Header, header()), ":aspect: Running test task");
            }
            let glyph = if github { "" } else { "▸ " };
            assert_eq!(
                render(Slot::Phase, phase_title_context(false)),
                format!("{glyph}🔨 Build"),
                "{host}"
            );
            assert_eq!(
                render(
                    Slot::Phase,
                    minijinja::context! { title => "Setup", emoji => "", text => "Running setup" }
                ),
                format!("{glyph}Setup"),
                "{host}"
            );
            assert_eq!(
                render(Slot::Section, section_title_context(false)),
                "🚀 Runner metadata",
                "{host}"
            );
            assert_eq!(
                render(
                    Slot::Section,
                    minijinja::context! { icon => "", title => "Runner metadata" }
                ),
                "Runner metadata",
                "{host}"
            );
            let outcome = |verdict: &str, shortcode: &str, verb: &str| {
                render(
                    Slot::Outcome,
                    minijinja::context! {
                        verdict, shortcode, verb, cancelled => verb == "Cancelled",
                        label => "test task", exit_code => 0,
                    },
                )
            };
            assert_eq!(
                outcome("passed", ":white_check_mark:", "Passed"),
                "✓ Passed"
            );
            assert_eq!(outcome("failed", ":x:", "Failed"), "✗ Failed");
            assert_eq!(outcome("flagged", ":warning:", "Flagged"), "✓ Flagged");
            assert_eq!(outcome("failed", ":no_entry:", "Cancelled"), "■ Cancelled");
        }
    }

    /// No built-in preset puts a shortcode in a log group's title, on
    /// Buildkite or GitHub Actions, or in the header GitHub Actions prints in
    /// view, but `emoji`'s `:aspect:` on its Buildkite header: the Aspect logo
    /// has no Unicode emoji. Every other emoji in a title is Unicode, whatever
    /// the slot, verdict or host.
    #[test]
    fn no_preset_titles_a_group_with_a_shortcode_but_the_aspect_logo() {
        let verdicts = [
            verdict(false),
            minijinja::context! { verdict => "flagged", verb => "Flagged", ..verdict(false) },
            verdict(true),
            cancelled_verdict(),
        ];
        for preset in PRESETS {
            for (buildkite, github) in [(true, false), (false, true)] {
                let c = console(preset.name, &Overrides::default(), buildkite);
                let render = |slot, context| c.render(slot, with_group_title(context, github));
                let mut titles = vec![
                    // The header titles no GitHub Actions group: it prints in view.
                    (Slot::Header, c.render(Slot::Header, header())),
                    (Slot::Phase, render(Slot::Phase, phase_title_context(false))),
                    (
                        Slot::Phase,
                        render(
                            Slot::Phase,
                            minijinja::context! { title => "Setup", emoji => "" },
                        ),
                    ),
                    (
                        Slot::Section,
                        render(Slot::Section, section_title_context(false)),
                    ),
                ];
                for v in &verdicts {
                    titles.push((Slot::Outcome, render(Slot::Outcome, v.clone())));
                }
                for (slot, title) in titles {
                    let title = match (preset.name, slot, buildkite) {
                        ("emoji", Slot::Header, true) => title
                            .strip_prefix(":aspect: ")
                            .unwrap_or_else(|| panic!("emoji's Buildkite header: {title:?}"))
                            .to_owned(),
                        _ => title,
                    };
                    let parts: Vec<&str> = title.split(':').collect();
                    let shortcode = parts.len() > 2
                        && parts[1..parts.len() - 1].iter().any(|name| {
                            name.chars().any(|c| c.is_ascii_lowercase())
                                && name.chars().all(|c| {
                                    c.is_ascii_lowercase()
                                        || c.is_ascii_digit()
                                        || "_+-".contains(c)
                                })
                        });
                    assert!(
                        !shortcode,
                        "{} {slot:?} buildkite={buildkite}: {title:?}",
                        preset.name
                    );
                }
            }
        }
    }

    /// No built-in preset's phase heading carries the phase's first update,
    /// on a terminal, on Buildkite or in a GitHub Actions group title: the
    /// update is a line of its own, if the preset prints one.
    #[test]
    fn no_preset_puts_the_first_update_in_a_phase_heading() {
        for preset in PRESETS {
            for (buildkite, github) in [(false, false), (true, false), (false, true)] {
                let c = console(preset.name, &Overrides::default(), buildkite);
                let line = c.render(
                    Slot::Phase,
                    with_group_title(phase("Uploading results", false), github),
                );
                let headings: Vec<&str> = line.lines().filter(|l| l.contains("Build")).collect();
                if matches!(preset.name, "full" | "emoji") {
                    assert_eq!(
                        headings.len(),
                        1,
                        "{} (buildkite {buildkite}, github {github}) heads the phase: {line:?}",
                        preset.name
                    );
                }
                for heading in headings {
                    assert!(
                        !heading.contains("Uploading"),
                        "{} (buildkite {buildkite}, github {github}): {line:?}",
                        preset.name
                    );
                }
            }
        }
    }

    /// A Buildkite title that renders blank opens no section, styling or an
    /// emoji's prefix around it notwithstanding: a section with an icon but
    /// no title, a phase with an emoji but no title.
    #[test]
    fn a_blank_buildkite_title_opens_no_section() {
        let mut styled = Overrides::default();
        styled
            .set("phase", "{{ '\x1b[1m' }}{{ title }}{{ '\x1b[0m' }}".into())
            .unwrap();
        for (preset, overrides) in [
            ("full", Overrides::default()),
            ("emoji", Overrides::default()),
            ("full", styled),
        ] {
            let c = console(preset, &overrides, true);
            assert!(
                !c.open_group(
                    Slot::Section,
                    true,
                    "metadata",
                    minijinja::context! { icon => "🚀", title => "" },
                ),
                "{preset}: a blank section"
            );
            assert!(
                !c.open_group(
                    Slot::Phase,
                    true,
                    "build",
                    minijinja::context! { title => "", emoji => "🔨", text => "Building" },
                ),
                "{preset}: a blank phase"
            );
            assert!(c.groups.lock().unwrap().open.is_none(), "{preset}");
        }
    }

    /// Every preset marks a verdict, if it marks it at all, with `✓`
    /// (passed, flagged), `✗` (failed) or `■` (cancelled), on a terminal and
    /// on Buildkite, its verdict line and its outcome title alike; none
    /// prints an emoji mark or a shortcode, whatever the context carries.
    #[test]
    fn every_preset_marks_a_verdict_with_full_s_glyphs() {
        let flagged =
            || minijinja::context! { verdict => "flagged", verb => "Flagged", ..verdict(false) };
        let cases = [
            (verdict(false), "✓"),
            (flagged(), "✓"),
            (verdict(true), "✗"),
            (cancelled_verdict(), "■"),
        ];
        for preset in PRESETS {
            for buildkite in [false, true] {
                let c = console(preset.name, &Overrides::default(), buildkite);
                for (context, glyph) in &cases {
                    for slot in [Slot::Verdict, Slot::Outcome] {
                        let line = c.render(slot, context.clone());
                        let marked = !matches!(
                            (preset.name, slot),
                            ("agent", Slot::Verdict) | ("bare", _) | ("answer", _)
                        );
                        if marked {
                            assert!(
                                line.contains(glyph),
                                "{} {slot:?} buildkite={buildkite}: {line:?}",
                                preset.name
                            );
                        }
                        for emoji in [
                            "✅",
                            "❌",
                            "⛔",
                            "⚠️",
                            ":white_check_mark:",
                            ":x:",
                            ":warning:",
                            ":no_entry:",
                        ] {
                            assert!(
                                !line.contains(emoji),
                                "{} {slot:?} buildkite={buildkite}: {line:?}",
                                preset.name
                            );
                        }
                    }
                }
            }
        }
    }

    /// `icon` gives each named icon and a space under `emoji` alone, and
    /// nothing under every other preset, with a theme that sets no
    /// `show_icons`.
    #[test]
    fn icon_is_shown_under_emoji_alone() {
        let aspect = palette(aspect_theme::Theme::aspect_dark());
        for (name, glyph) in ICONS {
            for c in [
                console("emoji", &Overrides::default(), false),
                console("emoji", &Overrides::default(), false).with_palette(&aspect),
            ] {
                let shown = if glyph.is_empty() {
                    String::new()
                } else {
                    format!("{glyph} ")
                };
                assert_eq!(c.icon(name).unwrap(), shown);
            }
            for preset in PRESETS.iter().filter(|p| p.name != "emoji") {
                let c = console(preset.name, &Overrides::default(), false).with_palette(&aspect);
                assert_eq!(c.icon(name).unwrap(), "", "{} {name}", preset.name);
            }
        }
        assert_eq!(
            ICONS,
            [
                ("task", "🎬"),
                ("lint", "🧹"),
                ("release", "📦"),
                ("dependency", "📐"),
                ("fix", "🛠️"),
                ("reproduce", "🔁"),
                ("day", ""),
                ("tip", ""),
            ]
        );
    }

    /// An unknown icon name fails under every preset, naming the near miss
    /// and the known names.
    #[test]
    fn an_unknown_icon_fails() {
        for preset in PRESETS {
            let err = console(preset.name, &Overrides::default(), false)
                .icon("lnt")
                .unwrap_err();
            assert_eq!(
                err,
                "unknown icon \"lnt\"; did you mean \"lint\"? (known: task, lint, release, dependency, fix, reproduce, day, tip)",
                "{}",
                preset.name
            );
        }
    }

    /// A theme's `marks` lead every verdict a preset marks, its line and
    /// its outcome title on a terminal and on Buildkite, and the `glyph`
    /// and `ctx.console.mark` of each verdict, a flagged run's falling back
    /// to the passed mark when the theme sets none for it; colour stays the
    /// `verdict.*` roles'.
    #[test]
    fn a_themes_marks_lead_every_verdict() {
        let flagged =
            || minijinja::context! { verdict => "flagged", verb => "Flagged", ..verdict(false) };
        let cases = [
            (verdict(false), "passed", "🎄"),
            (flagged(), "flagged", "🔔"),
            (verdict(true), "failed", "🪨"),
            (cancelled_verdict(), "cancelled", "⛄"),
        ];
        let fest = festive();
        for preset in PRESETS.iter().filter(|p| p.name != "agent") {
            for buildkite in [false, true] {
                let c = themed(preset.name, buildkite, &fest);
                for (context, name, mark) in &cases {
                    assert_eq!(c.plain_mark(name), *mark);
                    assert_eq!(c.mark(name).unwrap(), *mark, "colour off: unstyled");
                    for slot in [Slot::Verdict, Slot::Outcome] {
                        let line = c.render(slot, context.clone());
                        let marked = !matches!(preset.name, "bare" | "answer");
                        if marked {
                            assert!(
                                line.contains(mark) && !line.contains(['✓', '✗', '■']),
                                "{} {slot:?} buildkite={buildkite}: {line:?}",
                                preset.name
                            );
                        }
                    }
                }
            }
        }
        let passed_only = palette(theme(serde_json::json!({
            "extends": "aspect-dark", "marks": {"passed": "🎄"}
        })));
        for preset in ["full", "emoji", "compact"] {
            let c = themed(preset, false, &passed_only);
            let line = c.render(Slot::Verdict, flagged());
            assert!(
                line.contains("🎄 ") && !line.contains('✓'),
                "{preset}: a flagged run takes the passed mark: {line:?}"
            );
            assert_eq!(c.mark("flagged").unwrap(), "🎄");
        }
        let bk = themed("full", true, &fest);
        assert_eq!(bk.render(Slot::Outcome, verdict(true)), "🪨 Failed");
        assert_eq!(
            themed("emoji", true, &fest).render(Slot::Outcome, cancelled_verdict()),
            "⛄ Cancelled"
        );
        let coloured = Console::resolve(
            "full",
            &Overrides::default(),
            task(),
            &DeclaredPreset::default(),
            Host {
                color: true,
                ..Host::default()
            },
        )
        .unwrap()
        .with_palette(&fest);
        assert_eq!(
            coloured.mark("failed").unwrap(),
            format!("{}🪨{}", fest.sgr("verdict.failure"), aspect_theme::RESET)
        );
    }

    /// A theme's `verdict.verb.passed`, `.flagged`, `.failed` and
    /// `.cancelled` each draw their outcome's verb, on the verdict line and
    /// the outcome heading, on a terminal and on Buildkite.
    #[test]
    fn a_themes_verb_role_draws_its_outcomes_verb() {
        let verbs = palette(theme(serde_json::json!({
            "extends": "aspect-dark",
            "roles": {
                "verdict.verb.passed": 21, "verdict.verb.flagged": 22,
                "verdict.verb.failed": 23, "verdict.verb.cancelled": 24,
            },
        })));
        let flagged =
            || minijinja::context! { verdict => "flagged", verb => "Flagged", ..verdict(false) };
        let cases = [
            (verdict(false), "Passed", "verdict.verb.passed"),
            (flagged(), "Flagged", "verdict.verb.flagged"),
            (verdict(true), "Failed", "verdict.verb.failed"),
            (cancelled_verdict(), "Cancelled", "verdict.verb.cancelled"),
        ];
        let sgrs: std::collections::BTreeSet<_> =
            cases.iter().map(|(_, _, role)| verbs.sgr(role)).collect();
        assert_eq!(sgrs.len(), 4, "four distinct roles: {sgrs:?}");
        assert!(!sgrs.contains(&verbs.sgr("verdict.verb")));
        for buildkite in [false, true] {
            let host = Host {
                color: true,
                buildkite,
                ..Host::default()
            };
            let c = Console::resolve(
                "full",
                &Overrides::default(),
                task(),
                &DeclaredPreset::default(),
                host,
            )
            .unwrap()
            .with_palette(&verbs);
            for (context, verb, role) in &cases {
                let want = format!("{}{verb}{}", verbs.sgr(role), aspect_theme::RESET);
                for slot in [Slot::Verdict, Slot::Outcome] {
                    let line = c.render(slot, context.clone());
                    assert!(
                        line.contains(&want),
                        "{role} {slot:?} buildkite={buildkite}: {line:?}"
                    );
                }
            }
        }
    }

    /// A theme's `tip` icon leads a tip where icons show under the layouts
    /// without emoji, and replaces the severity's emoji under `emoji` and
    /// `bare`; `agent` shows none.
    #[test]
    fn a_themes_tip_icon_leads_a_tip() {
        let tip = || {
            minijinja::context! {
                id => "x", severity => "suggestion", emoji => "💡", title => "T",
                tip_style => "", id_style => "", highlight_style => "", highlight_reset => "",
            }
        };
        let icon = "TIP[x] 🔔 suggestion: T";
        let plain = "TIP[x] suggestion: T";
        let shown = palette(theme(serde_json::json!({
            "extends": "aspect-dark", "show_icons": true, "icons": {"tip": "🔔"}
        })));
        let hidden = palette(theme(serde_json::json!({
            "extends": "aspect-dark", "icons": {"tip": "🔔"}
        })));
        for (preset, with_show_icons, without) in [
            ("full", icon, plain),
            ("compact", icon, plain),
            ("answer", icon, plain),
            ("emoji", icon, icon),
            ("bare", icon, icon),
            ("agent", plain, plain),
        ] {
            assert_eq!(
                themed(preset, false, &shown).render(Slot::Tip, tip()),
                with_show_icons,
                "{preset} with show_icons"
            );
            assert_eq!(
                themed(preset, false, &hidden).render(Slot::Tip, tip()),
                without,
                "{preset} without show_icons"
            );
        }
    }

    /// `agent` keeps the built-in marks and no icons whatever the theme, for
    /// a coding agent that reads `✗` as a failure: its outcome, its
    /// `ctx.console.mark` and its `ctx.console.icon`.
    #[test]
    fn agent_keeps_the_built_in_marks() {
        let fest = festive();
        for buildkite in [false, true] {
            let c = themed("agent", buildkite, &fest);
            assert_eq!(VERDICTS.map(|v| c.mark(v).unwrap()), ["✓", "✓", "✗", "■"]);
            assert_eq!(c.render(Slot::Outcome, verdict(true)), "✗ Failed");
            assert_eq!(c.icon("lint").unwrap(), "");
        }
    }

    /// A retried phase (`build_retry_2`) takes the theme's icon for its own
    /// id, else for the phase it retries (`retry_of`), else its own emoji.
    #[test]
    fn a_retried_phase_takes_the_icon_of_the_phase_it_retries() {
        let gift = palette(theme(serde_json::json!({
            "extends": "aspect-dark",
            "icons": {"phase.build": "🎁", "phase.test_retry_2": "🍪"}
        })));
        let c = themed("emoji", false, &gift);
        assert_eq!(c.phase_emoji("build_retry_2", "build", "🔨"), "🎁");
        assert_eq!(
            c.phase_emoji("test_retry_2", "test", "🧪"),
            "🍪",
            "its own id first"
        );
        assert_eq!(c.phase_emoji("lint_retry_2", "lint", "🔬"), "🔬");
        assert_eq!(
            c.phase_emoji("build_retry_2", "", "🔨"),
            "🔨",
            "no retry_of"
        );
        let retry = minijinja::context! { name => "build_retry_2", retry_of => "build", ..phase("", false) };
        assert_eq!(c.render(Slot::Phase, retry), "\n▸ 🎁 Build");
    }

    /// A theme's marks replace the built-in ones verdict by verdict; a
    /// flagged run takes its passed mark when it sets none for flagged, as
    /// the built-in marks share `✓`.
    #[test]
    fn a_themes_marks_fall_back_verdict_by_verdict() {
        let some = palette(theme(serde_json::json!({
            "extends": "aspect-dark", "marks": {"passed": "+", "cancelled": "-"}
        })));
        let c = themed("full", false, &some);
        let got = VERDICTS.map(|v| c.plain_mark(v).to_owned());
        assert_eq!(got, ["+", "+", "✗", "-"]);
        let none = themed("full", false, &palette(aspect_theme::Theme::aspect_dark()));
        assert_eq!(
            VERDICTS.map(|v| none.plain_mark(v).to_owned()),
            ["✓", "✓", "✗", "■"]
        );
        assert_eq!(
            VERDICTS.map(|v| Console::bare(task(), Host::default())
                .plain_mark(v)
                .to_owned()),
            ["✓", "✓", "✗", "■"],
            "no palette"
        );
        assert_eq!(
            theme_mark(&aspect_theme::Theme::aspect_dark(), "nope"),
            None
        );
    }

    /// `show_icons` puts a phase's emoji after the `▸` of its heading and
    /// group title under `full` (`▸ 🔨 Build`, on a terminal and on
    /// Buildkite), `compact`'s group title too; not under `agent`, nor
    /// without it. `emoji` shows it either way.
    #[test]
    fn show_icons_puts_a_phases_emoji_where_full_has_a_place() {
        let shown = palette(theme(
            serde_json::json!({"extends": "aspect-dark", "show_icons": true}),
        ));
        let hidden = palette(aspect_theme::Theme::aspect_dark());
        let terminal = |preset: &str, p: &aspect_theme::Palette| {
            themed(preset, false, p).render(Slot::Phase, phase("", false))
        };
        let bk = |preset: &str, p: &aspect_theme::Palette| {
            themed(preset, true, p).render(Slot::Phase, phase("", false))
        };
        assert_eq!(terminal("full", &shown), "\n▸ 🔨 Build");
        assert_eq!(terminal("full", &hidden), "\n▸ Build");
        assert_eq!(bk("full", &shown), "▸ 🔨 Build");
        assert_eq!(bk("full", &hidden), "▸ Build");
        assert_eq!(bk("compact", &shown), "▸ 🔨 Build");
        assert_eq!(bk("agent", &shown), "▸ Build");
        assert_eq!(bk("emoji", &hidden), "▸ 🔨 Build");
        let no_emoji = minijinja::context! { emoji => "", ..phase("", false) };
        assert_eq!(
            themed("full", false, &shown).render(Slot::Phase, no_emoji),
            "\n▸ Build",
            "a phase with no emoji"
        );
        assert!(themed("full", false, &shown).theme_shows_icons());
        assert!(!themed("agent", false, &shown).theme_shows_icons());
        assert!(!themed("full", false, &hidden).theme_shows_icons());
    }

    /// Under `emoji`, which shows a phase's emoji whatever the theme, a theme
    /// with `show_icons` adds no second one: each phase heading has one
    /// emoji, on a terminal and as a Buildkite or GitHub Actions log group's
    /// title (the last without the glyph), as under `full`, and a task's own
    /// section's title one icon.
    #[test]
    fn emoji_with_show_icons_draws_one_emoji_per_heading() {
        let shown = palette(theme(
            serde_json::json!({"extends": "aspect-dark", "show_icons": true}),
        ));
        for preset in ["emoji", "full"] {
            for (buildkite, github) in [(false, false), (true, false), (false, true)] {
                let c = themed(preset, buildkite, &shown);
                let heading = c.render(Slot::Phase, with_group_title(phase("", false), github));
                let at = format!("{preset} buildkite={buildkite} github={github}");
                let glyph = if github { "" } else { "▸ " };
                assert_eq!(
                    heading.trim_start_matches('\n'),
                    format!("{glyph}🔨 Build"),
                    "{at}"
                );
                assert_eq!(heading.matches('🔨').count(), 1, "{at}");
                if buildkite || github {
                    let section = c.render(
                        Slot::Section,
                        with_group_title(section_title_context(false), github),
                    );
                    assert_eq!(section, "🚀 Runner metadata", "{at}");
                }
            }
        }
    }

    /// A task's own section's title takes its icon wherever the console
    /// shows icons: under `emoji`, and under `full` or `compact` with a
    /// `show_icons` theme, on Buildkite and GitHub Actions; not under
    /// `agent`, nor without it. A section without a title stays blank.
    #[test]
    fn a_sections_icon_shows_where_icons_show() {
        let shown = palette(theme(
            serde_json::json!({"extends": "aspect-dark", "show_icons": true}),
        ));
        let hidden = palette(aspect_theme::Theme::aspect_dark());
        for (buildkite, github) in [(true, false), (false, true)] {
            let section = |preset: &str, p: &aspect_theme::Palette| {
                themed(preset, buildkite, p).render(
                    Slot::Section,
                    with_group_title(section_title_context(false), github),
                )
            };
            for preset in ["full", "compact", "emoji"] {
                assert_eq!(section(preset, &shown), "🚀 Runner metadata", "{preset}");
            }
            assert_eq!(section("emoji", &hidden), "🚀 Runner metadata");
            assert_eq!(section("full", &hidden), "Runner metadata");
            assert_eq!(section("agent", &shown), "Runner metadata");
            let untitled = themed("full", buildkite, &shown).render(
                Slot::Section,
                with_group_title(minijinja::context! { icon => "🚀", title => "" }, github),
            );
            assert_eq!(untitled, "", "buildkite={buildkite}");
        }
    }

    /// The task's header takes the `task` icon after its glyph where the
    /// console shows icons: 🎬, or the theme's `icons.task`, which `""`
    /// hides; one icon at most, and none under `full` without `show_icons`
    /// or under `agent`, a coding agent's preset, whatever the theme.
    /// `emoji`'s Buildkite title leads with `:aspect:` unless the theme
    /// sets the icon, the one header with the logo: `full`'s Buildkite
    /// title with `show_icons` takes 🎬. `ctx.console.icon("task")` is the
    /// theme's icon or 🎬 wherever icons show, never `:aspect:`.
    #[test]
    fn the_task_header_takes_its_icon_where_icons_show() {
        let plain = |line: String| {
            String::from_utf8_lossy(&bazel::console::ansi::strip(line.trim().as_bytes()))
                .into_owned()
        };
        let plain_theme = palette(aspect_theme::Theme::aspect_dark());
        let shown = palette(theme(
            serde_json::json!({"extends": "aspect-dark", "show_icons": true}),
        ));
        let tree = palette(theme(serde_json::json!({
            "extends": "aspect-dark", "show_icons": true, "icons": {"task": "🎄"},
        })));
        let hidden = palette(theme(serde_json::json!({
            "extends": "aspect-dark", "show_icons": true, "icons": {"task": ""},
        })));
        let label = "Running test task";
        let cases: &[(&str, &aspect_theme::Palette, &str, &str, &str, &str)] = &[
            // preset, theme, terminal, Buildkite, icon("task") on each
            ("full", &plain_theme, "▸ ", "▸ ", "", ""),
            ("full", &shown, "▸ 🎬 ", "▸ 🎬 ", "🎬 ", "🎬 "),
            ("full", &tree, "▸ 🎄 ", "▸ 🎄 ", "🎄 ", "🎄 "),
            ("full", &hidden, "▸ ", "▸ ", "", ""),
            ("compact", &tree, "", "▸ 🎄 ", "🎄 ", "🎄 "),
            ("agent", &tree, "", "▸ ", "", ""),
            ("emoji", &plain_theme, "▸ 🎬 ", ":aspect: ", "🎬 ", "🎬 "),
            ("emoji", &shown, "▸ 🎬 ", ":aspect: ", "🎬 ", "🎬 "),
            ("emoji", &tree, "▸ 🎄 ", "🎄 ", "🎄 ", "🎄 "),
            ("emoji", &hidden, "▸ ", "", "", ""),
        ];
        for (preset, p, terminal, bk, icon, bk_icon) in cases {
            let at = format!("{preset} {:?}", p.theme().icons);
            let header = |buildkite: bool| {
                let line = plain(themed(preset, buildkite, p).render(Slot::Header, header()));
                assert!(
                    line.matches(['🎬', '🎄']).count() <= 1,
                    "{at}: one icon at most: {line:?}"
                );
                line
            };
            let want_terminal = if terminal.is_empty() {
                String::new()
            } else {
                format!("{terminal}{label}")
            };
            assert_eq!(header(false), want_terminal, "{at} terminal");
            assert_eq!(header(true), format!("{bk}{label}"), "{at} Buildkite");
            assert_eq!(
                themed(preset, false, p).icon("task").unwrap(),
                *icon,
                "{at} icon"
            );
            assert_eq!(
                themed(preset, true, p).icon("task").unwrap(),
                *bk_icon,
                "{at} Buildkite icon"
            );
        }
    }

    /// A theme's `phase.<id>` icon replaces the emoji a phase declares, by
    /// the phase's id (`name`), where the phase's line shows one; a phase
    /// it names no icon for keeps its own; `""` hides it.
    #[test]
    fn a_themes_phase_icon_replaces_the_declared_emoji() {
        let gift = palette(theme(serde_json::json!({
            "extends": "aspect-dark", "icons": {"phase.build": "🎁"}
        })));
        let emoji = themed("emoji", false, &gift);
        assert_eq!(emoji.render(Slot::Phase, named_phase("")), "\n▸ 🎁 Build");
        assert_eq!(
            emoji.render(Slot::Phase, phase("", false)),
            "\n▸ 🔨 Build",
            "no id, no theme icon"
        );
        assert_eq!(
            themed("emoji", true, &gift).render(Slot::Phase, named_phase("")),
            "▸ 🎁 Build"
        );
        assert_eq!(emoji.phase_emoji("build", "", "🔨"), "🎁");
        assert_eq!(emoji.phase_emoji("test", "", "🧪"), "🧪");
        let mut o = Overrides::default();
        o.set("progress", "{{ emoji }} {{ text }}".into()).unwrap();
        assert_eq!(
            console("emoji", &o, false).with_palette(&gift).render(
                Slot::Progress,
                minijinja::context! { text => "x", ..named_phase("") }
            ),
            "🎁 x",
            "a user's progress template gets the theme's icon too"
        );
        let hide = palette(theme(serde_json::json!({
            "extends": "aspect-dark", "icons": {"phase.build": ""}
        })));
        assert_eq!(
            themed("emoji", false, &hide).render(Slot::Phase, named_phase("")),
            "\n▸ Build"
        );
    }

    /// A theme's `icons` replace `ctx.console.icon`'s by name, `""` hiding
    /// one; with `show_icons` they show under every preset but `agent`,
    /// without it under `emoji` alone.
    #[test]
    fn a_themes_icons_replace_hide_and_show() {
        let def = |show: bool| {
            palette(theme(serde_json::json!({
                "extends": "aspect-dark",
                "icons": {"lint": "🔔", "fix": ""},
                "show_icons": show,
            })))
        };
        for (show, preset, lint) in [
            (false, "emoji", "🔔 "),
            (false, "full", ""),
            (true, "emoji", "🔔 "),
            (true, "full", "🔔 "),
            (true, "compact", "🔔 "),
            (true, "answer", "🔔 "),
            (true, "bare", "🔔 "),
            (true, "agent", ""),
        ] {
            let c = themed(preset, false, &def(show));
            assert_eq!(c.icon("lint").unwrap(), lint, "{preset} show_icons={show}");
            assert_eq!(c.icon("fix").unwrap(), "", "{preset}: hidden");
            let release = if lint.is_empty() { "" } else { "📦 " };
            assert_eq!(
                c.icon("release").unwrap(),
                release,
                "{preset}: the built-in"
            );
        }
    }

    /// The names a theme's `icons` and `marks` may use: [`ICONS`]',
    /// `phase.<id>` and [`VERDICTS`]; each other one is a warning with a
    /// did-you-mean. The built-in themes use none other.
    #[test]
    fn a_theme_naming_an_unknown_icon_or_mark_is_warned_about() {
        let t = theme(serde_json::json!({
            "extends": "aspect-dark",
            "icons": {"lnt": "x", "phase.build": "y", "phase.": "z", "lint": "w"},
            "marks": {"faild": "v", "passed": "u"},
        }));
        assert_eq!(
            theme_icon_mark_warnings(&t),
            [
                "theme \"t\": \"icons\" names \"lnt\", which is not an icon; did you mean \"lint\"? (known: task, lint, release, dependency, fix, reproduce, day, tip, phase.<phase id>)",
                "theme \"t\": \"icons\" names \"phase.\", which is not an icon (known: task, lint, release, dependency, fix, reproduce, day, tip, phase.<phase id>)",
                "theme \"t\": \"marks\" names \"faild\", which is not a verdict; did you mean \"failed\"? (known: passed, flagged, failed, cancelled)",
            ]
        );
        for name in aspect_theme::builtin_names() {
            let t = aspect_theme::Theme::builtin(name).unwrap();
            assert_eq!(theme_icon_mark_warnings(&t), Vec::<String>::new(), "{name}");
        }
    }

    /// A festive theme under `full` and `emoji`, on a terminal: its phase
    /// icons on the headings, its marks on the verdicts.
    #[test]
    fn a_festive_theme_under_full_and_emoji() {
        let fest = festive();
        let full = themed("full", false, &fest);
        assert_eq!(full.render(Slot::Phase, named_phase("")), "\n▸ 🧸 Build");
        assert!(
            full.render(Slot::Verdict, verdict(false))
                .starts_with("\n🎄 Passed test task")
        );
        assert_eq!(full.icon("lint").unwrap(), "📜 ");
        let emoji = themed("emoji", false, &fest);
        assert_eq!(emoji.render(Slot::Phase, named_phase("")), "\n▸ 🧸 Build");
        assert!(
            emoji
                .render(Slot::Verdict, verdict(true))
                .starts_with("\n🪨 Failed test task")
        );
    }

    /// `full` and `emoji` print the card's rows where the context has one,
    /// then a blank line, as after the line; `answer`, whose banner is
    /// `full`'s, is never handed one ([`crate::banner::runtime_card`]).
    #[test]
    fn the_banner_is_the_card_where_there_is_one() {
        let dark = aspect_theme::Palette::aspect_dark(aspect_theme::Depth::Ansi256);
        let card = vec!["  a  Aspect CLI".to_string(), "  b".to_string()];
        for preset in ["full", "emoji"] {
            let c = console(preset, &Overrides::default(), false);
            assert_eq!(
                c.render(
                    Slot::Banner,
                    crate::banner::console_context(Some(&dark), Some(card.clone()))
                ),
                "  a  Aspect CLI\n  b\n",
                "{preset}"
            );
        }
        let mut o = Overrides::default();
        o.set("banner", "{{ line }}".into()).unwrap();
        let line = console("full", &o, false).render(
            Slot::Banner,
            crate::banner::console_context(None, Some(card)),
        );
        assert!(
            line.starts_with("Aspect CLI v"),
            "a template of its own keeps its line: {line:?}"
        );
    }

    /// The `christmas` theme under `full` and `emoji`, on a terminal: its
    /// phase icons on the headings, its marks on the verdicts.
    #[test]
    fn christmas_under_full_and_emoji() {
        let xmas = christmas();
        let full = themed("full", false, &xmas);
        assert_eq!(full.render(Slot::Phase, named_phase("")), "\n▸ 🧸 Build");
        assert!(
            full.render(Slot::Verdict, verdict(false))
                .starts_with("\n🎄 Passed test task")
        );
        assert_eq!(full.icon("lint").unwrap(), "📜 ");
        // `emoji` is `full` with each phase's emoji: christmas's
        // `show_icons` adds no second one.
        let emoji = themed("emoji", false, &xmas);
        assert_eq!(emoji.render(Slot::Phase, named_phase("")), "\n▸ 🧸 Build");
        assert!(
            emoji
                .render(Slot::Verdict, verdict(true))
                .starts_with("\n🪨 Failed test task")
        );
        let light = palette(aspect_theme::Theme::builtin("christmas-light").unwrap());
        assert_eq!(xmas.theme().icons, light.theme().icons);
        assert_eq!(xmas.theme().marks, light.theme().marks);
        assert!(light.theme().show_icons);
    }

    #[test]
    fn the_banner_can_be_rebuilt_from_its_pieces() {
        let mut o = Overrides::default();
        o.set(
            "banner",
            "{{ highlight_style }}aspect {{ version }}{% if debug_build %}+debug{% endif %} · {{ docs_url }}{{ highlight_reset }}"
                .into(),
        )
        .unwrap();
        let dark = aspect_theme::Palette::aspect_dark(aspect_theme::Depth::Ansi256);
        let line = console("full", &o, false).render(
            Slot::Banner,
            crate::banner::console_context(Some(&dark), None),
        );
        assert!(line.starts_with("\x1b[38;5;247maspect "), "{line:?}");
        assert!(
            line.ends_with(" · https://aspect.build/go/cli\x1b[0m"),
            "{line:?}"
        );
        let full = console("full", &Overrides::default(), false).render(
            Slot::Banner,
            crate::banner::console_context(Some(&dark), None),
        );
        assert_eq!(
            full,
            format!(
                "{}\n",
                crate::banner::line_colored(
                    &aspect_telemetry::cargo_pkg_short_version(),
                    Some(&dark)
                )
            )
        );
    }

    /// `full` on a terminal and in a plain CI log (GitHub Actions), which get
    /// the same text: a heading per phase, its updates under it, no emoji.
    #[test]
    fn full_reads_the_same_on_a_terminal_and_in_a_ci_log() {
        let c = console("full", &Overrides::default(), false);
        assert_eq!(c.render(Slot::Header, header()), "▸ Running test task");
        assert_eq!(
            c.render(Slot::Phase, phase("Running setup", false)),
            "\n▸ Build\n▹ Running setup"
        );
        assert_eq!(c.render(Slot::Phase, phase("", false)), "\n▸ Build");
        assert_eq!(
            c.render(Slot::Phase, phase("12 of 40", true)),
            "▹ 12 of 40",
            "an update to the phase shown is its own line, unindented"
        );
        assert_eq!(c.render(Slot::Progress, text("12 of 40")), "▹ 12 of 40");
        assert_eq!(
            c.render(Slot::Verdict, verdict(false)),
            "\n✓ Passed test task in 1.2s · 4 tests · Build 1.0s"
        );
        assert_eq!(
            c.render(Slot::Verdict, verdict(true)),
            "\n✗ Failed test task (exit 3) in 1.2s · 4 tests · Build 1.0s"
        );
        let tip = minijinja::context! {
            id => "x", severity => "suggestion", emoji => "💡", title => "T",
            tip_style => "", id_style => "", highlight_style => "", highlight_reset => "",
        };
        let lines = [
            c.render(Slot::Header, header()),
            c.render(Slot::Phase, phase("Running setup", false)),
            c.render(Slot::Verdict, verdict(true)),
            c.render(Slot::Tip, tip),
        ];
        for line in lines {
            assert!(
                !line.contains(['🎬', '🔨', '❌', '✅', '💡', '→']),
                "{line:?}"
            );
        }
    }

    /// `full` on Buildkite: the task's section is `▸ Running <label>` with no
    /// `:aspect:`, a phase's section is titled by its heading alone,
    /// `▸ <title>`, and its updates are `▹` lines inside it.
    #[test]
    fn full_on_buildkite_titles_its_sections() {
        let c = console("full", &Overrides::default(), true);
        assert_eq!(c.render(Slot::Header, header()), "▸ Running test task");
        assert_eq!(
            c.render(Slot::Phase, phase("Running setup", false)),
            "▸ Build"
        );
        assert_eq!(c.render(Slot::Phase, phase("", false)), "▸ Build");
        assert_eq!(
            c.render(Slot::Progress, text("Uploading results")),
            "▹ Uploading results"
        );
        assert_eq!(c.render(Slot::Outcome, verdict(false)), "✓ Passed");
        assert_eq!(c.render(Slot::Outcome, verdict(true)), "✗ Failed");
        assert_eq!(
            c.render(Slot::Verdict, verdict(false)),
            "\n✓ Passed test task in 1.2s · 4 tests · Build 1.0s",
            "the verdict is a plain line under the outcome's section"
        );
    }

    /// A cancelled run that failed reads `Cancelled` under every preset, on a
    /// terminal and on Buildkite, with the runtime's cancelled verb, glyph and
    /// shortcode.
    #[test]
    fn every_preset_calls_a_cancelled_run_cancelled() {
        for (preset, want, outcome) in [
            (
                "full",
                "\n■ Cancelled test task (exit 8) in 1.2s · 4 tests · Build 1.0s",
                "■ Cancelled",
            ),
            (
                "emoji",
                "\n■ Cancelled test task (exit 8) in 1.2s · 4 tests · Build 1.0s",
                "■ Cancelled",
            ),
            (
                "compact",
                "→ ■ Cancelled test task (exit 8) in 1.2s · 4 tests",
                "■ Cancelled",
            ),
            (
                "agent",
                "→ Cancelled test task (exit 8) in 1.2s · 4 tests",
                "■ Cancelled",
            ),
        ] {
            for buildkite in [false, true] {
                assert_eq!(
                    console(preset, &Overrides::default(), buildkite)
                        .render(Slot::Verdict, cancelled_verdict()),
                    want,
                    "{preset} buildkite={buildkite}"
                );
            }
            assert_eq!(
                console(preset, &Overrides::default(), true)
                    .render(Slot::Outcome, cancelled_verdict()),
                outcome,
                "{preset}'s outcome"
            );
        }
    }

    /// Each part of `full` takes its own role, and a role the theme leaves
    /// plain is not closed.
    #[test]
    fn full_styles_each_part_in_its_role() {
        let dark = aspect_theme::Palette::aspect_dark(aspect_theme::Depth::Ansi256);
        let host = Host {
            color: true,
            ..Host::default()
        };
        let c = Console::resolve(
            "full",
            &Overrides::default(),
            task(),
            &DeclaredPreset::default(),
            host,
        )
        .unwrap()
        .with_palette(&dark);
        let styled = |role: &str, text: &str| {
            let sgr = dark.sgr(role);
            if sgr.is_empty() {
                text.to_owned()
            } else {
                format!("{sgr}{text}{}", aspect_theme::RESET)
            }
        };
        assert_eq!(
            c.render(Slot::Header, header()),
            format!(
                "{} {} {}",
                styled("task", "▸"),
                styled("task", "Running"),
                styled("task.label", "test task")
            )
        );
        assert_eq!(
            c.render(Slot::Phase, phase("x", false)),
            format!(
                "\n{} {}\n{} {}",
                styled("phase", "▸"),
                styled("phase.title", "Build"),
                styled("phase.update", "▹"),
                styled("phase.text", "x")
            )
        );
        let passed = c.render(Slot::Verdict, verdict(false));
        assert!(
            passed.starts_with(&format!(
                "\n{} {} ",
                styled("verdict.success", "✓"),
                styled("verdict.verb", "Passed")
            )),
            "{passed:?}"
        );
        let failed = c.render(Slot::Verdict, verdict(true));
        assert!(
            failed.starts_with(&format!("\n{} ", styled("verdict.failure", "✗"))),
            "{failed:?}"
        );
        let cancelled = c.render(Slot::Verdict, cancelled_verdict());
        assert!(
            cancelled.starts_with(&format!("\n{} ", styled("verdict.cancelled", "■"))),
            "{cancelled:?}"
        );
        let buildkite = Host {
            color: true,
            buildkite: true,
            ..Host::default()
        };
        assert_eq!(
            Console::resolve(
                "full",
                &Overrides::default(),
                task(),
                &DeclaredPreset::default(),
                buildkite
            )
            .unwrap()
            .with_palette(&dark)
            .render(Slot::Outcome, cancelled_verdict()),
            format!(
                "{} {}",
                styled("verdict.cancelled", "■"),
                styled("verdict.verb", "Cancelled")
            ),
            "the Buildkite outcome heading, as the TUI marks a cancelled run"
        );
        let plain = console("full", &Overrides::default(), false);
        assert_eq!(
            plain.render(Slot::Header, header()),
            "▸ Running test task",
            "no color, no escapes"
        );
    }

    /// `plain` is gone; asking for it says what replaced it.
    #[test]
    fn plain_is_refused_naming_full_and_emoji() {
        let removed = r#"template preset "plain" was removed: "full" is the layout without emojis, and "emoji" the one with them"#;
        let err = Console::resolve(
            "plain",
            &Overrides::default(),
            task(),
            &DeclaredPreset::default(),
            Host::default(),
        )
        .map(|_| ())
        .unwrap_err();
        assert_eq!(err, format!("Console template_preset: {removed}"));
        let mut o = Overrides::default();
        o.set_preset_for_task("lint", "plain".into()).unwrap();
        let err = Console::resolve(
            "full",
            &o,
            task(),
            &DeclaredPreset::default(),
            Host::default(),
        )
        .map(|_| ())
        .unwrap_err();
        assert_eq!(err, format!(r#"Console task_presets["lint"]: {removed}"#));
    }

    #[test]
    fn compact_keeps_only_the_verdict_without_its_breakdown() {
        let c = console("compact", &Overrides::default(), false);
        for slot in [Slot::Banner, Slot::Header, Slot::Phase, Slot::Progress] {
            assert_eq!(c.render(slot, header()), "", "{slot:?}");
        }
        assert_eq!(
            c.render(Slot::Verdict, verdict(true)),
            "→ ✗ Failed test task (exit 3) in 1.2s · 4 tests"
        );
        let bk = console("compact", &Overrides::default(), true);
        assert_eq!(
            bk.render(Slot::Verdict, verdict(false)),
            "→ ✓ Passed test task in 1.2s · 4 tests"
        );
        assert_eq!(bk.render(Slot::Outcome, verdict(false)), "✓ Passed");
    }

    #[test]
    fn agent_is_compact_without_emojis() {
        let c = console("agent", &Overrides::default(), false);
        for slot in [Slot::Banner, Slot::Header, Slot::Phase, Slot::Progress] {
            assert_eq!(c.render(slot, header()), "", "{slot:?}");
        }
        assert_eq!(
            c.render(Slot::Verdict, verdict(true)),
            "→ Failed test task (exit 3) in 1.2s · 4 tests"
        );
        let bk = console("agent", &Overrides::default(), true);
        assert_eq!(
            bk.render(Slot::Verdict, verdict(false)),
            "→ Passed test task in 1.2s · 4 tests"
        );
        assert_eq!(bk.render(Slot::Outcome, verdict(false)), "✓ Passed");
        assert_eq!(bk.render(Slot::Header, header()), "▸ Running test task");
        assert_eq!(
            bk.render(Slot::Phase, phase("Running setup", false)),
            "▸ Build"
        );
        assert_eq!(
            bk.render(
                Slot::Section,
                minijinja::context! { icon => "🚀", title => "Runner metadata" }
            ),
            "Runner metadata"
        );
    }

    #[test]
    fn the_preset_decides_verbose_unless_overridden() {
        for (preset, shown) in [
            ("full", true),
            ("emoji", true),
            ("compact", false),
            ("agent", false),
            ("bare", false),
        ] {
            let c = console(preset, &Overrides::default(), false);
            assert_eq!(c.verbose(), shown, "{preset}");
            for level in [Verbose::Off, Verbose::On, Verbose::Debug] {
                let mut o = Overrides::default();
                o.set_verbose(level);
                let c = console(preset, &o, false);
                assert_eq!(c.verbosity(), level, "{preset}");
                assert_eq!(c.verbose(), level != Verbose::Off, "{preset}");
            }
        }
        let mut o = Overrides::default();
        o.set_preset_for_task("test", "compact".into()).unwrap();
        assert!(
            !console("full", &o, false).verbose(),
            "the task's own preset decides"
        );
        assert!(Console::builtin(task(), &DeclaredPreset::default(), Host::default()).verbose());
        let host = Host {
            verbose: Some(Verbose::Debug),
            ..Host::default()
        };
        assert_eq!(
            Console::builtin(task(), &DeclaredPreset::default(), host).verbosity(),
            Verbose::Debug,
            "a disabled feature keeps the environment's level"
        );
    }

    /// `group_title` is true for the `header` and `phase` lines where
    /// Buildkite sections open, as each titles one, and false on a terminal,
    /// so a user's template can tell a title from a terminal line.
    #[test]
    fn group_title_is_true_for_a_buildkite_title() {
        let mut o = Overrides::default();
        o.set("header", "{% if group_title %}T{% endif %}".into())
            .unwrap();
        o.set("phase", "{% if group_title %}T{% endif %}".into())
            .unwrap();
        let phase = minijinja::context! { title => "Build", text => "x" };
        let bk = console("full", &o, true);
        assert_eq!(bk.render(Slot::Header, header()), "T");
        assert_eq!(bk.render(Slot::Phase, phase.clone()), "T");
        let terminal = console("full", &o, false);
        assert_eq!(terminal.render(Slot::Header, header()), "");
        assert_eq!(terminal.render(Slot::Phase, phase), "");
    }

    /// A slot that renders blank on Buildkite stays blank, a user's blank
    /// override included: no title from another layout fills it, so the
    /// runtime opens no section for it; and `open_group` returns false for
    /// a blank phase, which the lifecycle reads to tell that no group opened.
    #[test]
    fn a_blank_buildkite_section_stays_blank() {
        let mut blank_header = Overrides::default();
        blank_header.set("header", "{# blank #}".into()).unwrap();
        for preset in ["compact", "emoji", "full"] {
            let c = console(preset, &blank_header, true);
            assert_eq!(c.render(Slot::Header, header()), "", "{preset}");
        }
        let bare = console("bare", &Overrides::default(), true);
        assert!(
            !bare.open_group(
                Slot::Phase,
                true,
                "work",
                minijinja::context! { title => "Work" }
            ),
            "a blank phase opens no section"
        );
    }

    /// `answer` leaves out the header, phases and progress, and the verdict
    /// and outcome of a run that passed; a run that did not pass gets
    /// `full`'s. On Buildkite its passing outcome is blank, so no section
    /// opens; its failing one titles one.
    #[test]
    fn answer_shows_the_verdict_only_when_the_run_did_not_pass() {
        for buildkite in [false, true] {
            let c = console("answer", &Overrides::default(), buildkite);
            let full = console("full", &Overrides::default(), buildkite);
            for slot in [Slot::Header, Slot::Phase, Slot::Progress] {
                assert_eq!(c.render(slot, header()), "", "{slot:?}");
            }
            assert_eq!(c.render(Slot::Verdict, verdict(false)), "");
            assert_eq!(c.render(Slot::Outcome, verdict(false)), "");
            for context in [
                minijinja::context! { verdict => "failed", verb => "Failed", label => "t" },
                minijinja::context! { verdict => "flagged", verb => "Flagged", label => "t" },
                minijinja::context! { verdict => "failed", cancelled => true, verb => "Cancelled", label => "t" },
            ] {
                for slot in [Slot::Verdict, Slot::Outcome] {
                    let shown = c.render(slot, context.clone());
                    assert!(!shown.is_empty(), "{slot:?} {buildkite}");
                    assert_eq!(shown, full.render(slot, context.clone()), "{slot:?}");
                }
            }
            assert!(!c.verbose(), "detail lines hidden");
        }
    }

    /// A tip renders under `answer` unless it is an end-of-run tip of a run
    /// that passed; `verdict` is empty for one printed mid-run.
    #[test]
    fn answer_leaves_out_end_of_run_tips_of_a_pass() {
        let c = console("answer", &Overrides::default(), false);
        let tip = |show: &str, verdict: &str| {
            c.render(
                Slot::Tip,
                minijinja::context! { id => "x", severity => "note", title => "T", show => show, verdict => verdict },
            )
        };
        assert_eq!(tip("end", "passed"), "");
        for (show, verdict) in [
            ("each", ""),
            ("each", "passed"),
            ("first", "passed"),
            ("", "passed"),
            ("end", ""),
            ("end", "failed"),
            ("end", "flagged"),
        ] {
            assert!(tip(show, verdict).contains("TIP[x]"), "{show} {verdict}");
        }
    }

    /// `shows_verdict` says whether the layout prints a closing line for a
    /// run that ended so.
    #[test]
    fn shows_verdict_follows_the_layout() {
        for (preset, passed, failed) in [
            ("full", true, true),
            ("compact", true, true),
            ("answer", false, true),
            ("bare", false, false),
        ] {
            let c = console(preset, &Overrides::default(), false);
            assert_eq!(c.shows_verdict("passed", false, 0), passed, "{preset}");
            assert_eq!(c.shows_verdict("failed", false, 3), failed, "{preset}");
            assert_eq!(c.shows_verdict("failed", true, 130), failed, "{preset}");
        }
    }

    /// `shows_verdict` renders with the run's closing context, the
    /// conclusion's `verdict`, `cancelled` and `exit_code` over it: a template
    /// reading `exit_code` or `phases` answers as the verdict line would, and
    /// one that fails to render is never warned about by the check.
    #[test]
    fn shows_verdict_renders_with_the_runs_closing_context() {
        let mut o = Overrides::default();
        o.set("verdict", "{% if exit_code == 3 %}three{% endif %}".into())
            .unwrap();
        let c = console("full", &o, false);
        c.set_closing_context(verdict(true));
        assert!(c.shows_verdict("failed", false, 3));
        assert!(
            !c.shows_verdict("failed", false, 1),
            "the conclusion's exit code wins"
        );

        let mut o = Overrides::default();
        o.set(
            "verdict",
            "{% if phases | map(attribute='name') | join(',') %}phased{% endif %}".into(),
        )
        .unwrap();
        let c = console("full", &o, false);
        let mut closing: BTreeMap<String, JinjaValue> = BTreeMap::new();
        closing.insert(
            "phases".into(),
            JinjaValue::from_serialize(vec![BTreeMap::from([("name", "work")])]),
        );
        c.set_closing_context(JinjaValue::from_serialize(&closing));
        assert!(c.shows_verdict("passed", false, 0));
        assert!(c.warned.lock().unwrap().is_empty());

        let mut o = Overrides::default();
        o.set("verdict", "{{ no_such_function() }}".into()).unwrap();
        let c = console("bare", &o, false);
        assert!(!c.shows_verdict("passed", false, 0), "the preset's, blank");
        assert!(c.warned.lock().unwrap().is_empty(), "the check never warns");
    }

    #[test]
    fn a_buildkite_section_drops_leading_whitespace() {
        let phase = minijinja::context! { title => "Build", text => "Building" };
        for template in [
            "\n→ {{ title }} · {{ text }}",
            "  \n\t→ {{ title }} · {{ text }}",
        ] {
            let mut o = Overrides::default();
            o.set("phase", template.into()).unwrap();
            assert_eq!(
                console("full", &o, true).render(Slot::Phase, phase.clone()),
                "→ Build · Building",
                "{template:?}"
            );
        }
        let mut o = Overrides::default();
        o.set("phase", "\n→ {{ title }} · {{ text }}".into())
            .unwrap();
        assert_eq!(
            console("full", &o, false).render(Slot::Phase, phase),
            "\n→ Build · Building",
            "off Buildkite the line keeps its spacing"
        );
    }

    #[test]
    fn overrides_layer_flat_then_task_kind() {
        let mut o = Overrides::default();
        o.set("progress", "flat {{ text }}".into()).unwrap();
        o.set("header", "flat {{ task.path }}".into()).unwrap();
        o.set_for_task("test", "progress", "test {{ text }}".into())
            .unwrap();
        o.set_for_task("lint", "header", "lint".into()).unwrap();
        let c = console("bare", &o, false);
        assert_eq!(c.render(Slot::Progress, text("x")), "test x");
        assert_eq!(c.render(Slot::Header, header()), "flat test");
        assert_eq!(
            c.render(Slot::Verdict, verdict(true)),
            "",
            "the preset fills the rest"
        );
    }

    fn grouped(kind: &str, path: &str) -> TaskIdentity {
        TaskIdentity {
            kind: kind.into(),
            name: kind.into(),
            path: path.into(),
            ..Default::default()
        }
    }

    fn resolved(preset: &str, o: &Overrides, task: TaskIdentity) -> Console {
        Console::resolve(preset, o, task, &DeclaredPreset::default(), Host::default()).unwrap()
    }

    #[test]
    fn a_command_path_entry_beats_its_kind_entry() {
        let mut o = Overrides::default();
        o.set_for_task("add", "progress", "kind".into()).unwrap();
        o.set_for_task("worktree add", "progress", "path".into())
            .unwrap();
        let progress = |task| resolved("full", &o, task).render(Slot::Progress, text("x"));
        assert_eq!(progress(grouped("add", "worktree add")), "path");
        assert_eq!(progress(grouped("add", "auth add")), "kind");
        assert_eq!(progress(task()), "▹ x");
    }

    #[test]
    fn a_task_can_pick_its_own_preset() {
        let mut o = Overrides::default();
        o.set_preset_for_task("add", "bare".into()).unwrap();
        o.set_preset_for_task("worktree add", "compact".into())
            .unwrap();
        o.set("progress", "everyone".into()).unwrap();
        o.set_for_task("add", "header", "mine".into()).unwrap();

        let c = resolved("full", &o, grouped("add", "worktree add"));
        assert_eq!(
            c.preset(),
            "compact",
            "the command path's preset beats the kind's"
        );
        assert_eq!(
            c.render(Slot::Progress, text("x")),
            "",
            "the task's preset leaves out templates"
        );
        assert_eq!(
            c.render(Slot::Header, header()),
            "mine",
            "task_templates beat the task's preset"
        );

        assert_eq!(
            resolved("full", &o, grouped("add", "auth add")).preset(),
            "bare"
        );
        let other = resolved("full", &o, task());
        assert_eq!(other.preset(), "full");
        assert_eq!(other.render(Slot::Progress, text("x")), "everyone");
    }

    #[test]
    fn a_command_line_preset_beats_task_presets() {
        let mut o = Overrides::default();
        o.set_preset_for_task("check", "bare".into()).unwrap();
        o.set("progress", "everyone".into()).unwrap();
        o.preset_from_cli();
        let c = resolved("full", &o, task());
        assert_eq!(c.preset(), "full");
        assert_eq!(c.render(Slot::Progress, text("x")), "everyone");
    }

    #[test]
    fn a_slot_name_is_no_task_key() {
        let err = Overrides::default()
            .set_preset_for_task("verdict", "bare".into())
            .unwrap_err();
        assert!(
            err.contains(r#"task_presets["verdict"] names a slot"#),
            "{err}"
        );
        let err = Overrides::default()
            .set_for_task("header", "verdict", "x".into())
            .unwrap_err();
        assert!(
            err.contains(r#"task_templates["header"] names a slot"#),
            "{err}"
        );
    }

    #[test]
    fn an_unknown_task_preset_is_refused_for_every_task() {
        let mut o = Overrides::default();
        o.set_preset_for_task("lint", "loud".into()).unwrap();
        let err = Console::resolve(
            "full",
            &o,
            task(),
            &DeclaredPreset::default(),
            Host::default(),
        )
        .map(|_| ())
        .unwrap_err();
        assert!(
            err.contains(r#"task_presets["lint"]: unknown template preset "loud""#),
            "{err}"
        );
    }

    #[test]
    fn a_failing_override_falls_back_to_its_preset() {
        let mut o = Overrides::default();
        o.set("progress", "{{ text.nope.deeper }}".into()).unwrap();
        assert_eq!(
            console("full", &o, false).render(Slot::Progress, text("x")),
            "▹ x"
        );
        assert_eq!(
            console("bare", &o, false).render(Slot::Progress, text("x")),
            ""
        );
    }

    #[test]
    fn task_identity_reaches_every_slot() {
        let mut o = Overrides::default();
        o.set(
            "verdict",
            "{{ task.kind }}|{{ task.path }}|{{ buildkite }}".into(),
        )
        .unwrap();
        assert_eq!(
            console("full", &o, false).render(Slot::Verdict, verdict(false)),
            "test|test|false"
        );
    }

    #[test]
    fn resolve_refuses_what_could_never_render() {
        let resolve = |preset: &str, o: &Overrides| {
            Console::resolve(
                preset,
                o,
                task(),
                &DeclaredPreset::default(),
                Host::default(),
            )
            .map(|_| ())
            .unwrap_err()
        };
        assert!(
            resolve("loud", &Overrides::default()).contains("unknown template preset \"loud\"")
        );

        let mut o = Overrides::default();
        o.set_for_task("other", "verdict", "{% if %}".into())
            .unwrap();
        assert!(
            resolve("full", &o).contains(r#"task_templates["other"]["verdict"] does not compile"#),
            "a block for another task is still checked"
        );

        let mut o = Overrides::default();
        o.set_for_task("test", "verdict", "{% if %}".into())
            .unwrap();
        assert!(
            resolve("full", &o).contains(r#"task_templates["test"]["verdict"] does not compile"#)
        );

        let mut o = Overrides::default();
        o.set("phase", "{{ unclosed".into()).unwrap();
        assert!(resolve("full", &o).contains(r#"templates["phase"] does not compile"#));

        let err = Overrides::default().set("verdcit", "x".into()).unwrap_err();
        assert!(
            err.contains(r#"templates: "verdcit" is not a slot"#),
            "{err}"
        );
        let err = Overrides::default()
            .set_for_task("lint", "verdcit", "x".into())
            .unwrap_err();
        assert!(
            err.contains(r#"task_templates["lint"]: "verdcit" is not a slot"#),
            "{err}"
        );
    }

    #[test]
    fn a_near_miss_slot_or_preset_is_suggested() {
        let slot = |name: &str| Overrides::default().set(name, "x".into()).unwrap_err();
        assert!(
            slot("verdcit").ends_with(r#""verdcit" is not a slot; did you mean "verdict"? Expected one of banner, header, phase, progress, verdict, outcome, section, tip"#),
            "{}",
            slot("verdcit")
        );
        assert!(
            slot("summary").ends_with("section, tip"),
            "far miss: {}",
            slot("summary")
        );
        assert!(!slot("ph").contains("did you mean"));

        let preset = |name: &str| {
            Console::resolve(
                name,
                &Overrides::default(),
                task(),
                &DeclaredPreset::default(),
                Host::default(),
            )
            .map(|_| ())
            .unwrap_err()
        };
        assert!(preset("emoij").contains(r#""emoij"; did you mean "emoji"? Expected one of "#));
        assert!(!preset("loud").contains("did you mean"));
        assert!(!preset("fl").contains("did you mean"));
    }

    #[test]
    fn a_tip_carries_its_emoji_under_emoji_and_bare_only() {
        let tip = || {
            minijinja::context! {
                id => "x", severity => "suggestion", emoji => "💡", title => "T",
                tip_style => "<t>", id_style => "<i>", highlight_style => "<s>", highlight_reset => "<r>",
            }
        };
        let emoji = "<t>TIP<r><i>[x]<r> 💡 <s>suggestion<r>: T";
        let plain = "<t>TIP<r><i>[x]<r> <s>suggestion<r>: T";
        for (preset, want) in [
            ("emoji", emoji),
            ("bare", emoji),
            ("full", plain),
            ("compact", plain),
            ("agent", plain),
        ] {
            let c = console(preset, &Overrides::default(), false);
            assert_eq!(c.render(Slot::Tip, tip()), want, "{preset}");
        }
        let c = console("emoji", &Overrides::default(), true);
        assert_eq!(
            c.render(Slot::Tip, tip()),
            emoji,
            "a tip opens no Buildkite section"
        );
    }

    #[test]
    fn every_preset_template_compiles_and_the_default_is_listed() {
        let env = Environment::new();
        for p in PRESETS {
            for slot in Slot::ALL {
                env.template_from_str(p.template(slot))
                    .unwrap_or_else(|e| panic!("{} {slot:?}: {e}", p.name));
            }
        }
        assert!(PRESETS.iter().any(|p| p.name == DEFAULT_PRESET));
    }

    /// The command paths of a repo with built-in, grouped, alias and custom
    /// tasks. `buildkite_annotations_test.axl` checks the CI surfaces against the
    /// same table.
    fn task_paths() -> Vec<String> {
        [
            "build",
            "test",
            "lint",
            "format",
            "buildifier",
            "deploy",
            "worktree add",
            "worktree release",
        ]
        .map(String::from)
        .to_vec()
    }

    #[test]
    fn a_near_miss_names_the_closest_task() {
        for (key, expected) in [
            ("tset", Some("test")),
            ("bulid", Some("build")),
            ("lnt", Some("lint")),
            ("worktree ad", Some("worktree add")),
            ("relase", Some("release")),
            ("buildifer", Some("buildifier")),
            ("deplyo", Some("deploy")),
            ("test", None),
            ("add", None),
            ("worktree add", None),
            ("release-notes", None),
            ("fmt", None),
            ("abc", None),
            ("ad", None),
            ("tt", None),
        ] {
            assert_eq!(
                closest_task_key(key, &task_paths()).as_deref(),
                expected,
                "{key}"
            );
        }
    }

    #[test]
    fn a_near_miss_is_warned_about_once_per_key() {
        let mut o = Overrides::default();
        o.set_preset_for_task("tset", "bare".into()).unwrap();
        o.set_for_task("tset", "header", "a".into()).unwrap();
        o.set_for_task("tset", "verdict", "b".into()).unwrap();
        o.set_for_task("worktree ad", "header", "c".into()).unwrap();
        o.set_for_task("release-notes", "header", "d".into())
            .unwrap();
        o.set_preset_for_task("test", "emoji".into()).unwrap();
        assert_eq!(
            o.near_miss_warnings(&task_paths()),
            [
                r#"Console task_presets["tset"] and task_templates["tset"] name no task here; did you mean "test"?"#,
                r#"Console task_templates["worktree ad"] names no task here; did you mean "worktree add"?"#,
            ]
        );
        assert!(o.near_miss_warnings(&[]).is_empty());
    }
}
